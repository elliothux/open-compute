use super::*;

pub(super) async fn list_scripts(
    State(state): State<HttpState>,
    Path(account): Path<String>,
    request: Request,
) -> axum::response::Response {
    let context = match authorize(&request, V4Permission::Read) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    let result = (|| {
        let account = domain::resolve_instance(&state, &account)?;
        let api = worker_api(&state)?;
        let repo = WorkerRepository::new(api.storage.db());
        repo.list_workers(account)
            .map_err(|error| V4Error::from(&error))?
            .into_iter()
            .filter(|worker| worker.deleted_at_ms.is_none())
            .map(|worker| {
                let version = worker
                    .active_version_id
                    .map(|id| repo.get_version(account, worker.id, id))
                    .transpose()
                    .map_err(|error| V4Error::from(&error))?;
                ScriptItem::from_worker(&worker, version.as_ref())
            })
            .collect::<Result<Vec<_>, _>>()
    })();
    respond(context, result)
}

pub(super) async fn get_script(
    State(state): State<HttpState>,
    Path((account, script)): Path<(String, String)>,
    request: Request,
) -> axum::response::Response {
    let context = match authorize(&request, V4Permission::Read) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    super::super::download::download_script(state, account, script, request, context).await
}

pub(super) async fn put_script(
    State(state): State<HttpState>,
    Path((account, script)): Path<(String, String)>,
    request: Request,
) -> axum::response::Response {
    upload(state, account, script, request, true).await
}

pub(super) async fn post_version(
    State(state): State<HttpState>,
    Path((account, script)): Path<(String, String)>,
    request: Request,
) -> axum::response::Response {
    upload(state, account, script, request, false).await
}

pub(super) async fn upload(
    state: HttpState,
    account: String,
    script: String,
    request: Request,
    deploy: bool,
) -> axum::response::Response {
    let context = match authorize(&request, V4Permission::ProductWrite) {
        Ok(value) => value,
        Err(response) => return response.into_response(),
    };
    let query = match query::upload(request.uri().query(), deploy) {
        Ok(value) => value,
        Err(error) => return error_response(error, context.request_id()),
    };
    let account = match domain::resolve_instance(&state, &account) {
        Ok(value) => value,
        Err(error) => return error_response(error, context.request_id()),
    };
    let account_authority = state.v4_instance_context().clone();
    let api = state.worker_api().clone();
    let lease = match api.upload_admission.try_acquire() {
        Ok(value) => value,
        Err(error) => return platform_error(context.request_id(), &error),
    };
    let upload = match tokio::time::timeout(multipart::UPLOAD_STREAM_TIMEOUT, async {
        let request = super::super::sdk_multipart::normalize_request(request)
            .await
            .map_err(Ok)?;
        let multipart = Multipart::from_request(request, &state)
            .await
            .map_err(|_| Err(V4Error::InvalidRequest))?;
        multipart::parse_worker_upload_staged_with_lease(
            multipart,
            api.bundle_limits,
            &api.storage.data_dir().version_staging_dir(),
            lease,
        )
        .await
        .map_err(Ok)
    })
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(Ok(error))) => return platform_error(context.request_id(), &error),
        Ok(Err(Err(error))) => return error_response(error, context.request_id()),
        Err(_) => {
            return platform_error(
                context.request_id(),
                &PlatformError::new(
                    open_compute_core::ErrorCode::BundleInvalid,
                    "Worker multipart upload timed out",
                ),
            );
        }
    };
    // cf redeploy carries this non-versioned policy in its Version upload,
    // then applies it through script-settings after creating the Deployment.
    let observability = if deploy {
        upload
            .metadata
            .observability
            .as_ref()
            .map(observability_patch)
    } else {
        None
    };
    let now = now_ms();
    let _upload_guard = api.upload_serial.lock().await;
    let worker = match domain::worker_by_name(&api, account, &script) {
        Ok(worker) => Ok((worker, false)),
        Err(error) if deploy && error.code() == open_compute_core::ErrorCode::WorkerNotFound => {
            if let Err(error) = domain::validate_new_upload(
                &api,
                &account_authority,
                account,
                &script,
                &upload,
                query.strict_inheritance,
                now,
            )
            .await
            {
                return platform_error(context.request_id(), &error);
            }
            domain::ensure_worker(&api, account, &script, context.request_id(), now)
        }
        Err(error) => Err(error),
    };
    let (worker, created_worker) = match worker {
        Ok(value) => value,
        Err(error) => return platform_error(context.request_id(), &error),
    };
    let outcome = domain::create_from_upload(
        &api,
        &account_authority,
        account,
        &worker,
        upload,
        query.strict_inheritance,
        deploy.then_some(DeploymentSource::ScriptUpload),
        observability,
        context.request_id(),
        now,
    )
    .await;
    if outcome.is_err() && created_worker {
        let repository = WorkerRepository::new(api.storage.db());
        let expected_versions = match repository.list_versions(account, worker.id) {
            Ok(versions) => versions
                .into_iter()
                .filter(|version| version.deleted_at_ms.is_none())
                .map(|version| version.id)
                .collect::<Vec<_>>(),
            Err(error) => {
                return platform_error(context.request_id(), &error);
            }
        };
        if let Err(cleanup) = repository.delete_worker(
            account,
            worker.id,
            &expected_versions,
            context.request_id(),
            now,
        ) {
            return platform_error(context.request_id(), &cleanup);
        }
    }
    match outcome {
        Ok(CreateVersionOutcome::Applied(result)) => {
            let repository = WorkerRepository::new(api.storage.db());
            let snapshot =
                repository.version_snapshot(account, worker.id, result.version.id, false);
            match snapshot
                .map_err(|error| V4Error::from(&error))
                .and_then(|snapshot| {
                    UploadItem::from_snapshot(&api, &account_authority, &snapshot, deploy)
                }) {
                Ok(item) => success_response(context, item),
                Err(error) => error_response(error, context.request_id()),
            }
        }
        Ok(CreateVersionOutcome::Replay(bytes)) => {
            let version = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| value["version"]["id"].as_str().map(str::to_owned))
                .and_then(|value| VersionId::from_str(&value).ok());
            let item = version
                .ok_or(V4Error::Internal)
                .and_then(|version| {
                    WorkerRepository::new(api.storage.db())
                        .version_snapshot(account, worker.id, version, false)
                        .map_err(|error| V4Error::from(&error))
                })
                .and_then(|snapshot| {
                    UploadItem::from_snapshot(&api, &account_authority, &snapshot, deploy)
                });
            match item {
                Ok(item) => success_response(context, item),
                Err(error) => error_response(error, context.request_id()),
            }
        }
        Err(error) => platform_error(context.request_id(), &error),
    }
}

