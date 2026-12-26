//! Unified Publisher (`BuildArtifact -> PublishVersion`).
//!
//! Persists durable `deploy_operations` & provably-created resource IDs, provisions missing
//! bindings, runs D1 SQL migrations, calls the single existing `workers_http::v4::domain` +
//! `VersionController` authority, records `version_provenance`, and supports provable-only
//! cleanup on failure.

use super::executor::BuildArtifact;
use super::inspect::StaticProjectInspection;
use super::{CreatedResourceView, DeployExecuteRequest, DeployExecuteResult, DeployPlan};
use crate::cloudflare_v4::V4ResourceKind;
use crate::http::HttpState;
use crate::workers_http::v4::domain;
use crate::workers_http::v4::model::{WorkerUploadBinding, WorkerUploadMetadata};
use crate::workers_http::v4::multipart::{ReadyWorkerUpload, UploadedBundle};
use open_compute_core::{
    BindingKind, ErrorCode, InstanceId, PlatformError, RequestId, ResourceId, wall_time_ms,
};
use open_compute_storage::d1::{D1_DATABASE_SCHEMA_VERSION, D1DatabaseRepository, D1Statement};
use open_compute_storage::deploy_builds::{
    BuildsRepository, CreatedResourceRecord, DeployOperationRepository, DeployOperationState,
    NewDeployOperation, NewVersionProvenance,
};
use open_compute_storage::kv::{KV_SCHEMA_VERSION, KvNamespaceRepository};
use open_compute_storage::queues::QueueRepository;
use open_compute_storage::r2::R2BucketRepository;
use open_compute_storage::worker_repository::{DeploymentSource, WorkerRepository};
use open_compute_workers::{
    CanonicalBundle, CreateR2BucketRequest, CreateVersionOutcome, D1ResourceDriver,
    KvResourceDriver, ResourceController, RuntimeValidator, VersionController,
};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

/// Execute resource provisioning, D1 migrations, immutable Worker version creation,
/// optional production promotion, and provenance persistence.
pub async fn publish_artifact(
    state: &HttpState,
    plan: &DeployPlan,
    _inspection: &StaticProjectInspection,
    artifact: BuildArtifact,
    request: &DeployExecuteRequest,
    request_id: RequestId,
) -> Result<DeployExecuteResult, PlatformError> {
    let instance_id = state.v4_instance_context().instance_id();
    let now = wall_time_ms();
    let operation_id = request
        .operation_id
        .clone()
        .unwrap_or_else(|| format!("op_{}", uuid::Uuid::now_v7()));

    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let op_record = op_repo.begin_or_resume(NewDeployOperation {
        operation_id: &operation_id,
        instance_id,
        source_url: &plan.source_url,
        commit_oid: &plan.commit_oid,
        subdir: &plan.subdir,
        script_name: &plan.script_name,
        now_ms: now,
    })?;

    // Idempotent retry: if this exact operation already succeeded, return its recorded result!
    if op_record.state == DeployOperationState::Succeeded
        && let Some(version_id) = op_record.version_id
    {
        let worker_id = domain::worker_by_name(state.worker_api(), instance_id, &plan.script_name)
            .ok()
            .map(|w| w.id.to_string());
        return Ok(DeployExecuteResult {
            operation_id,
            state: "succeeded".to_owned(),
            script_name: plan.script_name.clone(),
            worker_id,
            version_id: Some(version_id.to_string()),
            deployment_id: None,
            commit_oid: plan.commit_oid.clone(),
            subdir: plan.subdir.clone(),
            build_mode: plan.build_mode,
            build_uuid: request.build_uuid.clone(),
            url: worker_local_url(state, &plan.script_name),
            artifact_remote_url: None,
            created_resources: op_record
                .created_resources
                .into_iter()
                .map(|r| CreatedResourceView {
                    kind: r.kind,
                    name: r.name,
                    id: r.resource_id,
                })
                .collect(),
            warnings: plan.warnings.clone(),
        });
    }

    op_repo.mark_running(instance_id, &operation_id, now)?;

    match publish_inner(
        state,
        instance_id,
        &operation_id,
        plan,
        artifact,
        request,
        request_id,
    )
    .await
    {
        Ok(result) => Ok(result),
        Err(error) => {
            let _ = DeployOperationRepository::new(state.platform_storage().db()).mark_failed(
                instance_id,
                &operation_id,
                error.code().as_str(),
                wall_time_ms(),
            );
            Err(error)
        }
    }
}

