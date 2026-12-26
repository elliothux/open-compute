//! Lease-fenced build scheduler/runner and P29.2 push-intent reconciliation + idempotent outbox consumer.
//!
//! Guarantees:
//! - Canceled or lease-expired builds can NEVER promote a production deployment pointer.
//! - Startup reconciliation checks bare Git refs for leftover `Pending` push intents, committing
//!   only provable updates and pausing unprovable refs.
//! - Outbox consumer processes `Build`, `Queue`, and `Workflow` events idempotently with bounded
//!   retry/backoff and dead-letter caps.

use super::logs::{BuildLogBuffer, ChunkedRedactor, instance_build_log_store};
use super::previews;
use crate::deploy::{DeployExecuteRequest, RequestedBuildMode, execute_deploy};
use crate::http::HttpState;
use open_compute_artifacts::resolve_commit_oid;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, RequestId, VersionId, wall_time_ms};
use open_compute_storage::deploy_builds::{
    ArtifactOutboxEventRecord, ArtifactPushRepository, BuildJobRecord, BuildJobStatus,
    BuildTriggerKind, BuildsRepository, NewBuildJob, OutboxTargetKind, OwnedOutboxEvent,
    PendingIntentResolution, PushIntentReconcileSummary, RepoSourceKind,
};
use open_compute_storage::worker_repository::{DeploymentSource, WorkerRepository};
use open_compute_workers::{RuntimeValidator, VersionController};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

/// Default build job lease duration (60 seconds).
pub const DEFAULT_BUILD_LEASE_TTL_MS: i64 = 60_000;
/// Maximum delivery attempts for a push outbox event before dead-lettering.
pub const MAX_OUTBOX_ATTEMPTS: i64 = 5;
/// Base retry backoff for failed outbox delivery (5 seconds).
pub const OUTBOX_RETRY_BACKOFF_MS: i64 = 5_000;

/// Startup reconciliation for P29.2 Git push intents.
///
/// For every leftover `Pending` push intent in SQLite:
/// - Inspect the bare repository ref on disk.
/// - If the bare repo ref equals `intent.new_oid`, provably commit the intent + enqueue outbox events.
/// - Otherwise (ref is absent, still `old_oid`, or diverged), mark the intent `Paused` so no new
///   auto-deploys run on that ref until an operator inspects/resumes it.
pub fn reconcile_push_intents(
    state: &HttpState,
    instance_id: InstanceId,
) -> Result<PushIntentReconcileSummary, PlatformError> {
    let db = state.platform_storage().db();
    let push_repo = ArtifactPushRepository::new(db);
    let builds_repo = BuildsRepository::new(db);
    let git = state.artifact_api().git();

    push_repo.reconcile_pending_intents(instance_id, wall_time_ms(), |intent| {
        let bare_path = git.path(intent.repo_id);
        let current_oid = resolve_commit_oid(&bare_path, Some(&intent.ref_name)).ok();
        if current_oid.as_deref() == Some(intent.new_oid.as_str()) {
            let connections = builds_repo
                .find_connections_for_artifact_repo(instance_id, intent.repo_id)
                .unwrap_or_default();
            let branch = intent
                .ref_name
                .strip_prefix("refs/heads/")
                .unwrap_or(&intent.ref_name);
            let mut events = Vec::new();
            for conn in connections {
                if conn.branch == branch || conn.preview_enabled {
                    let payload = serde_json::json!({
                        "connection_id": conn.id,
                        "worker_id": conn.worker_id.to_string(),
                        "repo_id": intent.repo_id.to_string(),
                        "branch": branch,
                        "commit_oid": intent.new_oid,
                        "push_intent_id": intent.id,
                    })
                    .to_string();
                    events.push(OwnedOutboxEvent {
                        event_id: format!("evt_{}_{}", intent.id, conn.id),
                        target_kind: OutboxTargetKind::Build,
                        target_ref: conn.id,
                        payload_json: payload,
                    });
                }
            }
            PendingIntentResolution::CommitWithOutbox(events)
        } else {
            PendingIntentResolution::Pause
        }
    })
}

