use super::*;
use crate::PlatformStorage;
use crate::cloudflare_artifacts::{
    ArtifactRepositoryState, CloudflareArtifactsRepository, NewArtifactRepository,
};
use crate::migrations::{current_schema_version, inspect_schema};
use crate::schema_migrations::{DatabaseKind, migrate_to_for_test};
use crate::worker_repository::WorkerRepository;
use open_compute_core::config::DataConfig;
use open_compute_core::{
    ArtifactRepoId, ErrorCode, InstanceId, RequestId, SystemClock, VersionId, WorkerId,
};
use rusqlite::{Connection, params};

fn bootstrap_storage() -> (tempfile::TempDir, PlatformStorage) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = DataConfig {
        path: root.clone(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    };
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    (temp, storage)
}

fn create_worker_and_version(storage: &PlatformStorage, name: &str) -> (WorkerId, VersionId) {
    let instance_id = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let (worker, _) = workers
        .create_worker(instance_id, name, RequestId::generate(), 1_000, 100)
        .unwrap();
    let version_id = VersionId::generate();
    insert_ready_version(storage, worker.id, version_id, 1);
    (worker.id, version_id)
}

fn insert_ready_version(
    storage: &PlatformStorage,
    worker_id: WorkerId,
    version_id: VersionId,
    version_number: i64,
) {
    let digest = [0xAB_u8; 32];
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO worker_versions
                 (id, worker_id, version_number, content_kind, state, artifact_sha256,
                  artifact_size, artifact_schema_version, main_module, worker_code_sha256,
                  loader_schema_version, compatibility_date, compatibility_flags_json,
                  created_at_ms, ready_at_ms)
                 VALUES (?1, ?2, ?3, 'worker', 'ready', ?4, 128, 1, 'index.js', ?4,
                         4, '2026-01-01', X'5B5D', 1000, 1000)",
                params![version_id, worker_id, version_number, digest.as_slice()],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
}

fn create_ready_artifact_repo(storage: &PlatformStorage, name: &str) -> (ArtifactRepoId, i64) {
    let instance_id = storage.identity().instance_id;
    let artifacts = CloudflareArtifactsRepository::new(storage.db());
    let ns = artifacts
        .ensure_namespace(instance_id, "default", None, 1_000)
        .unwrap();
    let repo = artifacts
        .reserve_repository(
            &ns,
            NewArtifactRepository {
                name,
                description: "test repo",
                default_branch: "main",
                read_only: false,
                initial_state: ArtifactRepositoryState::Creating,
                source: None,
                now_ms: 1_000,
            },
        )
        .unwrap();
    let ready = artifacts
        .finish_repository_create(repo.id, true, 1_001)
        .unwrap();
    (ready.id, i64::try_from(ready.generation).unwrap())
}

#[test]
fn migrations_replay_from_v1_and_upgrade_from_v29_to_v32() {
    let (temp, storage) = bootstrap_storage();
    assert_eq!(current_schema_version(), 32);
    assert_eq!(inspect_schema(storage.db()).unwrap(), 32);

    for table in [
        "deploy_operations",
        "artifact_push_intents",
        "artifact_outbox_events",
        "deploy_hooks",
        "build_connections",
        "build_jobs",
        "build_external_deliveries",
        "worker_preview_routes",
        "version_provenance",
    ] {
        let sql = storage.db().table_sql(table).unwrap().unwrap();
        assert!(
            sql.to_ascii_uppercase().contains("STRICT"),
            "{table} must be STRICT"
        );
    }

    // Verify clean incremental upgrade from V29 -> V32.
    let v29_path = temp.path().join("v29-upgrade.sqlite");
    {
        let mut conn = Connection::open(&v29_path).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrate_to_for_test(&mut conn, DatabaseKind::Control, 29);
    }
    let upgraded = crate::control_db::ControlDb::open(&v29_path, 5_000).unwrap();
    upgraded.migrate(&SystemClock).unwrap();
    assert_eq!(inspect_schema(&upgraded).unwrap(), 32);
    assert!(upgraded.table_exists("deploy_operations").unwrap());
    assert!(upgraded.table_exists("artifact_push_intents").unwrap());
    assert!(upgraded.table_exists("build_jobs").unwrap());
    assert!(upgraded.table_exists("version_provenance").unwrap());
}