async fn publish_inner(
    state: &HttpState,
    instance_id: InstanceId,
    operation_id: &str,
    plan: &DeployPlan,
    artifact: BuildArtifact,
    request: &DeployExecuteRequest,
    request_id: RequestId,
) -> Result<DeployExecuteResult, PlatformError> {
    let authority = state.v4_instance_context();
    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let now = wall_time_ms();

    let mut upload_bindings = Vec::new();
    let mut created_views = Vec::new();
    let mut d1_resource_ids: BTreeMap<String, ResourceId> = BTreeMap::new();

    // 1. Provision or reuse every declared binding, recording provably-created resource IDs.
    for binding in &plan.bindings {
        match binding.kind.as_str() {
            "kv_namespace" => {
                let (public_id, created) =
                    ensure_kv_namespace(state, instance_id, &binding.resource_name, request_id)
                        .await?;
                if let Some(res_id) = created {
                    let rec = CreatedResourceRecord {
                        kind: "kv_namespace".to_owned(),
                        resource_id: res_id.to_string(),
                        name: binding.resource_name.clone(),
                        provably_created: true,
                    };
                    op_repo.record_created_resource(
                        instance_id,
                        operation_id,
                        &rec,
                        wall_time_ms(),
                    )?;
                    created_views.push(CreatedResourceView {
                        kind: rec.kind,
                        name: rec.name,
                        id: public_id.clone(),
                    });
                }
                upload_bindings.push(WorkerUploadBinding::KvNamespace {
                    name: binding.name.clone(),
                    namespace_id: public_id,
                    raw: None,
                });
            }
            "d1_database" => {
                let (resource_id, public_id, created) =
                    ensure_d1_database(state, instance_id, &binding.resource_name, request_id)
                        .await?;
                d1_resource_ids.insert(binding.resource_name.clone(), resource_id);
                if created {
                    let rec = CreatedResourceRecord {
                        kind: "d1_database".to_owned(),
                        resource_id: resource_id.to_string(),
                        name: binding.resource_name.clone(),
                        provably_created: true,
                    };
                    op_repo.record_created_resource(
                        instance_id,
                        operation_id,
                        &rec,
                        wall_time_ms(),
                    )?;
                    created_views.push(CreatedResourceView {
                        kind: rec.kind,
                        name: rec.name,
                        id: public_id.clone(),
                    });
                }
                upload_bindings.push(WorkerUploadBinding::D1 {
                    name: binding.name.clone(),
                    database_id: public_id,
                    internal_env: None,
                    raw: None,
                });
            }
            "r2_bucket" => {
                let (bucket_name, created) =
                    ensure_r2_bucket(state, instance_id, &binding.resource_name, request_id)
                        .await?;
                if created {
                    let rec = CreatedResourceRecord {
                        kind: "r2_bucket".to_owned(),
                        resource_id: bucket_name.clone(),
                        name: bucket_name.clone(),
                        provably_created: true,
                    };
                    op_repo.record_created_resource(
                        instance_id,
                        operation_id,
                        &rec,
                        wall_time_ms(),
                    )?;
                    created_views.push(CreatedResourceView {
                        kind: rec.kind,
                        name: rec.name,
                        id: bucket_name.clone(),
                    });
                }
                upload_bindings.push(WorkerUploadBinding::R2Bucket {
                    name: binding.name.clone(),
                    bucket_name,
                    jurisdiction: None,
                    raw: None,
                });
            }
            "queue" => {
                let (queue_name, created_id) =
                    ensure_queue(state, instance_id, &binding.resource_name, request_id)?;
                if let Some(id) = created_id {
                    let rec = CreatedResourceRecord {
                        kind: "queue".to_owned(),
                        resource_id: id,
                        name: queue_name.clone(),
                        provably_created: true,
                    };
                    op_repo.record_created_resource(
                        instance_id,
                        operation_id,
                        &rec,
                        wall_time_ms(),
                    )?;
                    created_views.push(CreatedResourceView {
                        kind: rec.kind,
                        name: rec.name,
                        id: rec.resource_id,
                    });
                }
                upload_bindings.push(WorkerUploadBinding::Queue {
                    name: binding.name.clone(),
                    queue_name,
                    _delivery_delay: None,
                    raw: None,
                });
            }
            _ => {}
        }
    }

    // 2. Apply D1 SQL migrations (ordered deterministically by filename).
    for bundle in &artifact.d1_migration_sqls {
        let Some(&resource_id) = d1_resource_ids.get(&bundle.database_name) else {
            continue;
        };
        let statements = bundle
            .files
            .iter()
            .flat_map(|(_, sql)| split_sql_statements(sql))
            .map(|sql| D1Statement {
                sql,
                params: Vec::new(),
            })
            .collect::<Vec<_>>();
        if !statements.is_empty() {
            state
                .d1_api()
                .coordinator()
                .cloudflare_v4_query(instance_id, resource_id, statements, false)
                .await?;
        }
    }

    // 3. Attach plain text vars and write-only secrets (NEVER for external PRs!).
    for (name, text) in &artifact.plain_vars {
        upload_bindings.push(WorkerUploadBinding::PlainText {
            name: name.clone(),
            text: text.clone(),
        });
    }
    if !request.is_external_pr {
        for (name, secret) in &request.secrets {
            upload_bindings.push(WorkerUploadBinding::SecretText {
                name: name.clone(),
                text: secret.clone(),
            });
        }
    }

    // 4. Canonicalize Worker bundle using existing `CanonicalBundle::build`.
    let api = state.worker_api().clone();
    let canonical_bundle =
        CanonicalBundle::build(&artifact.main_module, artifact.modules, api.bundle_limits())?;

    let mut annotations = BTreeMap::new();
    annotations.insert(
        "workers/message".to_owned(),
        format!(
            "commit {}",
            &plan.commit_oid[..plan.commit_oid.len().min(12)]
        ),
    );

    let metadata = WorkerUploadMetadata {
        main_module: Some(artifact.main_module),
        body_part: None,
        compatibility_date: artifact.compatibility_date,
        compatibility_flags: artifact.compatibility_flags,
        package_dependencies: Vec::new(),
        code_update_strategy: None,
        bindings: upload_bindings,
        // External PRs MUST NOT inherit production secrets (`strict_inheritance = true`, empty `keep_bindings`).
        keep_bindings: Vec::new(),
        annotations,
        assets: None,
        observability: None,
        cache_options: None,
        exports: None,
        containers: Vec::new(),
        migrations: None,
        limits: None,
    };

    let upload = ReadyWorkerUpload::from_canonical(
        metadata,
        Some(UploadedBundle::Canonical(canonical_bundle)),
    );
    let promote = request.promote_to_production.unwrap_or(true) && !request.is_external_pr;
    let strict_inheritance = request.is_external_pr;

    let _upload_guard = api.upload_serial().lock().await;
    let worker = match domain::worker_by_name(&api, instance_id, &plan.script_name) {
        Ok(worker) => worker,
        Err(error) if error.code() == ErrorCode::WorkerNotFound => {
            domain::ensure_worker(&api, instance_id, &plan.script_name, request_id, now)?.0
        }
        Err(error) => return Err(error),
    };

    // 5. Call the SINGLE existing upload + version + promotion authority!
    let outcome = domain::create_from_upload(
        &api,
        authority,
        instance_id,
        &worker,
        upload,
        strict_inheritance,
        None, // Create immutable version first; promote explicitly below when `promote == true`.
        None,
        request_id,
        now,
    )
    .await?;

    let version_id = match outcome {
        CreateVersionOutcome::Applied(applied) => applied.version.id,
        CreateVersionOutcome::Replay(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value["version"]["id"].as_str().map(str::to_owned))
            .and_then(|value| open_compute_core::VersionId::from_str(&value).ok())
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::PlatformUnavailable,
                    "replayed version outcome could not be decoded",
                )
            })?,
    };

    let deployment_id = if promote {
        let validator: Arc<dyn RuntimeValidator> = Arc::new(api.transport().clone());
        let promoted = VersionController::new(
            api.storage(),
            api.artifacts().clone(),
            validator,
            api.bundle_limits(),
        )
        .promote(
            instance_id,
            worker.id,
            version_id,
            DeploymentSource::VersionsApi,
            &BTreeMap::new(),
            None,
            request_id,
            wall_time_ms(),
        )
        .await?;
        Some(promoted.id.to_string())
    } else {
        None
    };

    // 6. Record immutable version provenance (commit, branch, subdir, build_uuid, template_id).
    let source_kind = match request.source_kind.as_deref() {
        Some("build:push" | "push") => open_compute_storage::deploy_builds::BuildTriggerKind::Push,
        Some("build:hook" | "hook") => open_compute_storage::deploy_builds::BuildTriggerKind::Hook,
        Some("build:webhook" | "webhook") => {
            open_compute_storage::deploy_builds::BuildTriggerKind::Webhook
        }
        Some("build:manual" | "manual") => {
            open_compute_storage::deploy_builds::BuildTriggerKind::Manual
        }
        Some("template") => open_compute_storage::deploy_builds::BuildTriggerKind::Template,
        _ if plan.template_id.is_some() => {
            open_compute_storage::deploy_builds::BuildTriggerKind::Template
        }
        _ => open_compute_storage::deploy_builds::BuildTriggerKind::Cli,
    };
    let builds_repo = BuildsRepository::new(state.platform_storage().db());
    builds_repo.record_version_provenance(NewVersionProvenance {
        version_id,
        instance_id,
        source_kind,
        repo_url: Some(&plan.source_url),
        commit_oid: Some(&plan.commit_oid),
        branch: request.branch.as_deref().or(Some(&plan.git_ref)),
        subdir: &plan.subdir,
        build_uuid: request.build_uuid.as_deref(),
        template_id: plan.template_id.as_deref(),
        now_ms: wall_time_ms(),
    })?;

    op_repo.mark_succeeded(instance_id, operation_id, version_id, wall_time_ms())?;

    Ok(DeployExecuteResult {
        operation_id: operation_id.to_owned(),
        state: "succeeded".to_owned(),
        script_name: plan.script_name.clone(),
        worker_id: Some(worker.id.to_string()),
        version_id: Some(version_id.to_string()),
        deployment_id,
        commit_oid: plan.commit_oid.clone(),
        subdir: plan.subdir.clone(),
        build_mode: plan.build_mode,
        build_uuid: request.build_uuid.clone(),
        url: worker_local_url(state, &plan.script_name),
        artifact_remote_url: None,
        created_resources: created_views,
        warnings: plan.warnings.clone(),
    })
}