/// Process due `artifact_outbox_events` idempotently (Builds, Queues, Workflows).
pub async fn process_due_outbox_events(
    state: &HttpState,
    instance_id: InstanceId,
    limit: usize,
) -> Result<usize, PlatformError> {
    let db = state.platform_storage().db();
    let push_repo = ArtifactPushRepository::new(db);
    let now = wall_time_ms();
    let due = push_repo.list_due_outbox_events(instance_id, now, limit)?;
    let mut delivered = 0_usize;

    for event in due {
        let outcome = dispatch_outbox_event(state, instance_id, &event).await;
        match outcome {
            Ok(()) => {
                if push_repo.mark_outbox_delivered(instance_id, &event.event_id, wall_time_ms())? {
                    delivered += 1;
                }
            }
            Err(_) => {
                let next_retry =
                    wall_time_ms().saturating_add(OUTBOX_RETRY_BACKOFF_MS * (event.attempts + 1));
                let _ = push_repo.record_outbox_failure(
                    instance_id,
                    &event.event_id,
                    MAX_OUTBOX_ATTEMPTS,
                    next_retry,
                    wall_time_ms(),
                );
            }
        }
    }
    Ok(delivered)
}

async fn dispatch_outbox_event(
    state: &HttpState,
    instance_id: InstanceId,
    event: &ArtifactOutboxEventRecord,
) -> Result<(), PlatformError> {
    let payload: serde_json::Value = serde_json::from_str(&event.payload_json).map_err(|_| {
        PlatformError::new(ErrorCode::ConfigInvalid, "outbox payload JSON is invalid")
    })?;
    match event.target_kind {
        OutboxTargetKind::Build => {
            let builds_repo = BuildsRepository::new(state.platform_storage().db());
            // Idempotency: deterministic build_uuid derived from outbox event_id!
            let build_uuid = format!("bld_evt_{}", event.event_id);
            if builds_repo.get_job(instance_id, &build_uuid)?.is_some() {
                return Ok(());
            }
            let conn_id = payload
                .get("connection_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&event.target_ref);
            let Some(conn) = builds_repo.get_connection(instance_id, conn_id)? else {
                return Ok(());
            };
            let branch = payload
                .get("branch")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&conn.branch);
            let commit_oid = payload
                .get("commit_oid")
                .and_then(serde_json::Value::as_str);
            builds_repo.enqueue_job(NewBuildJob {
                build_uuid: &build_uuid,
                instance_id,
                connection_id: Some(&conn.id),
                hook_id: None,
                worker_id: conn.worker_id,
                trigger_kind: BuildTriggerKind::Push,
                commit_oid,
                branch,
                now_ms: wall_time_ms(),
            })?;
            Ok(())
        }
        OutboxTargetKind::Queue => {
            use sha2::Digest as _;
            let api = state.queue_api();
            let queue = open_compute_storage::queues::QueueRepository::new(api.storage().db())
                .list_instance(instance_id)?
                .into_iter()
                .find(|q| q.name == event.target_ref || q.id.to_string() == event.target_ref)
                .ok_or_else(|| {
                    PlatformError::new(ErrorCode::ResourceNotFound, "outbox target queue not found")
                })?;
            let msg = open_compute_storage::scheduler::QueueMessageInput {
                content_type: open_compute_storage::scheduler::QueueContentType::Json,
                body: event.payload_json.as_bytes().to_vec(),
                delay_seconds: None,
            };
            let digest = sha2::Sha256::digest(event.event_id.as_bytes());
            let mut uuid_bytes = [0_u8; 16];
            uuid_bytes.copy_from_slice(&digest[..16]);
            let request_uuid = uuid::Uuid::from_bytes(uuid_bytes);
            api.scheduler().enqueue_queue(
                &open_compute_storage::scheduler::QueueEnqueueRequest {
                    queue_id: queue.id,
                    request_id: request_uuid,
                    output_gate: false,
                    lifecycle_generation: queue.lifecycle_generation,
                    config_generation: queue.config_generation,
                    batch_delay_seconds: None,
                    messages: vec![msg],
                },
                wall_time_ms(),
            )?;
            Ok(())
        }
        OutboxTargetKind::Workflow => {
            use base64::Engine as _;
            let api = state.workflow_api();
            let definition =
                open_compute_storage::workflows::WorkflowRepository::new(api.storage().db())
                    .definitions(
                        instance_id,
                        Some(&event.target_ref),
                        None,
                        open_compute_storage::catalog_page::CatalogSort::CreatedAt,
                        open_compute_storage::catalog_page::CatalogDirection::Asc,
                        None,
                        100,
                    )?
                    .items
                    .into_iter()
                    .find(|d| d.name == event.target_ref || d.id.to_string() == event.target_ref)
                    .ok_or_else(|| {
                        PlatformError::new(
                            ErrorCode::ResourceNotFound,
                            "outbox target workflow not found",
                        )
                    })?;
            // Deterministic workflow instance ID guarantees idempotency across retries!
            let wf_instance_id = format!("git-{}", event.event_id);
            let payload_b64 =
                base64::engine::general_purpose::STANDARD.encode(event.payload_json.as_bytes());
            let op_id = open_compute_core::WorkflowOperationId::generate();
            let requests = [(
                op_id,
                Some(wf_instance_id.as_str()),
                open_compute_workers::WorkflowCreateInput {
                    payload_base64: &payload_b64,
                    retention: None,
                    schedule: None,
                },
            )];
            let _ = open_compute_workers::WorkflowController::new(
                api.storage(),
                api.scheduler(),
                api.limits(),
            )
            .create_batch(
                instance_id,
                definition.id,
                open_compute_core::WorkflowOperationId::generate(),
                &requests,
                wall_time_ms(),
            )?;
            Ok(())
        }
    }
}

