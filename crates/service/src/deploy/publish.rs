//! Unified Publisher (`BuildArtifact -> PublishVersion`).
//!
//! Persists durable `deploy_operations` & provably-created resource IDs, provisions missing
//! bindings, runs ordered D1 SQL migrations via `__open_compute_migrations`, publishes Worker
//! code and/or static assets through `workers_http::v4::domain` + `VersionController`, persists
//! version ID and `version_provenance` before promotion, and supports provable-only cleanup.

use super::executor::{AssetBundle, BuildArtifact};
use super::inspect::StaticProjectInspection;
use super::{CreatedResourceView, DeployExecuteRequest, DeployExecuteResult, DeployPlan};
use crate::cloudflare_v4::V4ResourceKind;
use crate::http::HttpState;
use crate::workers_http::WorkerApiState;
use crate::workers_http::v4::domain;
use crate::workers_http::v4::model::{
    WorkerUploadAssets, WorkerUploadAssetsConfig, WorkerUploadBinding, WorkerUploadMetadata,
};
use crate::workers_http::v4::multipart::{ReadyWorkerUpload, UploadedBundle};
use base64::Engine as _;
use bytes::Bytes;
use futures::stream;
use open_compute_core::{
    BindingKind, ErrorCode, InstanceId, PlatformError, QueueId, RequestId, ResourceId,
    ResourceState, VersionId, wall_time_ms,
};
use open_compute_storage::assets::{AssetUploadRepository, NewAssetUploadEntry};
use open_compute_storage::d1::{D1_DATABASE_SCHEMA_VERSION, D1DatabaseRepository, D1Migration};
use open_compute_storage::deploy_builds::{
    BuildTriggerKind, BuildsRepository, CreatedResourceRecord, DeployOperationRecord,
    DeployOperationRepository, DeployOperationState, NewDeployOperation, NewVersionProvenance,
};
use open_compute_storage::kv::{KV_SCHEMA_VERSION, KvNamespaceRepository};
use open_compute_storage::queues::QueueRepository;
use open_compute_storage::r2::R2BucketRepository;
use open_compute_storage::resources::ResourceRepository;
use open_compute_storage::worker_repository::{DeploymentSource, WorkerRepository};
use open_compute_workers::{
    CanonicalBundle, CreateR2BucketRequest, CreateVersionOutcome, D1ResourceDriver,
    KvResourceDriver, QueueController, ResourceController, RuntimeValidator, VersionController,
};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;
use std::sync::Arc;

const ASSET_SESSION_TTL_MS: i64 = 60 * 60 * 1000;
const ASSET_MAX_OPEN_SESSIONS: u32 = 4;
const ASSET_JWT_HEADER: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

/// Per-resource outcome reported by [`cleanup_failed_operation`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct CleanupResult {
    /// Number of provably created resources deleted (or already absent).
    pub cleaned: usize,
    /// Number of resources skipped because they are referenced or not provably created.
    pub skipped: usize,
    /// Per-resource deletion errors; when non-empty the operation stays `failed` for retry.
    pub errors: Vec<String>,
    /// True only when all deletions succeeded (no errors) and operation transitioned to `cleaned_up`.
    pub cleaned_up: bool,
}