#[test]
fn deploy_operations_support_idempotent_retry_conflict_and_provable_cleanup() {
    let (_temp, storage) = bootstrap_storage();
    let instance_id = storage.identity().instance_id;
    let (_worker_id, version_id) = create_worker_and_version(&storage, "api-worker");
    let repo = DeployOperationRepository::new(storage.db());

    let commit = "0123456789abcdef0123456789abcdef01234567";
    let first = repo
        .begin_or_resume(NewDeployOperation {
            operation_id: "op-1",
            instance_id,
            source_url: "https://github.com/acme/worker.git",
            commit_oid: commit,
            subdir: "packages/api",
            script_name: "api-worker",
            now_ms: 100,
        })
        .unwrap();
    assert_eq!(first.state, DeployOperationState::Planned);

    // Identical retry resumes cleanly.
    let resumed = repo
        .begin_or_resume(NewDeployOperation {
            operation_id: "op-1",
            instance_id,
            source_url: "https://github.com/acme/worker.git",
            commit_oid: commit,
            subdir: "packages/api",
            script_name: "api-worker",
            now_ms: 105,
        })
        .unwrap();
    assert_eq!(resumed, first);

    // Different commit with same operation_id must fail with IdempotencyConflict.
    let conflict = repo
        .begin_or_resume(NewDeployOperation {
            operation_id: "op-1",
            instance_id,
            source_url: "https://github.com/acme/worker.git",
            commit_oid: "fedcba9876543210fedcba9876543210fedcba98",
            subdir: "packages/api",
            script_name: "api-worker",
            now_ms: 106,
        })
        .unwrap_err();
    assert_eq!(conflict.code(), ErrorCode::IdempotencyConflict);

    let running = repo.mark_running(instance_id, "op-1", 110).unwrap();
    assert_eq!(running.state, DeployOperationState::Running);

    // Concurrent claim of an already-running operation must be rejected (5-F3).
    let concurrent = repo.mark_running(instance_id, "op-1", 111).unwrap_err();
    assert_eq!(concurrent.code(), ErrorCode::IdempotencyConflict);

    // Persist created version_id before promotion and verify it survives mark_failed -> retry (5-F4).
    let op_ver = VersionId::generate();
    let with_ver = repo
        .record_version_id(instance_id, "op-1", op_ver, 111)
        .unwrap();
    assert_eq!(with_ver.version_id, Some(op_ver));

    let created_kv = CreatedResourceRecord {
        kind: "kv_namespace".to_owned(),
        resource_id: "kv-1".to_owned(),
        name: "cache".to_owned(),
        provably_created: true,
    };
    let reused_d1 = CreatedResourceRecord {
        kind: "d1_database".to_owned(),
        resource_id: "d1-existing".to_owned(),
        name: "app-db".to_owned(),
        provably_created: false,
    };
    repo.record_created_resource(instance_id, "op-1", &created_kv, 111)
        .unwrap();
    // Duplicate append is idempotent.
    repo.record_created_resource(instance_id, "op-1", &created_kv, 112)
        .unwrap();
    let with_resources = repo
        .record_created_resource(instance_id, "op-1", &reused_d1, 113)
        .unwrap();
    assert_eq!(with_resources.created_resources.len(), 2);

    let failed = repo
        .mark_failed(instance_id, "op-1", "BUNDLE_INVALID", 120)
        .unwrap();
    assert_eq!(failed.state, DeployOperationState::Failed);
    assert_eq!(failed.error_code.as_deref(), Some("BUNDLE_INVALID"));

    let cleaned = repo.mark_cleaned_up(instance_id, "op-1", 130).unwrap();
    assert_eq!(cleaned.state, DeployOperationState::CleanedUp);
    let provable: Vec<_> = cleaned
        .created_resources
        .iter()
        .filter(|r| r.provably_created)
        .collect();
    assert_eq!(provable.len(), 1);
    assert_eq!(provable[0].resource_id, "kv-1");

    // Second operation succeeds and appears first in list_for_script.
    repo.begin_or_resume(NewDeployOperation {
        operation_id: "op-2",
        instance_id,
        source_url: "https://github.com/acme/worker.git",
        commit_oid: commit,
        subdir: "",
        script_name: "api-worker",
        now_ms: 200,
    })
    .unwrap();
    let succeeded = repo
        .mark_succeeded(instance_id, "op-2", version_id, 210)
        .unwrap();
    assert_eq!(succeeded.state, DeployOperationState::Succeeded);
    assert_eq!(succeeded.version_id, Some(version_id));
    assert_eq!(repo.list(instance_id, 10).unwrap().len(), 2);
    assert_eq!(
        repo.list_for_script(instance_id, "api-worker", 10).unwrap()[0].operation_id,
        "op-2"
    );
}