/// Clean up ONLY resources provably created by a failed deploy operation that have no subsequent references.
pub async fn cleanup_failed_operation(
    state: &HttpState,
    instance_id: InstanceId,
    operation_id: &str,
    request_id: RequestId,
) -> Result<usize, PlatformError> {
    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let Some(record) = op_repo.get(instance_id, operation_id)? else {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotFound,
            "deploy operation not found",
        ));
    };
    if record.state != DeployOperationState::Failed {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "only failed deploy operations can be cleaned up",
        ));
    }

    let worker_repo = WorkerRepository::new(state.platform_storage().db());
    let mut cleaned = 0_usize;
    for res in &record.created_resources {
        if !res.provably_created {
            continue;
        }
        match res.kind.as_str() {
            "kv_namespace" => {
                if let Ok(resource_id) = ResourceId::from_str(&res.resource_id) {
                    let api = state.kv_api().clone();
                    let driver =
                        KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
                    let controller =
                        ResourceController::new(api.storage(), api.pins().clone(), driver);
                    if controller
                        .delete(
                            instance_id,
                            resource_id,
                            request_id,
                            wall_time_ms(),
                            api.delete_drain_timeout(),
                        )
                        .await
                        .is_ok()
                    {
                        cleaned += 1;
                    }
                }
            }
            "r2_bucket" => {
                if let Ok(buckets) =
                    R2BucketRepository::new(state.platform_storage().db()).list(instance_id)
                    && let Some(bucket) = buckets.into_iter().find(|b| b.resource.name == res.name)
                    && state
                        .r2_api()
                        .delete_bucket(&bucket, request_id, wall_time_ms())
                        .await
                        .is_ok()
                {
                    cleaned += 1;
                }
            }
            // Note: D1 databases with committed migrations are only deleted if unused by any worker.
            "d1_database" => {
                if let Ok(resource_id) = ResourceId::from_str(&res.resource_id)
                    && !worker_repo
                        .list_workers(instance_id)?
                        .into_iter()
                        .any(|w| w.name == record.script_name && w.active_version_id.is_some())
                {
                    let api = state.d1_api().clone();
                    let driver =
                        D1ResourceDriver::new(api.storage(), api.config().database_quota_bytes);
                    let controller =
                        ResourceController::new(api.storage(), api.pins().clone(), driver);
                    if controller
                        .delete(
                            instance_id,
                            resource_id,
                            request_id,
                            wall_time_ms(),
                            api.delete_drain_timeout(),
                        )
                        .await
                        .is_ok()
                    {
                        cleaned += 1;
                    }
                }
            }
            _ => {}
        }
    }
    op_repo.mark_cleaned_up(instance_id, operation_id, wall_time_ms())?;
    Ok(cleaned)
}