/// Execute resource provisioning, D1 migrations, immutable Worker/assets version creation,
/// provenance persistence, and optional production promotion.
pub async fn publish_artifact(
    state: &HttpState,
    plan: &DeployPlan,
    inspection: &StaticProjectInspection,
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

    if op_record.state == DeployOperationState::Succeeded
        && let Some(version_id) = op_record.version_id
    {
        return Ok(result_from_existing(
            state,
            instance_id,
            plan,
            request,
            &op_record,
            "succeeded",
            Some(version_id),
        ));
    }

    // Concurrent retry guard: never re-enter an already running operation or active cleanup.
    if op_record.state == DeployOperationState::Running {
        if op_record.error_code.as_deref()
            == Some(DeployOperationRepository::CLEANUP_IN_PROGRESS_ERROR_CODE)
        {
            return Err(PlatformError::new(
                ErrorCode::IdempotencyConflict,
                "deploy operation cleanup is in progress; retry after cleanup completes",
            ));
        }
        return Ok(result_from_existing(
            state,
            instance_id,
            plan,
            request,
            &op_record,
            "running",
            op_record.version_id,
        ));
    }

    let claimed = match op_repo.mark_running(instance_id, &operation_id, now) {
        Ok(record) => record,
        Err(error) if error.code() == ErrorCode::IdempotencyConflict => {
            let current = op_repo.get(instance_id, &operation_id)?.ok_or(error)?;
            if current.state == DeployOperationState::Running
                && current.error_code.as_deref()
                    == Some(DeployOperationRepository::CLEANUP_IN_PROGRESS_ERROR_CODE)
            {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "deploy operation cleanup is in progress; retry after cleanup completes",
                ));
            }
            let label = match current.state {
                DeployOperationState::Succeeded => "succeeded",
                DeployOperationState::Running => "running",
                DeployOperationState::Planned => "planned",
                DeployOperationState::Failed => "failed",
                DeployOperationState::CleanedUp => "cleaned_up",
            };
            return Ok(result_from_existing(
                state,
                instance_id,
                plan,
                request,
                &current,
                label,
                current.version_id,
            ));
        }
        Err(error) => return Err(error),
    };

    match publish_inner(
        state,
        instance_id,
        &operation_id,
        claimed.version_id,
        claimed.created_resources,
        plan,
        inspection,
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

#[allow(clippy::too_many_arguments)]
async fn publish_inner(
    state: &HttpState,
    instance_id: InstanceId,
    operation_id: &str,
    existing_version_id: Option<VersionId>,
    existing_created: Vec<CreatedResourceRecord>,
    plan: &DeployPlan,
    inspection: &StaticProjectInspection,
    artifact: BuildArtifact,
    request: &DeployExecuteRequest,
    request_id: RequestId,
) -> Result<DeployExecuteResult, PlatformError> {
    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let now = wall_time_ms();
    let promote = request.promote_to_production.unwrap_or(true) && !request.is_external_pr;
    let version_request_id = deterministic_operation_request_id(operation_id)?;
    let api = state.worker_api().clone();
    let authority = state.v4_instance_context();

    let mut created_views: Vec<CreatedResourceView> = existing_created
        .iter()
        .filter(|r| r.provably_created)
        .map(|r| CreatedResourceView {
            kind: r.kind.clone(),
            name: r.name.clone(),
            id: r.resource_id.clone(),
        })
        .collect();

    // Recovery fast-path: if a prior attempt already created and recorded `version_id`,
    // skip provisioning, D1 migrations, and upload, and only reconcile provenance + promotion.
    if let Some(version_id) = existing_version_id {
        let _upload_guard = api.upload_serial().lock().await;
        let worker = domain::worker_by_name(&api, instance_id, &plan.script_name)?;
        ensure_version_provenance(state, instance_id, version_id, plan, request)?;
        let deployment_id =
            reconcile_promotion(&api, instance_id, &worker, version_id, promote, request_id)
                .await?;
        op_repo.mark_succeeded(instance_id, operation_id, version_id, wall_time_ms())?;
        return Ok(DeployExecuteResult {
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
        });
    }

    let mut upload_bindings = Vec::new();
    let mut d1_resource_ids: BTreeMap<String, ResourceId> = BTreeMap::new();
    let decl_by_name: BTreeMap<&str, _> = inspection
        .bindings
        .iter()
        .map(|b| (b.binding_name.as_str(), b))
        .collect();

    // 1. Provision or reuse every declared binding using the exact resolved plan identity.
    for binding in &plan.bindings {
        match binding.kind.as_str() {
            "kv_namespace" => {
                let (public_id, created) = ensure_kv_namespace(
                    state,
                    instance_id,
                    binding.existing_id.as_deref(),
                    &binding.resource_name,
                    request_id,
                )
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
                let (resource_id, public_id, created) = ensure_d1_database(
                    state,
                    instance_id,
                    binding.existing_id.as_deref(),
                    &binding.resource_name,
                    request_id,
                )
                .await?;
                d1_resource_ids.insert(binding.name.clone(), resource_id);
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
                let (bucket_id, bucket_name, created) =
                    ensure_r2_bucket(state, instance_id, &binding.resource_name, request_id)
                        .await?;
                if created {
                    let rec = CreatedResourceRecord {
                        kind: "r2_bucket".to_owned(),
                        resource_id: bucket_id.to_string(),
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
                        id: bucket_id.to_string(),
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
            "vectorize" => {
                upload_bindings.push(WorkerUploadBinding::Vectorize {
                    name: binding.name.clone(),
                    index_name: binding.resource_name.clone(),
                    raw: None,
                });
            }
            "durable_object_namespace" => {
                let decl = decl_by_name.get(binding.name.as_str()).ok_or_else(|| {
                    PlatformError::new(
                        ErrorCode::ConfigInvalid,
                        "Durable Object binding declaration missing from inspection",
                    )
                })?;
                upload_bindings.push(WorkerUploadBinding::DurableObjectNamespace {
                    name: binding.name.clone(),
                    class_name: decl
                        .class_name
                        .clone()
                        .unwrap_or_else(|| binding.resource_name.clone()),
                    script_name: decl.script_name.clone(),
                });
            }
            "workflow" => {
                let decl = decl_by_name.get(binding.name.as_str()).ok_or_else(|| {
                    PlatformError::new(
                        ErrorCode::ConfigInvalid,
                        "Workflow binding declaration missing from inspection",
                    )
                })?;
                upload_bindings.push(WorkerUploadBinding::Workflow {
                    name: binding.name.clone(),
                    workflow_name: decl
                        .workflow_name
                        .clone()
                        .unwrap_or_else(|| binding.resource_name.clone()),
                    class_name: decl.class_name.clone(),
                    script_name: decl.script_name.clone(),
                    raw: None,
                });
            }
            "assets" => {
                // Attached alongside WorkerUploadMetadata.assets below.
            }
            other => {
                let _ = other;
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "unsupported binding kind cannot be published",
                ));
            }
        }
    }

    // 2. Apply D1 SQL migrations idempotently through `__open_compute_migrations` ledger.
    for bundle in &artifact.d1_migration_sqls {
        let Some(&resource_id) = d1_resource_ids.get(&bundle.binding_name) else {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 migration bundle references an unresolved binding",
            ));
        };
        let mut migrations = Vec::with_capacity(bundle.files.len());
        for (idx, (file_name, sql)) in bundle.files.iter().enumerate() {
            // Validate SQL statement boundaries before submitting to D1.
            let stmts = split_sql_statements(sql)?;
            if stmts.is_empty() {
                return Err(PlatformError::new(
                    ErrorCode::D1SqlInvalid,
                    "D1 migration contains no executable SQL statements",
                ));
            }
            let id = u32::try_from(idx + 1).map_err(|_| {
                PlatformError::new(ErrorCode::ResourceLimitExceeded, "too many D1 migrations")
            })?;
            let sha256: [u8; 32] = Sha256::digest(sql.as_bytes()).into();
            migrations.push(D1Migration {
                id,
                name: file_name.clone(),
                sha256,
                sql: sql.clone(),
            });
        }
        if !migrations.is_empty() {
            state
                .d1_api()
                .coordinator()
                .apply_migrations(instance_id, resource_id, migrations, wall_time_ms())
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

    // 4. Stage validated static assets through AssetUploadRepository + workerd_assets if present.
    if let Some(binding_name) = inspection.assets_binding.as_deref()
        && artifact.assets.as_ref().and_then(|a| a.binding.as_deref()) != Some(binding_name)
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "declared assets binding requires a validated assets directory bundle",
        ));
    }
    let assets_meta = if let Some(asset_bundle) = artifact.assets.as_ref() {
        if let Some(binding_name) = asset_bundle.binding.as_deref() {
            upload_bindings.push(WorkerUploadBinding::Assets {
                name: binding_name.to_owned(),
            });
        }
        Some(stage_static_assets(&api, instance_id, &plan.script_name, asset_bundle, now).await?)
    } else {
        None
    };

    // 5. Canonicalize Worker bundle (or omit for assets-only projects).
    let uploaded_bundle = if let Some(main_module) = artifact.main_module.as_deref() {
        let canonical_bundle =
            CanonicalBundle::build(main_module, artifact.modules, api.bundle_limits())?;
        Some(UploadedBundle::Canonical(canonical_bundle))
    } else {
        if assets_meta.is_none() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "deployment artifact contains neither a Worker main module nor static assets",
            ));
        }
        None
    };

    let mut annotations = BTreeMap::new();
    annotations.insert(
        "workers/message".to_owned(),
        format!(
            "commit {}",
            &plan.commit_oid[..plan.commit_oid.len().min(12)]
        ),
    );

    let metadata = WorkerUploadMetadata {
        main_module: artifact.main_module,
        body_part: None,
        compatibility_date: artifact.compatibility_date,
        compatibility_flags: artifact.compatibility_flags,
        package_dependencies: Vec::new(),
        code_update_strategy: None,
        bindings: upload_bindings,
        keep_bindings: Vec::new(),
        annotations,
        assets: assets_meta,
        observability: None,
        cache_options: None,
        exports: None,
        containers: Vec::new(),
        migrations: None,
        limits: None,
    };

    let upload = ReadyWorkerUpload::from_canonical(metadata, uploaded_bundle);
    let strict_inheritance = request.is_external_pr;

    let _upload_guard = api.upload_serial().lock().await;
    let worker = match domain::worker_by_name(&api, instance_id, &plan.script_name) {
        Ok(worker) => worker,
        Err(error) if error.code() == ErrorCode::WorkerNotFound => {
            domain::ensure_worker(
                &api,
                instance_id,
                &plan.script_name,
                version_request_id,
                now,
            )?
            .0
        }
        Err(error) => return Err(error),
    };

    // 6. Create immutable version with operation-derived idempotency key (`version_request_id`).
    let outcome = domain::create_from_upload(
        &api,
        authority,
        instance_id,
        &worker,
        upload,
        strict_inheritance,
        None,
        None,
        version_request_id,
        now,
    )
    .await?;

    let version_id = match outcome {
        CreateVersionOutcome::Applied(applied) => applied.version.id,
        CreateVersionOutcome::Replay(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value["version"]["id"].as_str().map(str::to_owned))
            .and_then(|value| VersionId::from_str(&value).ok())
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::PlatformUnavailable,
                    "replayed version outcome could not be decoded",
                )
            })?,
    };

    // 7. Durably persist created `version_id` AND provenance BEFORE promoting production!
    op_repo.record_version_id(instance_id, operation_id, version_id, wall_time_ms())?;
    ensure_version_provenance(state, instance_id, version_id, plan, request)?;

    // 8. Reconcile / promote production pointer if requested.
    let deployment_id =
        reconcile_promotion(&api, instance_id, &worker, version_id, promote, request_id).await?;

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