#[test]
fn push_intents_commit_outbox_atomically_and_reconcile_pauses_unprovable_refs() {
    let (_temp, storage) = bootstrap_storage();
    let instance_id = storage.identity().instance_id;
    let (repo_id, generation) = create_ready_artifact_repo(&storage, "app-repo");
    let push_repo = ArtifactPushRepository::new(storage.db());

    let old_oid = "0000000000000000000000000000000000000000";
    let new_oid_1 = "1111111111111111111111111111111111111111";
    let new_oid_2 = "2222222222222222222222222222222222222222";
    let new_oid_3 = "3333333333333333333333333333333333333333";

    // Normal atomic commit + outbox enqueue.
    let pending = push_repo
        .record_pending_intent(NewPushIntent {
            id: "intent-1",
            instance_id,
            repo_id,
            repo_generation: generation,
            ref_name: "refs/heads/main",
            old_oid,
            new_oid: new_oid_1,
            now_ms: 1_000,
        })
        .unwrap();
    assert_eq!(pending.state, PushIntentState::Pending);

    let (committed, outbox) = push_repo
        .commit_intent_with_outbox(
            instance_id,
            "intent-1",
            &[
                NewOutboxEvent {
                    event_id: "evt-build-1",
                    target_kind: OutboxTargetKind::Build,
                    target_ref: "conn-1",
                    payload_json: r#"{"commit":"1111"}"#,
                },
                NewOutboxEvent {
                    event_id: "evt-queue-1",
                    target_kind: OutboxTargetKind::Queue,
                    target_ref: "queue-1",
                    payload_json: r#"{"event":"push"}"#,
                },
            ],
            1_050,
        )
        .unwrap();
    assert_eq!(committed.state, PushIntentState::Committed);
    assert_eq!(outbox.len(), 2);

    // Outbox delivery and bounded retry -> dead_letter.
    let due = push_repo
        .list_due_outbox_events(instance_id, 1_050, 10)
        .unwrap();
    assert_eq!(due.len(), 2);
    assert!(
        push_repo
            .mark_outbox_delivered(instance_id, "evt-build-1", 1_060)
            .unwrap()
    );
    assert!(
        !push_repo
            .mark_outbox_delivered(instance_id, "evt-build-1", 1_061)
            .unwrap()
    );
    let retried = push_repo
        .record_outbox_failure(instance_id, "evt-queue-1", 2, 2_000, 1_070)
        .unwrap();
    assert_eq!(retried.state, OutboxEventState::Pending);
    assert_eq!(retried.attempts, 1);
    let dead = push_repo
        .record_outbox_failure(instance_id, "evt-queue-1", 2, 3_000, 2_010)
        .unwrap();
    assert_eq!(dead.state, OutboxEventState::DeadLetter);
    assert_eq!(dead.attempts, 2);

    // Crash recovery: one provably landed intent, one unprovable intent.
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "intent-provable",
            instance_id,
            repo_id,
            repo_generation: generation,
            ref_name: "refs/heads/release",
            old_oid: new_oid_1,
            new_oid: new_oid_2,
            now_ms: 2_100,
        })
        .unwrap();
    push_repo
        .record_pending_intent(NewPushIntent {
            id: "intent-unprovable",
            instance_id,
            repo_id,
            repo_generation: generation,
            ref_name: "refs/heads/main",
            old_oid: new_oid_1,
            new_oid: new_oid_3,
            now_ms: 2_110,
        })
        .unwrap();

    let summary = push_repo
        .reconcile_pending_intents(instance_id, 2_200, |intent| {
            if intent.id == "intent-provable" {
                PendingIntentResolution::CommitWithOutbox(vec![OwnedOutboxEvent {
                    event_id: "evt-reconciled".to_owned(),
                    target_kind: OutboxTargetKind::Workflow,
                    target_ref: "wf-1".to_owned(),
                    payload_json: "{}".to_owned(),
                }])
            } else {
                PendingIntentResolution::Pause
            }
        })
        .unwrap();
    assert_eq!(summary.committed_intents.len(), 1);
    assert_eq!(summary.paused_intents.len(), 1);
    assert_eq!(summary.paused_intents[0].id, "intent-unprovable");
    assert!(
        push_repo
            .is_ref_paused(instance_id, repo_id, "refs/heads/main")
            .unwrap()
    );
    assert!(
        !push_repo
            .is_ref_paused(instance_id, repo_id, "refs/heads/release")
            .unwrap()
    );

    // New push on paused ref is blocked until explicitly resumed.
    let blocked = push_repo
        .record_pending_intent(NewPushIntent {
            id: "intent-blocked",
            instance_id,
            repo_id,
            repo_generation: generation,
            ref_name: "refs/heads/main",
            old_oid: new_oid_3,
            new_oid: new_oid_1,
            now_ms: 2_300,
        })
        .unwrap_err();
    assert_eq!(blocked.code(), ErrorCode::ResourceNotReady);

    assert_eq!(
        push_repo
            .resume_paused_ref(instance_id, repo_id, "refs/heads/main", 2_400)
            .unwrap(),
        1
    );
    assert!(
        !push_repo
            .is_ref_paused(instance_id, repo_id, "refs/heads/main")
            .unwrap()
    );
}