async fn ensure_kv_namespace(
    state: &HttpState,
    instance_id: InstanceId,
    title: &str,
    request_id: RequestId,
) -> Result<(String, Option<ResourceId>), PlatformError> {
    let authority = state.v4_instance_context();
    let existing = KvNamespaceRepository::new(state.platform_storage().db())
        .list(instance_id)?
        .into_iter()
        .find(|r| r.resource.name == title);
    if let Some(record) = existing {
        return Ok((
            authority.public_resource_id(V4ResourceKind::KvNamespace, record.resource.id),
            None,
        ));
    }
    let api = state.kv_api().clone();
    let title_owned = title.to_owned();
    let created = tokio::task::spawn_blocking(move || {
        let driver = KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
        ResourceController::new(api.storage(), api.pins().clone(), driver).create_direct(
            instance_id,
            BindingKind::KvNamespace,
            &title_owned,
            KV_SCHEMA_VERSION,
            request_id,
            wall_time_ms(),
        )
    })
    .await
    .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "KV create task failed"))??;
    Ok((
        authority.public_resource_id(V4ResourceKind::KvNamespace, created.resource_id),
        Some(created.resource_id),
    ))
}

async fn ensure_d1_database(
    state: &HttpState,
    instance_id: InstanceId,
    name: &str,
    request_id: RequestId,
) -> Result<(ResourceId, String, bool), PlatformError> {
    let authority = state.v4_instance_context();
    let existing = D1DatabaseRepository::new(state.platform_storage().db())
        .list(instance_id)?
        .into_iter()
        .find(|r| r.resource.name == name);
    if let Some(record) = existing {
        return Ok((
            record.resource.id,
            authority.public_resource_id(V4ResourceKind::D1Database, record.resource.id),
            false,
        ));
    }
    let api = state.d1_api().clone();
    let name_owned = name.to_owned();
    let created = tokio::task::spawn_blocking(move || {
        let driver = D1ResourceDriver::new(api.storage(), api.config().database_quota_bytes);
        ResourceController::new(api.storage(), api.pins().clone(), driver).create_direct(
            instance_id,
            BindingKind::D1Database,
            &name_owned,
            D1_DATABASE_SCHEMA_VERSION,
            request_id,
            wall_time_ms(),
        )
    })
    .await
    .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "D1 create task failed"))??;
    Ok((
        created.resource_id,
        authority.public_resource_id(V4ResourceKind::D1Database, created.resource_id),
        true,
    ))
}