/// Stage static assets using `AssetUploadRepository`, `ArtifactStore`, and `workerd_assets`,
/// returning `WorkerUploadAssets` compatible with `workers_http::v4::assets::redeem_assets`.
async fn stage_static_assets(
    api: &WorkerApiState,
    instance_id: InstanceId,
    script_name: &str,
    bundle: &AssetBundle,
    now_ms: i64,
) -> Result<WorkerUploadAssets, PlatformError> {
    let entries: Vec<NewAssetUploadEntry> = bundle
        .entries
        .iter()
        .map(|entry| NewAssetUploadEntry {
            path: entry.path.clone(),
            wrangler_hash: entry.wrangler_hash.clone(),
            size: entry.size,
        })
        .collect();
    let expires_at_ms = now_ms.checked_add(ASSET_SESSION_TTL_MS).ok_or_else(|| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "asset session expiry overflowed",
        )
    })?;
    let session_id = uuid::Uuid::now_v7().to_string();
    let repo = AssetUploadRepository::new(api.storage().db());
    let session = repo.create(
        &session_id,
        instance_id,
        script_name,
        &entries,
        now_ms,
        expires_at_ms,
        ASSET_MAX_OPEN_SESSIONS,
    )?;
    let assets_dir =
        crate::workerd_assets::prepare_workerd_assets_dir(api.storage().data_dir().root())?;

    let mut uploaded_hashes = BTreeSet::new();
    for entry in &bundle.entries {
        if !uploaded_hashes.insert(entry.wrangler_hash.as_str()) {
            continue;
        }
        let digest_hex = hex::encode(entry.sha256);
        let payload = Bytes::from(entry.bytes.clone());
        let upload_payload = payload.clone();
        let _reservation = api.artifacts().reserve_version_artifact().await;
        api.artifacts()
            .put_verified(
                stream::once(async move { Ok::<Bytes, std::io::Error>(upload_payload) }),
                &digest_hex,
                entry.size,
            )
            .await?;
        let dir_clone = assets_dir.clone();
        let hex_clone = digest_hex.clone();
        tokio::task::spawn_blocking(move || {
            crate::workerd_assets::materialize_asset_bytes(&dir_clone, &hex_clone, &payload)
        })
        .await
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::AssetStorageUnavailable,
                "static asset materialization task failed",
            )
        })??;
        repo.mark_uploaded(
            &session.id,
            instance_id,
            script_name,
            &entry.wrangler_hash,
            Some(&entry.content_type),
            entry.sha256,
            entry.size,
            wall_time_ms(),
        )?;
    }

    // Mint completion JWT matching `workers_http::v4::assets::AssetTokenClaims` so
    // `domain::create_from_upload` performs standard redeem/validate/consume/release.
    // (`assets.rs` is outside B2 ownership; exposing an internal helper there can remove this.)
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ASSET_JWT_HEADER);
    let claims = serde_json::json!({
        "purpose": "complete",
        "session": session.id,
        "instance_id": instance_id.to_string(),
        "script": script_name,
        "exp": expires_at_ms / 1000,
        "wrangler_single_asset_uploads": false,
    });
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&claims).map_err(|_| {
            PlatformError::new(ErrorCode::PlatformUnavailable, "asset token encode failed")
        })?,
    );
    let signed = format!("{header}.{payload}");
    let signature = api
        .storage()
        .crypto()
        .sign_asset_upload_token(signed.as_bytes());
    let jwt = format!(
        "{signed}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature)
    );

    Ok(WorkerUploadAssets {
        jwt,
        config: WorkerUploadAssetsConfig {
            html_handling: bundle.html_handling.clone(),
            not_found_handling: bundle.not_found_handling.clone(),
            run_worker_first: bundle.run_worker_first.clone(),
            _redirects: None,
            _headers: None,
        },
    })
}