#[test]
fn deploy_hooks_store_digests_only_dedupe_queued_and_initializing_and_respect_rotation_revocation()
{
    let (_temp, storage) = bootstrap_storage();
    let instance_id = storage.identity().instance_id;
    let (worker_id, _) = create_worker_and_version(&storage, "hook-worker");
    let hooks = DeployHookRepository::new(storage.db());
    let builds = BuildsRepository::new(storage.db());

    // Plaintext token rejected (must be 64-char lowercase hex SHA-256 digest).
    let bad = hooks
        .create(NewDeployHook {
            id: "hook-bad",
            instance_id,
            worker_id,
            name: "prod",
            branch: "main",
            token_sha256: "plaintext-secret-token",
            rate_limit_per_min: 30,
            now_ms: 1_000,
        })
        .unwrap_err();
    assert_eq!(bad.code(), ErrorCode::ConfigInvalid);

    let digest_v1 = sha256_hex(b"secret-hook-token-v1");
    let created = hooks
        .create(NewDeployHook {
            id: "hook-1",
            instance_id,
            worker_id,
            name: "prod",
            branch: "main",
            token_sha256: &digest_v1,
            rate_limit_per_min: 30,
            now_ms: 1_000,
        })
        .unwrap();
    assert_eq!(created.token_sha256, digest_v1);
    assert_eq!(
        hooks.list_for_worker(instance_id, worker_id).unwrap().len(),
        1
    );

    // First trigger WITHOUT a build connection must be rejected before enqueueing (5-F12).
    assert_eq!(
        hooks
            .trigger_or_dedupe_build(instance_id, &digest_v1, "build-missing", None, None, 1_050)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );

    // Create one compatible build connection for this Worker so the hook resolves it uniquely.
    builds
        .create_connection(NewBuildConnection {
            id: "conn-hook-1",
            instance_id,
            worker_id,
            repo_source_kind: RepoSourceKind::External,
            repo_id: None,
            repo_url: Some("https://github.com/acme/hook-app.git"),
            branch: "main",
            subdir: ".",
            build_command: None,
            root_dir: ".",
            preview_enabled: true,
            webhook_secret_sha256: None,
            now_ms: 1_000,
        })
        .unwrap();

    // First trigger creates a new queued build with the resolved connection_id persisted.
    let first = hooks
        .trigger_or_dedupe_build(instance_id, &digest_v1, "build-1", None, None, 1_100)
        .unwrap();
    assert!(!first.deduplicated);
    assert_eq!(first.job.build_uuid, "build-1");
    assert_eq!(first.job.connection_id.as_deref(), Some("conn-hook-1"));
    assert_eq!(first.job.status, BuildJobStatus::Queued);

    // Second trigger while queued returns the EXACT same build_uuid!
    let dedup_queued = hooks
        .trigger_or_dedupe_build(instance_id, &digest_v1, "build-2", None, None, 1_110)
        .unwrap();
    assert!(dedup_queued.deduplicated);
    assert_eq!(dedup_queued.job.build_uuid, "build-1");

    // Claiming transitions build-1 to initializing; trigger STILL returns build-1!
    let claimed = builds
        .claim_next_job(instance_id, "runner-1", 30_000, 1_200)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.status, BuildJobStatus::Initializing);
    let dedup_init = hooks
        .trigger_or_dedupe_build(instance_id, &digest_v1, "build-3", None, None, 1_210)
        .unwrap();
    assert!(dedup_init.deduplicated);
    assert_eq!(dedup_init.job.build_uuid, "build-1");

    // Once build-1 enters running, a new trigger MUST enqueue a fresh build!
    builds
        .transition_to_running(instance_id, "build-1", "runner-1", None, 30_000, 1_300)
        .unwrap();
    let fresh = hooks
        .trigger_or_dedupe_build(instance_id, &digest_v1, "build-4", None, None, 1_310)
        .unwrap();
    assert!(!fresh.deduplicated);
    assert_eq!(fresh.job.build_uuid, "build-4");

    // Rotate invalidates v1 and accepts v2.
    let digest_v2 = sha256_hex(b"secret-hook-token-v2");
    hooks
        .rotate_token_sha256(instance_id, "hook-1", &digest_v2)
        .unwrap();
    assert!(
        hooks
            .lookup_active_by_token_sha256(instance_id, &digest_v1)
            .unwrap()
            .is_none()
    );
    assert!(
        hooks
            .lookup_active_by_token_sha256(instance_id, &digest_v2)
            .unwrap()
            .is_some()
    );

    // Revoke rejects subsequent triggers and rotation.
    hooks.revoke(instance_id, "hook-1", 1_400).unwrap();
    assert_eq!(
        hooks
            .trigger_or_dedupe_build(instance_id, &digest_v2, "build-5", None, None, 1_410)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotFound
    );
    assert_eq!(
        hooks
            .rotate_token_sha256(instance_id, "hook-1", &digest_v1)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotReady
    );
}