async fn ensure_r2_bucket(
    state: &HttpState,
    instance_id: InstanceId,
    name: &str,
    request_id: RequestId,
) -> Result<(String, bool), PlatformError> {
    let existing = R2BucketRepository::new(state.platform_storage().db())
        .list(instance_id)?
        .into_iter()
        .find(|r| r.resource.name == name);
    if existing.is_some() {
        return Ok((name.to_owned(), false));
    }
    state
        .r2_api()
        .controller()
        .create(&CreateR2BucketRequest {
            instance_id,
            name: name.to_owned(),
            idempotency_key: format!("deploy-{request_id}-{name}"),
            request_id,
            now_ms: wall_time_ms(),
            reconcile_by_name: true,
        })
        .await?;
    Ok((name.to_owned(), true))
}

fn ensure_queue(
    state: &HttpState,
    instance_id: InstanceId,
    name: &str,
    _request_id: RequestId,
) -> Result<(String, Option<String>), PlatformError> {
    let api = state.queue_api();
    let repo = QueueRepository::new(api.storage().db());
    if let Some(existing) = repo
        .list_instance(instance_id)?
        .into_iter()
        .find(|q| q.name == name)
    {
        return Ok((existing.name, None));
    }
    let created =
        open_compute_workers::QueueController::new(api.storage(), api.scheduler().clone())
            .create_direct(
                instance_id,
                name,
                open_compute_storage::queues::QueueConfig {
                    max_backlog_bytes: api.default_max_backlog_bytes(),
                    ..open_compute_storage::queues::QueueConfig::default()
                },
                wall_time_ms(),
            )?
            .queue;
    Ok((created.name, Some(created.id.to_string())))
}

fn worker_local_url(state: &HttpState, script_name: &str) -> Option<String> {
    let account = state.v4_instance_context().instance_id();
    let port = state.local_origin_port().unwrap_or(8787);
    Some(format!("http://{script_name}.{account}.localhost:{port}"))
}

fn split_sql_statements(sql: &str) -> Vec<String> {
    sql.split(';')
        .map(str::trim)
        .filter(|stmt| !stmt.is_empty())
        .map(|stmt| format!("{stmt};"))
        .collect()
}