/// Claim and execute the next queued build job under a strict lease fence.
///
/// Returns `Ok(Some(job))` if a job was claimed and processed, or `Ok(None)` if queue is empty.
pub async fn run_next_build_job(
    state: &HttpState,
    instance_id: InstanceId,
    lease_owner: &str,
    lease_ttl_ms: i64,
    is_external_pr: bool,
) -> Result<Option<BuildJobRecord>, PlatformError> {
    let db = state.platform_storage().db();
    let repo = BuildsRepository::new(db);

    // Expire any stale leased jobs first so dead workers cannot hold slots forever.
    let now = wall_time_ms();
    for stale in repo.list_expired_leased_jobs(instance_id, now)? {
        let _ = repo.expire_stale_job(instance_id, &stale.build_uuid, "BUILD_LEASE_EXPIRED", now);
    }

    let Some(claimed) = repo.claim_next_job(instance_id, lease_owner, lease_ttl_ms, now)? else {
        return Ok(None);
    };
    let finished = execute_claimed_job(
        state,
        instance_id,
        claimed,
        lease_owner,
        lease_ttl_ms,
        is_external_pr,
    )
    .await?;
    Ok(Some(finished))
}

/// Execute a specific already-claimed build job through the unified deploy pipeline,
/// strictly fencing production promotion behind lease ownership & cancellation checks.
pub async fn execute_claimed_job(
    state: &HttpState,
    instance_id: InstanceId,
    job: BuildJobRecord,
    lease_owner: &str,
    lease_ttl_ms: i64,
    is_external_pr: bool,
) -> Result<BuildJobRecord, PlatformError> {
    let db = state.platform_storage().db();
    let repo = BuildsRepository::new(db);
    let log_store = instance_build_log_store(state.platform_storage().data_dir().root());
    let mut log_buf =
        BuildLogBuffer::new(ChunkedRedactor::new(open_compute_core::Redactor::new(), 0));
    log_buf.push_line(&format!(
        "[build] claimed build_uuid={} branch={} lease_owner={lease_owner}",
        job.build_uuid, job.branch
    ));

    // Transition Initializing -> Running (fenced by lease_owner!).
    let running_job = match repo.transition_to_running(
        instance_id,
        &job.build_uuid,
        lease_owner,
        job.commit_oid.as_deref(),
        lease_ttl_ms,
        wall_time_ms(),
    ) {
        Ok(updated) => updated,
        Err(error) => {
            // Job was canceled or lease lost before running.
            return repo.get_job(instance_id, &job.build_uuid)?.ok_or(error);
        }
    };

    let connection = match running_job.connection_id.as_deref() {
        Some(conn_id) => repo.get_connection(instance_id, conn_id)?,
        None => None,
    };
    let worker = WorkerRepository::new(db).get_worker(instance_id, running_job.worker_id)?;
    let is_prod_branch = !is_external_pr
        && connection
            .as_ref()
            .is_none_or(|conn| conn.branch == running_job.branch);

    let trigger_label = match running_job.trigger_kind {
        BuildTriggerKind::Cli => "cli",
        BuildTriggerKind::Push => "push",
        BuildTriggerKind::Hook => "hook",
        BuildTriggerKind::Webhook => "webhook",
        BuildTriggerKind::Template => "template",
        BuildTriggerKind::Manual => "manual",
    };

    // Build DeployExecuteRequest — ALWAYS pass promote_to_production = Some(false) first so
    // we verify the lease/cancel fence BEFORE moving the production pointer!
    let mut deploy_req = DeployExecuteRequest {
        git_ref: running_job
            .commit_oid
            .clone()
            .or_else(|| Some(running_job.branch.clone())),
        script_name: Some(worker.name.clone()),
        build_mode: RequestedBuildMode::Auto,
        acknowledge_d1_migrations: true,
        promote_to_production: Some(false),
        is_external_pr,
        build_uuid: Some(running_job.build_uuid.clone()),
        source_kind: Some(format!("build:{trigger_label}")),
        branch: Some(running_job.branch.clone()),
        ..DeployExecuteRequest::default()
    };

    if let Some(conn) = &connection {
        deploy_req.subdir = Some(conn.subdir.clone());
        match conn.repo_source_kind {
            RepoSourceKind::Artifact => {
                if let Some(repo_id) = conn.repo_id {
                    deploy_req.local_bare_repo = Some(state.artifact_api().git().path(repo_id));
                    deploy_req.source_url = conn
                        .repo_url
                        .clone()
                        .or_else(|| Some(format!("artifacts:{repo_id}")));
                }
            }
            RepoSourceKind::External => {
                deploy_req.source_url = conn.repo_url.clone();
            }
        }
    }

    let request_id = RequestId::generate();
    let outcome = execute_deploy(state, deploy_req, request_id).await;

    match outcome {
        Ok(deploy_result) => {
            log_buf.push_line(&format!(
                "[build] version={} commit={} built successfully",
                deploy_result.version_id.as_deref().unwrap_or("none"),
                deploy_result.commit_oid
            ));
            let (log_bytes, _) = log_buf.finish();
            let log_sha = log_store.store(&log_bytes).ok();

            let Some(version_id) = deploy_result
                .version_id
                .as_deref()
                .and_then(|v| VersionId::from_str(v).ok())
            else {
                let failed = repo.complete_job_failed(
                    instance_id,
                    &running_job.build_uuid,
                    lease_owner,
                    "VERSION_MISSING",
                    log_sha.as_deref(),
                    wall_time_ms(),
                )?;
                return Ok(failed);
            };

            // CRITICAL LEASE FENCE: verify the job is STILL owned by `lease_owner` and NOT canceled/expired
            // BEFORE creating a preview route or promoting production traffic!
            let current = repo.get_job(instance_id, &running_job.build_uuid)?;
            let still_valid = current.as_ref().is_some_and(|j| {
                j.status == BuildJobStatus::Running
                    && j.lease_owner.as_deref() == Some(lease_owner)
                    && j.lease_expires_at_ms
                        .is_some_and(|exp| exp > wall_time_ms())
            });
            if !still_valid {
                // Late result after cancel or lease expiry: NEVER promote production!
                return Ok(current.unwrap_or(running_job));
            }

            let preview_route_id = if !is_prod_branch {
                let preview = previews::upsert_branch_preview(
                    state,
                    instance_id,
                    worker.id,
                    &worker.name,
                    &running_job.branch,
                    version_id,
                )?;
                Some(preview.id)
            } else {
                None
            };

            // Atomically fence completion in SQLite first — if canceled/expired concurrently, this
            // returns an error and we DO NOT promote production!
            let Ok(completed) = repo.complete_job_succeeded(
                instance_id,
                &running_job.build_uuid,
                lease_owner,
                version_id,
                preview_route_id.as_deref(),
                log_sha.as_deref(),
                wall_time_ms(),
            ) else {
                return Ok(repo
                    .get_job(instance_id, &running_job.build_uuid)?
                    .unwrap_or(running_job));
            };

            if is_prod_branch {
                let api = state.worker_api();
                let validator: Arc<dyn RuntimeValidator> = Arc::new(api.transport().clone());
                let _ = VersionController::new(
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
            }

            Ok(completed)
        }
        Err(error) => {
            log_buf.push_line(&format!("[build] failed: {}", error.code().as_str()));
            let (log_bytes, _) = log_buf.finish();
            let log_sha = log_store.store(&log_bytes).ok();
            match repo.complete_job_failed(
                instance_id,
                &running_job.build_uuid,
                lease_owner,
                error.code().as_str(),
                log_sha.as_deref(),
                wall_time_ms(),
            ) {
                Ok(failed) => Ok(failed),
                Err(_) => Ok(repo
                    .get_job(instance_id, &running_job.build_uuid)?
                    .unwrap_or(running_job)),
            }
        }
    }
}