async fn reconcile_promotion(
    api: &WorkerApiState,
    instance_id: InstanceId,
    worker: &open_compute_storage::worker_repository::WorkerRecord,
    version_id: VersionId,
    promote: bool,
    request_id: RequestId,
) -> Result<Option<String>, PlatformError> {
    if !promote {
        return Ok(None);
    }
    let fresh = WorkerRepository::new(api.storage().db()).get_worker(instance_id, worker.id)?;
    if fresh.active_version_id == Some(version_id) {
        return Ok(fresh.active_deployment_id.map(|id| id.to_string()));
    }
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
    Ok(Some(promoted.id.to_string()))
}

fn ensure_version_provenance(
    state: &HttpState,
    instance_id: InstanceId,
    version_id: VersionId,
    plan: &DeployPlan,
    request: &DeployExecuteRequest,
) -> Result<(), PlatformError> {
    let builds_repo = BuildsRepository::new(state.platform_storage().db());
    if builds_repo
        .get_version_provenance(instance_id, version_id)?
        .is_some()
    {
        return Ok(());
    }
    let source_kind = match request.source_kind.as_deref() {
        Some("build:push" | "push") => BuildTriggerKind::Push,
        Some("build:hook" | "hook") => BuildTriggerKind::Hook,
        Some("build:webhook" | "webhook") => BuildTriggerKind::Webhook,
        Some("build:manual" | "manual") => BuildTriggerKind::Manual,
        Some("template") => BuildTriggerKind::Template,
        _ if plan.template_id.is_some() => BuildTriggerKind::Template,
        _ => BuildTriggerKind::Cli,
    };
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
    Ok(())
}