#[test]
fn builds_lease_fences_block_late_promotion_after_cancel_or_expiry_and_teardown_previews() {
    let (_temp, storage) = bootstrap_storage();
    let instance_id = storage.identity().instance_id;
    let (worker_id, v1) = create_worker_and_version(&storage, "builds-worker");
    let v2 = VersionId::generate();
    insert_ready_version(&storage, worker_id, v2, 2);
    let builds = BuildsRepository::new(storage.db());

    let conn = builds
        .create_connection(NewBuildConnection {
            id: "conn-ext",
            instance_id,
            worker_id,
            repo_source_kind: RepoSourceKind::External,
            repo_id: None,
            repo_url: Some("https://github.com/acme/site.git"),
            branch: "main",
            subdir: "",
            build_command: Some("npm run build"),
            root_dir: "",
            preview_enabled: true,
            webhook_secret_sha256: Some(&sha256_hex(b"wh-secret")),
            now_ms: 1_000,
        })
        .unwrap();
    assert_eq!(conn.repo_source_kind, RepoSourceKind::External);
    assert_eq!(
        builds
            .find_connections_for_external_url(instance_id, "https://github.com/acme/site.git")
            .unwrap()
            .len(),
        1
    );

    // Webhook delivery deduplication across providers.
    assert!(
        builds
            .record_external_delivery(instance_id, WebhookProvider::Github, "deliv-1", 1_100)
            .unwrap()
    );
    assert!(
        !builds
            .record_external_delivery(instance_id, WebhookProvider::Github, "deliv-1", 1_105)
            .unwrap()
    );
    assert!(
        builds
            .record_external_delivery(instance_id, WebhookProvider::Gitlab, "deliv-1", 1_110)
            .unwrap()
    );

    // Cancel blocks late completion!
    let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    builds
        .enqueue_job(NewBuildJob {
            build_uuid: "job-cancel",
            instance_id,
            connection_id: Some("conn-ext"),
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Webhook,
            commit_oid: Some(commit),
            branch: "main",
            now_ms: 2_000,
        })
        .unwrap();
    builds
        .claim_next_job(instance_id, "runner-a", 10_000, 2_100)
        .unwrap()
        .unwrap();
    builds
        .transition_to_running(instance_id, "job-cancel", "runner-a", None, 10_000, 2_200)
        .unwrap();
    builds
        .cancel_job(instance_id, "job-cancel", Some("USER_CANCELED"), 2_300)
        .unwrap();
    assert_eq!(
        builds
            .complete_job_succeeded(instance_id, "job-cancel", "runner-a", v1, None, None, 2_400)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotReady
    );

    // Expired lease blocks late completion and can be recovered via expire_stale_job!
    builds
        .enqueue_job(NewBuildJob {
            build_uuid: "job-expire",
            instance_id,
            connection_id: Some("conn-ext"),
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Push,
            commit_oid: Some(commit),
            branch: "main",
            now_ms: 3_000,
        })
        .unwrap();
    builds
        .claim_next_job(instance_id, "runner-b", 5_000, 3_100)
        .unwrap()
        .unwrap();
    // Heartbeat works before expiry.
    builds
        .heartbeat_job(instance_id, "job-expire", "runner-b", 5_000, 4_000)
        .unwrap();
    // After 9_000ms lease is expired -> late completion MUST fail!
    assert_eq!(
        builds
            .complete_job_succeeded(instance_id, "job-expire", "runner-b", v1, None, None, 9_000)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotReady
    );
    let expired = builds.list_expired_leased_jobs(instance_id, 9_000).unwrap();
    assert_eq!(expired.len(), 1);
    let failed = builds
        .expire_stale_job(instance_id, "job-expire", "BUILD_LEASE_EXPIRED", 9_100)
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, BuildJobStatus::Failed);

    // Preview route upsert + hostname conflict + branch-delete teardown canceling in-flight branch job.
    let preview = builds
        .upsert_preview_route(UpsertPreviewRoute {
            id: "prev-1",
            instance_id,
            worker_id,
            branch: "feat/login",
            hostname: "feat-login.builds-worker.localhost",
            version_id: v1,
            now_ms: 10_000,
        })
        .unwrap();
    assert_eq!(preview.version_id, v1);
    let updated_preview = builds
        .upsert_preview_route(UpsertPreviewRoute {
            id: "prev-ignored",
            instance_id,
            worker_id,
            branch: "feat/login",
            hostname: "feat-login.builds-worker.localhost",
            version_id: v2,
            now_ms: 10_100,
        })
        .unwrap();
    assert_eq!(updated_preview.id, "prev-1");
    assert_eq!(updated_preview.version_id, v2);
    assert_eq!(
        builds
            .upsert_preview_route(UpsertPreviewRoute {
                id: "prev-conflict",
                instance_id,
                worker_id,
                branch: "feat/other",
                hostname: "feat-login.builds-worker.localhost",
                version_id: v2,
                now_ms: 10_200,
            })
            .unwrap_err()
            .code(),
        ErrorCode::RouteConflict
    );

    builds
        .enqueue_job(NewBuildJob {
            build_uuid: "job-preview-inflight",
            instance_id,
            connection_id: Some("conn-ext"),
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Webhook,
            commit_oid: Some(commit),
            branch: "feat/login",
            now_ms: 10_300,
        })
        .unwrap();
    builds
        .claim_next_job(instance_id, "runner-c", 20_000, 10_400)
        .unwrap()
        .unwrap();
    let teardown = builds
        .teardown_branch_preview(instance_id, worker_id, "feat/login", 10_500)
        .unwrap();
    assert_eq!(
        teardown,
        BranchTeardownResult {
            deleted_routes: 1,
            canceled_jobs: 1,
        }
    );
    assert!(
        builds
            .get_preview_route_by_hostname(instance_id, "feat-login.builds-worker.localhost")
            .unwrap()
            .is_none()
    );
    // Late completion after branch delete MUST be blocked!
    assert_eq!(
        builds
            .complete_job_succeeded(
                instance_id,
                "job-preview-inflight",
                "runner-c",
                v2,
                None,
                None,
                10_600
            )
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNotReady
    );

    // Version provenance persists and is queryable per version & per worker.
    let prov = builds
        .record_version_provenance(NewVersionProvenance {
            version_id: v1,
            instance_id,
            source_kind: BuildTriggerKind::Cli,
            repo_url: Some("https://github.com/acme/site.git"),
            commit_oid: Some(commit),
            branch: Some("main"),
            subdir: "apps/worker",
            build_uuid: None,
            template_id: Some("kv-counter"),
            now_ms: 11_000,
        })
        .unwrap();
    assert_eq!(prov.commit_oid.as_deref(), Some(commit));
    assert_eq!(prov.template_id.as_deref(), Some("kv-counter"));
    assert_eq!(
        builds.get_version_provenance(instance_id, v1).unwrap(),
        Some(prov.clone())
    );
    assert_eq!(
        builds
            .list_provenance_for_worker(instance_id, worker_id, 10)
            .unwrap(),
        vec![prov]
    );

    // Cross-instance isolation check.
    let foreign_instance = InstanceId::generate();
    assert_eq!(
        builds
            .list_connections(foreign_instance)
            .unwrap_err()
            .code(),
        ErrorCode::InstanceNotFound
    );
}