fn observability_patch(
    value: &super::super::model::WorkerUploadObservability,
) -> open_compute_storage::worker_repository::WorkerObservabilityPatch {
    let logs = value.logs.as_ref();
    open_compute_storage::worker_repository::WorkerObservabilityPatch {
        enabled: Some(value.enabled),
        head_sampling_rate: value.head_sampling_rate,
        logs_enabled: logs.and_then(|settings| settings.enabled),
        logs_head_sampling_rate: logs.and_then(|settings| settings.head_sampling_rate),
        invocation_logs: logs.and_then(|settings| settings.invocation_logs),
        persist: logs.and_then(|settings| settings.persist),
    }
}

// PUT identifies the Script and the Version it deployed. POST versions returns
// the immutable Version projection used by the Version read endpoints.
#[derive(Serialize)]
#[serde(untagged)]
enum UploadItem {
    Script(ScriptUploadItem),
    Version(VersionItem),
}

#[derive(Serialize)]
struct ScriptUploadItem {
    #[serde(flatten)]
    script: ScriptItem,
    deployment_id: VersionId,
}

impl UploadItem {
    fn from_snapshot(
        api: &crate::workers_http::WorkerApiState,
        authority: &crate::cloudflare_v4::accounts::V4InstanceContext,
        snapshot: &VersionSnapshot,
        deploy: bool,
    ) -> Result<Self, V4Error> {
        if deploy {
            Ok(Self::Script(ScriptUploadItem {
                script: ScriptItem::from_worker(&snapshot.worker, Some(&snapshot.version))?,
                deployment_id: snapshot.version.id,
            }))
        } else {
            VersionItem::from_snapshot(api, authority, snapshot).map(Self::Version)
        }
    }
}

#[cfg(test)]
#[path = "scripts_tests.rs"]
mod tests;