/// Clean up ONLY resources provably created by a failed deploy operation that have no active
/// Worker references. Never marks `cleaned_up` if any resource deletion fails, and fences
/// active cleanup against concurrent retries.
pub async fn cleanup_failed_operation(
    state: &HttpState,
    instance_id: InstanceId,
    operation_id: &str,
    request_id: RequestId,
) -> Result<CleanupResult, PlatformError> {
    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let (record, prior_error_code) =
        op_repo.begin_cleanup(instance_id, operation_id, wall_time_ms())?;
    if record.state == DeployOperationState::CleanedUp {
        return Ok(CleanupResult {
            cleaned_up: true,
            ..CleanupResult::default()
        });
    }

    let db = state.platform_storage().db();
    let referenced = match collect_active_referenced_resources(db, instance_id) {
        Ok(referenced) => referenced,
        Err(err) => {
            let restore = prior_error_code.as_deref().unwrap_or("CLEANUP_INCOMPLETE");
            let _ = op_repo.abort_cleanup(instance_id, operation_id, restore, wall_time_ms());
            return Err(err);
        }
    };
    let mut result = CleanupResult::default();

    for res in &record.created_resources {
        if !res.provably_created {
            result.skipped += 1;
            continue;
        }
        match res.kind.as_str() {
            "kv_namespace" => match ResourceId::from_str(&res.resource_id) {
                Ok(resource_id) => {
                    if referenced.resource_ids.contains(&resource_id) {
                        result.skipped += 1;
                        continue;
                    }
                    match is_resource_absent_or_tombstoned(db, instance_id, resource_id) {
                        Ok(true) => {
                            result.cleaned += 1;
                            continue;
                        }
                        Ok(false) => {}
                        Err(err) => {
                            result.errors.push(format!(
                                "kv_namespace:{}:{}",
                                res.name,
                                err.code().as_str()
                            ));
                            continue;
                        }
                    }
                    let api = state.kv_api().clone();
                    let driver =
                        KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
                    let controller =
                        ResourceController::new(api.storage(), api.pins().clone(), driver);
                    match controller
                        .delete(
                            instance_id,
                            resource_id,
                            request_id,
                            wall_time_ms(),
                            api.delete_drain_timeout(),
                        )
                        .await
                    {
                        Ok(_) => result.cleaned += 1,
                        Err(err) if is_delete_error_cleaned(err.code()) => {
                            result.cleaned += 1;
                        }
                        Err(err) => {
                            result.errors.push(format!(
                                "kv_namespace:{}:{}",
                                res.name,
                                err.code().as_str()
                            ));
                        }
                    }
                }
                Err(_) => result
                    .errors
                    .push(format!("kv_namespace:{}:INVALID_ID", res.name)),
            },
            "r2_bucket" => match ResourceId::from_str(&res.resource_id) {
                Ok(resource_id) => {
                    if referenced.resource_ids.contains(&resource_id) {
                        result.skipped += 1;
                        continue;
                    }
                    match R2BucketRepository::new(db).list(instance_id) {
                        Ok(buckets) => {
                            let Some(bucket) =
                                buckets.into_iter().find(|b| b.resource.id == resource_id)
                            else {
                                result.cleaned += 1;
                                continue;
                            };
                            if bucket.resource.state == ResourceState::Tombstoned {
                                result.cleaned += 1;
                                continue;
                            }
                            match state
                                .r2_api()
                                .delete_bucket(&bucket, request_id, wall_time_ms())
                                .await
                            {
                                Ok(_) => result.cleaned += 1,
                                Err(err) if is_delete_error_cleaned(err.code()) => {
                                    result.cleaned += 1;
                                }
                                Err(err) => {
                                    result.errors.push(format!(
                                        "r2_bucket:{}:{}",
                                        res.name,
                                        err.code().as_str()
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            result.errors.push(format!(
                                "r2_bucket:{}:{}",
                                res.name,
                                err.code().as_str()
                            ));
                        }
                    }
                }
                Err(_) => result
                    .errors
                    .push(format!("r2_bucket:{}:INVALID_ID", res.name)),
            },
            "d1_database" => match ResourceId::from_str(&res.resource_id) {
                Ok(resource_id) => {
                    if referenced.resource_ids.contains(&resource_id) {
                        result.skipped += 1;
                        continue;
                    }
                    match is_resource_absent_or_tombstoned(db, instance_id, resource_id) {
                        Ok(true) => {
                            result.cleaned += 1;
                            continue;
                        }
                        Ok(false) => {}
                        Err(err) => {
                            result.errors.push(format!(
                                "d1_database:{}:{}",
                                res.name,
                                err.code().as_str()
                            ));
                            continue;
                        }
                    }
                    let api = state.d1_api().clone();
                    match crate::cloudflare_v4::d1::guarded_delete_d1_database(
                        &api,
                        instance_id,
                        resource_id,
                        request_id,
                        wall_time_ms(),
                    )
                    .await
                    {
                        Ok(()) => result.cleaned += 1,
                        Err(err) if is_delete_error_cleaned(err.code()) => {
                            result.cleaned += 1;
                        }
                        Err(err) => {
                            result.errors.push(format!(
                                "d1_database:{}:{}",
                                res.name,
                                err.code().as_str()
                            ));
                        }
                    }
                }
                Err(_) => result
                    .errors
                    .push(format!("d1_database:{}:INVALID_ID", res.name)),
            },
            "queue" => match QueueId::from_str(&res.resource_id) {
                Ok(queue_id) => {
                    if referenced.queue_ids.contains(&queue_id) {
                        result.skipped += 1;
                        continue;
                    }
                    let api = state.queue_api();
                    match QueueRepository::new(db).list_instance(instance_id) {
                        Ok(queues) => {
                            let Some(queue) = queues.into_iter().find(|q| q.id == queue_id) else {
                                result.cleaned += 1;
                                continue;
                            };
                            match QueueController::new(api.storage(), api.scheduler().clone())
                                .delete(
                                    instance_id,
                                    queue.id,
                                    queue.lifecycle_generation,
                                    false,
                                    request_id,
                                    wall_time_ms(),
                                ) {
                                Ok(_) => result.cleaned += 1,
                                Err(err) if err.code() == ErrorCode::ResourceNotFound => {
                                    result.cleaned += 1;
                                }
                                Err(err) => result.errors.push(format!(
                                    "queue:{}:{}",
                                    res.name,
                                    err.code().as_str()
                                )),
                            }
                        }
                        Err(err) => result.errors.push(format!(
                            "queue:{}:{}",
                            res.name,
                            err.code().as_str()
                        )),
                    }
                }
                Err(_) => result.errors.push(format!("queue:{}:INVALID_ID", res.name)),
            },
            other => {
                result
                    .errors
                    .push(format!("{other}:{}:UNSUPPORTED_CLEANUP_KIND", res.name));
            }
        }
    }

    if result.errors.is_empty() {
        op_repo.mark_cleaned_up(instance_id, operation_id, wall_time_ms())?;
        result.cleaned_up = true;
    } else {
        let restore = prior_error_code.as_deref().unwrap_or("CLEANUP_INCOMPLETE");
        let _ = op_repo.abort_cleanup(instance_id, operation_id, restore, wall_time_ms());
    }
    Ok(result)
}

pub(crate) const fn is_delete_error_cleaned(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::ResourceNotFound)
}

fn is_resource_absent_or_tombstoned(
    db: &open_compute_storage::control_db::ControlDb,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<bool, PlatformError> {
    match ResourceRepository::new(db).get(instance_id, resource_id) {
        Ok(record) => Ok(record.state == ResourceState::Tombstoned),
        Err(err) if err.code() == ErrorCode::ResourceNotFound => Ok(true),
        Err(err) => Err(err),
    }
}

/// Bounded automatic cleanup pass for stale failed deploy operations that never created a version.
pub async fn cleanup_stale_failed_operations(
    state: &HttpState,
    instance_id: InstanceId,
    min_age_ms: i64,
    max_ops: usize,
) -> Result<usize, PlatformError> {
    let op_repo = DeployOperationRepository::new(state.platform_storage().db());
    let now = wall_time_ms();
    let cutoff = now.saturating_sub(min_age_ms.max(0));
    let candidates: Vec<String> = op_repo
        .list_stale_failed_cleanup_candidates(instance_id, cutoff, max_ops.clamp(1, 50))?
        .into_iter()
        .map(|op| op.operation_id)
        .collect();
    let mut cleaned_ops = 0_usize;
    for op_id in candidates {
        if let Ok(res) =
            cleanup_failed_operation(state, instance_id, &op_id, RequestId::generate()).await
            && res.cleaned_up
        {
            cleaned_ops += 1;
        }
    }
    Ok(cleaned_ops)
}

struct ReferencedResources {
    resource_ids: HashSet<ResourceId>,
    queue_ids: HashSet<QueueId>,
}

fn collect_active_referenced_resources(
    db: &open_compute_storage::control_db::ControlDb,
    instance_id: InstanceId,
) -> Result<ReferencedResources, PlatformError> {
    let worker_repo = WorkerRepository::new(db);
    let mut out = ReferencedResources {
        resource_ids: HashSet::new(),
        queue_ids: HashSet::new(),
    };
    for worker in worker_repo.list_workers(instance_id)? {
        let Some(active_version_id) = worker.active_version_id else {
            continue;
        };
        let snapshot =
            worker_repo.version_snapshot(instance_id, worker.id, active_version_id, false)?;
        for binding in snapshot.bindings {
            out.resource_ids.insert(binding.resource_id);
        }
        for queue in snapshot.queue_bindings {
            out.queue_ids.insert(queue.queue_id);
        }
    }
    Ok(out)
}

async fn ensure_kv_namespace(
    state: &HttpState,
    instance_id: InstanceId,
    explicit_id: Option<&str>,
    title: &str,
    request_id: RequestId,
) -> Result<(String, Option<ResourceId>), PlatformError> {
    let authority = state.v4_instance_context();
    let list = KvNamespaceRepository::new(state.platform_storage().db()).list(instance_id)?;
    let by_name = list.iter().find(|r| r.resource.name == title);
    if let Some(target_id) = explicit_id {
        let by_id = list.iter().find(|r| {
            authority.public_resource_id(V4ResourceKind::KvNamespace, r.resource.id) == target_id
        });
        let Some(record) = by_id else {
            return Err(PlatformError::new(
                ErrorCode::ResourceNotFound,
                "KV namespace ID from deploy plan was not found",
            ));
        };
        if let Some(name_match) = by_name
            && name_match.resource.id != record.resource.id
        {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "KV namespace ID conflicts with a different namespace with the same title",
            ));
        }
        return Ok((target_id.to_owned(), None));
    }
    if let Some(record) = by_name {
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
    explicit_id: Option<&str>,
    name: &str,
    request_id: RequestId,
) -> Result<(ResourceId, String, bool), PlatformError> {
    let authority = state.v4_instance_context();
    let list = D1DatabaseRepository::new(state.platform_storage().db()).list(instance_id)?;
    let by_name = list.iter().find(|r| r.resource.name == name);
    if let Some(target_id) = explicit_id {
        let by_id = list.iter().find(|r| {
            authority.public_resource_id(V4ResourceKind::D1Database, r.resource.id) == target_id
        });
        let Some(record) = by_id else {
            return Err(PlatformError::new(
                ErrorCode::ResourceNotFound,
                "D1 database ID from deploy plan was not found",
            ));
        };
        if let Some(name_match) = by_name
            && name_match.resource.id != record.resource.id
        {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 database ID conflicts with a different database with the same name",
            ));
        }
        return Ok((record.resource.id, target_id.to_owned(), false));
    }
    if let Some(record) = by_name {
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
) -> Result<(ResourceId, String, bool), PlatformError> {
    if let Some(existing) = R2BucketRepository::new(state.platform_storage().db())
        .list(instance_id)?
        .into_iter()
        .find(|r| r.resource.name == name)
    {
        return Ok((existing.resource.id, existing.resource.name, false));
    }
    match state
        .r2_api()
        .controller()
        .create(&CreateR2BucketRequest {
            instance_id,
            name: name.to_owned(),
            idempotency_key: format!("deploy-{request_id}-{name}"),
            request_id,
            now_ms: wall_time_ms(),
            reconcile_by_name: false,
        })
        .await
    {
        Ok(bucket) => Ok((bucket.resource.id, bucket.resource.name, true)),
        Err(error) if error.code() == ErrorCode::ResourceNameConflict => {
            let existing = R2BucketRepository::new(state.platform_storage().db())
                .list(instance_id)?
                .into_iter()
                .find(|r| r.resource.name == name)
                .ok_or(error)?;
            Ok((existing.resource.id, existing.resource.name, false))
        }
        Err(error) => Err(error),
    }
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
    let created = QueueController::new(api.storage(), api.scheduler().clone())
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

fn deterministic_operation_request_id(operation_id: &str) -> Result<RequestId, PlatformError> {
    let mut hasher = Sha256::new();
    hasher.update(b"open-compute/deploy-operation-request-id/v1\0");
    hasher.update(operation_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    RequestId::from_uuid(uuid::Uuid::from_bytes(bytes))
}

fn result_from_existing(
    state: &HttpState,
    instance_id: InstanceId,
    plan: &DeployPlan,
    request: &DeployExecuteRequest,
    record: &DeployOperationRecord,
    state_label: &str,
    version_id: Option<VersionId>,
) -> DeployExecuteResult {
    let worker_id = domain::worker_by_name(state.worker_api(), instance_id, &plan.script_name)
        .ok()
        .map(|w| w.id.to_string());
    DeployExecuteResult {
        operation_id: record.operation_id.clone(),
        state: state_label.to_owned(),
        script_name: plan.script_name.clone(),
        worker_id,
        version_id: version_id.map(|id| id.to_string()),
        deployment_id: None,
        commit_oid: plan.commit_oid.clone(),
        subdir: plan.subdir.clone(),
        build_mode: plan.build_mode,
        build_uuid: request.build_uuid.clone(),
        url: worker_local_url(state, &plan.script_name),
        artifact_remote_url: None,
        created_resources: record
            .created_resources
            .iter()
            .filter(|r| r.provably_created)
            .map(|r| CreatedResourceView {
                kind: r.kind.clone(),
                name: r.name.clone(),
                id: r.resource_id.clone(),
            })
            .collect(),
        warnings: plan.warnings.clone(),
    }
}

fn worker_local_url(state: &HttpState, script_name: &str) -> Option<String> {
    let account = state.v4_instance_context().instance_id();
    let port = state.local_origin_port().unwrap_or(8787);
    Some(format!("http://{script_name}.{account}.localhost:{port}"))
}

pub(crate) use super::sql::split_sql_statements;