#[test]
fn atomic_webhook_delivery_preview_completion_and_ambiguous_hook_connection() {
    let (_temp, storage) = bootstrap_storage();
    let instance_id = storage.identity().instance_id;
    let (worker_id, v1) = create_worker_and_version(&storage, "atomic-worker");
    let builds = BuildsRepository::new(storage.db());
    let hooks = DeployHookRepository::new(storage.db());

    for cid in ["conn-a", "conn-b"] {
        builds
            .create_connection(NewBuildConnection {
                id: cid,
                instance_id,
                worker_id,
                repo_source_kind: RepoSourceKind::External,
                repo_id: None,
                repo_url: Some("https://github.com/acme/atomic.git"),
                branch: "main",
                subdir: ".",
                build_command: None,
                root_dir: ".",
                preview_enabled: true,
                webhook_secret_sha256: None,
                now_ms: 1_000,
            })
            .unwrap();
    }

    // Ambiguous connections require explicit connection_id (5-F12).
    let digest = sha256_hex(b"ambig-hook-token");
    hooks
        .create(NewDeployHook {
            id: "hook-ambig",
            instance_id,
            worker_id,
            name: "ambig",
            branch: "main",
            token_sha256: &digest,
            rate_limit_per_min: 10,
            now_ms: 1_000,
        })
        .unwrap();
    assert_eq!(
        hooks
            .trigger_or_dedupe_build(instance_id, &digest, "b-ambig", None, None, 1_100)
            .unwrap_err()
            .code(),
        ErrorCode::ConfigInvalid
    );
    let explicit = hooks
        .trigger_or_dedupe_build(
            instance_id,
            &digest,
            "b-explicit",
            Some("conn-b"),
            None,
            1_100,
        )
        .unwrap();
    assert_eq!(explicit.job.connection_id.as_deref(), Some("conn-b"));

    // Atomic webhook delivery + enqueue job (5-F11).
    let enqueued = builds
        .record_external_delivery_and_enqueue_job(
            instance_id,
            WebhookProvider::Github,
            "gh-atomic-1",
            NewBuildJob {
                build_uuid: "bld-atomic-1",
                instance_id,
                connection_id: Some("conn-a"),
                hook_id: None,
                worker_id,
                trigger_kind: BuildTriggerKind::Webhook,
                commit_oid: Some("1111111111111111111111111111111111111111"),
                branch: "feat/atomic",
                now_ms: 1_200,
            },
            1_200,
        )
        .unwrap();
    assert!(enqueued.is_some());
    let dup = builds
        .record_external_delivery_and_enqueue_job(
            instance_id,
            WebhookProvider::Github,
            "gh-atomic-1",
            NewBuildJob {
                build_uuid: "bld-atomic-dup",
                instance_id,
                connection_id: Some("conn-a"),
                hook_id: None,
                worker_id,
                trigger_kind: BuildTriggerKind::Webhook,
                commit_oid: Some("1111111111111111111111111111111111111111"),
                branch: "feat/atomic",
                now_ms: 1_201,
            },
            1_201,
        )
        .unwrap();
    assert!(dup.is_none());
    assert!(
        builds
            .get_job(instance_id, "bld-atomic-dup")
            .unwrap()
            .is_none()
    );

    // Atomic preview upsert + job completion rejects canceled job without leaving orphan route (5-F13).
    builds
        .cancel_job(instance_id, "b-explicit", Some("TEST"), 1_250)
        .unwrap();
    let claim = builds
        .claim_next_job(instance_id, "runner-atomic", 10_000, 1_300)
        .unwrap()
        .unwrap();
    assert_eq!(claim.build_uuid, "bld-atomic-1");
    builds
        .cancel_job(instance_id, "bld-atomic-1", Some("BRANCH_DELETED"), 1_350)
        .unwrap();
    assert!(
        builds
            .upsert_preview_and_complete_job_succeeded(
                instance_id,
                "bld-atomic-1",
                "runner-atomic",
                UpsertPreviewRoute {
                    id: "prv-orphan",
                    instance_id,
                    worker_id,
                    branch: "feat/atomic",
                    hostname: "feat-atomic.atomic-worker.localhost",
                    version_id: v1,
                    now_ms: 1_400,
                },
                None,
            )
            .is_err()
    );
    assert!(
        builds
            .get_preview_route_by_hostname(instance_id, "feat-atomic.atomic-worker.localhost")
            .unwrap()
            .is_none()
    );

    // Atomic webhook delivery + branch teardown (5-F11).
    let td = builds
        .record_external_delivery_and_teardown_branch(
            instance_id,
            WebhookProvider::Github,
            "gh-atomic-del-1",
            worker_id,
            "feat/atomic",
            1_500,
        )
        .unwrap();
    assert!(td.is_some());
    assert!(
        builds
            .record_external_delivery_and_teardown_branch(
                instance_id,
                WebhookProvider::Github,
                "gh-atomic-del-1",
                worker_id,
                "feat/atomic",
                1_501,
            )
            .unwrap()
            .is_none()
    );

    // Publishing version record + expired published job reconciliation (5-F13).
    builds
        .enqueue_job(NewBuildJob {
            build_uuid: "bld-pub-reconcile",
            instance_id,
            connection_id: Some("conn-a"),
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Push,
            commit_oid: Some("2222222222222222222222222222222222222222"),
            branch: "main",
            now_ms: 2_000,
        })
        .unwrap();
    builds
        .claim_next_job(instance_id, "runner-p", 1_000, 2_000)
        .unwrap()
        .unwrap();
    builds
        .transition_to_running(
            instance_id,
            "bld-pub-reconcile",
            "runner-p",
            None,
            1_000,
            2_050,
        )
        .unwrap();
    let publishing = builds
        .record_job_version_for_publish(
            instance_id,
            "bld-pub-reconcile",
            "runner-p",
            v1,
            None,
            1_000,
            2_100,
        )
        .unwrap();
    assert_eq!(publishing.status, BuildJobStatus::Running);
    assert_eq!(publishing.version_id, Some(v1));
    let reconciled = builds
        .reconcile_expired_published_job(instance_id, "bld-pub-reconcile", v1, 3_200)
        .unwrap()
        .unwrap();
    assert_eq!(reconciled.status, BuildJobStatus::Succeeded);
}
