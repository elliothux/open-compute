use super::*;
use crate::object_storage::connect_object_backend;

struct RejectWrites;

impl Write for RejectWrites {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("rejected"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn report_helpers_cover_all_statuses_bounds_and_write_failures() {
    let report = DoctorReport {
        schema_version: 1,
        command: "doctor",
        result: "failed",
        checks: vec![
            ok("ok", "ok", Some("value".to_owned())),
            warning("warning", "warning", None),
            failed("failed", ErrorCode::ConfigInvalid, "failed", None),
            skipped("skipped", "skipped"),
        ],
    };
    assert!(report.failed());
    let mut human = Vec::new();
    report.write(&mut human, false).unwrap();
    let human = String::from_utf8(human).unwrap();
    for status in ["ok", "warning", "failed", "skipped"] {
        assert!(human.contains(status));
    }
    let mut json = Vec::new();
    report.write(&mut json, true).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json).unwrap()["result"],
        "failed"
    );
    assert_eq!(
        report.write(&mut RejectWrites, false).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        report.write(&mut RejectWrites, true).unwrap_err().code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(bound_value("aéz", 3), "aé");
    assert_eq!(bound_value("aéz", 2), "a");
}

#[test]
fn workflow_doctor_fails_closed_when_authority_is_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let loaded = LoadedConfig {
        path: root.path().join("open-compute.toml"),
        config: open_compute_core::PlatformConfig::local_test_config(),
        env: crate::config_load::InstanceEnv::empty(),
    };
    let check = workflow::inspect(&loaded, &root.path().join("missing"));
    assert_eq!(check.name, "workflow_authority");
    assert_eq!(check.status, CheckStatus::Failed);
    assert!(check.code.is_some());
    assert_eq!(check.value, None);
}

#[test]
fn ai_provider_readiness_is_local_and_requires_resolvable_credentials() {
    assert_eq!(
        inspect_ai_provider_config(&AiConfig::default(), ServiceScope::User).unwrap(),
        "backends=0 embedding_profiles=0 embedding_models=0 generation_models=0 reranking_models=0 vlm_models=0"
    );
    let mut config = AiConfig::default();
    let missing_secret = tempfile::tempdir().unwrap().path().join("missing-secret");
    config.backends.insert(
        "offline".to_owned(),
        open_compute_core::AiBackendConfig {
            protocol: open_compute_core::AiBackendProtocol::OpenAiEmbeddingsV1,
            endpoint: "https://provider.invalid/v1/embeddings".to_owned(),
            auth: AiAuthConfig::Bearer {
                secret: open_compute_core::SecretReference {
                    env: None,
                    file: Some(missing_secret),
                },
            },
            headers: Default::default(),
        },
    );
    assert_eq!(
        inspect_ai_provider_config(&config, ServiceScope::User)
            .unwrap_err()
            .code(),
        ErrorCode::SecretRefInvalid
    );
}

#[tokio::test]
async fn full_runtime_checks_require_exclusive_authority_and_skip_missing_remotes() {
    let temporary = tempfile::tempdir().unwrap();
    let data_dir = temporary.path().join("data");
    let mut config = open_compute_core::PlatformConfig::local_test_config();
    config.data.path = data_dir.clone();
    config.data.master_key_file = data_dir.join("keys/master.key");
    let storage = open_compute_storage::PlatformStorage::bootstrap(
        &config.data,
        &open_compute_core::SystemClock,
    )
    .unwrap();
    let loaded = LoadedConfig {
        path: temporary.path().join("open-compute.toml"),
        config,
        env: crate::config_load::InstanceEnv::empty(),
    };

    let busy = inspect_data_root(&loaded.config.data).unwrap();
    assert!(!busy.holds_inspect_lock());
    let mut checks = Vec::new();
    runtime::run_full_extras(&mut checks, &loaded, ServiceScope::User, &busy, None, None).await;
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].status, CheckStatus::Failed);
    assert_eq!(checks[0].code, Some(ErrorCode::DataDirInUse.as_str()));

    drop(busy);
    drop(storage);
    let available = inspect_data_root(&loaded.config.data).unwrap();
    assert!(available.holds_inspect_lock());
    checks.clear();
    runtime::run_full_extras(
        &mut checks,
        &loaded,
        ServiceScope::User,
        &available,
        None,
        None,
    )
    .await;
    assert!(checks.iter().any(|check| {
        check.name == "object_storage_canary" && check.status == CheckStatus::Skipped
    }));
    assert!(
        checks
            .iter()
            .any(|check| { check.name == "r2_canary" && check.status == CheckStatus::Skipped })
    );
    assert!(
        checks
            .iter()
            .any(|check| { check.name == "local_fsync" && check.status == CheckStatus::Skipped })
    );
    assert!(
        checks
            .iter()
            .any(|check| { check.name == "runtime_cycle" && check.status == CheckStatus::Skipped })
    );
}

fn bootstrapped_loaded(
    temporary: &tempfile::TempDir,
) -> (LoadedConfig, open_compute_storage::PlatformStorage) {
    let data_dir = temporary.path().join("data");
    let mut config = open_compute_core::PlatformConfig::local_test_config();
    config.data.path = data_dir.clone();
    config.data.master_key_file = data_dir.join("keys/master.key");
    let ObjectStorageConfig::Local(local) = &mut config.object_storage else {
        unreachable!("local test configuration");
    };
    local.path = data_dir.join("objects");
    let storage = open_compute_storage::PlatformStorage::bootstrap(
        &config.data,
        &open_compute_core::SystemClock,
    )
    .unwrap();
    let loaded = LoadedConfig {
        path: temporary.path().join("open-compute.toml"),
        config,
        env: crate::config_load::InstanceEnv::empty(),
    };
    (loaded, storage)
}

#[tokio::test]
async fn doctor_report_basic_covers_bootstrapped_authority() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    drop(storage);
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert_eq!(report.command, "doctor");
    assert_eq!(report.schema_version, 1);
    assert!(report.checks.iter().any(|c| c.name == "config"));
    assert!(report.checks.iter().any(|c| c.name == "data_dir"));
    assert!(report.checks.iter().any(|c| c.name == "sqlite"));
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "object_storage_canary" && c.status == CheckStatus::Skipped)
    );
    let mut out = Vec::new();
    report.write(&mut out, true).unwrap();
    assert!(serde_json::from_slice::<serde_json::Value>(&out).is_ok());
}

#[tokio::test]
async fn doctor_report_missing_data_dir_skips_authority_checks() {
    let temporary = tempfile::tempdir().unwrap();
    let mut config = open_compute_core::PlatformConfig::local_test_config();
    config.data.path = temporary.path().join("missing-data");
    config.data.master_key_file = config.data.path.join("keys/master.key");
    let loaded = LoadedConfig {
        path: temporary.path().join("open-compute.toml"),
        config,
        env: crate::config_load::InstanceEnv::empty(),
    };
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert!(report.failed());
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "data_dir" && c.status == CheckStatus::Failed)
    );
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "sqlite" && c.status == CheckStatus::Skipped)
    );
}

#[tokio::test]
async fn doctor_report_full_skips_when_lock_held() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    drop(storage);
    assert!(report.checks.iter().any(|c| {
        c.name == "object_storage_canary"
            && c.status == CheckStatus::Skipped
            && c.message.contains("exclusive lock")
    }));
}

#[tokio::test]
async fn doctor_report_marks_config_when_metrics_limits_invalid() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut loaded, storage) = bootstrapped_loaded(&temporary);
    drop(storage);
    loaded.config.metrics.max_label_value_bytes = 1;
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    let config = report
        .checks
        .iter()
        .find(|c| c.name == "config")
        .expect("config check");
    assert_eq!(config.status, CheckStatus::Failed);
    assert_eq!(config.code, Some(ErrorCode::LimitInvalid.as_str()));
}

#[tokio::test]
async fn doctor_report_flags_impossible_free_space_thresholds() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut loaded, storage) = bootstrapped_loaded(&temporary);
    drop(storage);
    loaded.config.data.free_space_hard_bytes = u64::MAX;
    loaded.config.data.free_space_soft_bytes = u64::MAX;
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert!(
        report.checks.iter().any(|c| {
            c.name == "free_space" && matches!(c.status, CheckStatus::Failed | CheckStatus::Warning)
        }),
        "{:?}",
        report
            .checks
            .iter()
            .filter(|c| c.name == "free_space")
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn doctor_report_full_with_available_lock_runs_extras() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    drop(storage);
    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "object_storage_canary")
    );
    assert!(report.checks.iter().any(|c| c.name == "runtime_cycle"));
}

#[tokio::test]
async fn doctor_report_full_rejects_unbound_local_authority() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    drop(storage);
    block_runtime_packages(&loaded);

    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    assert_diagnostic(
        &report,
        "object_storage_connectivity",
        CheckStatus::Failed,
        Some(ErrorCode::ObjectStorageAuthorityMismatch),
    );
    assert_diagnostic(&report, "object_storage_canary", CheckStatus::Skipped, None);
}

fn block_runtime_packages(loaded: &LoadedConfig) {
    // Stop full doctor after the storage canaries, before it can create runtime sockets.
    std::fs::write(loaded.config.data.path.join("runtime/packages"), b"blocked").unwrap();
}

fn assert_diagnostic<'a>(
    report: &'a DoctorReport,
    name: &str,
    status: CheckStatus,
    code: Option<ErrorCode>,
) -> &'a DoctorCheck {
    let check = report
        .checks
        .iter()
        .find(|check| check.name == name)
        .unwrap_or_else(|| panic!("missing diagnostic {name}"));
    assert_eq!(check.status, status, "{check:?}");
    assert_eq!(check.code, code.map(ErrorCode::as_str), "{check:?}");
    check
}

#[tokio::test]
async fn local_doctor_checks_capacity_and_full_canaries() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut loaded, storage) = bootstrapped_loaded(&temporary);
    let connected = connect_object_backend(&loaded.config, storage.identity()).unwrap();
    storage
        .bind_object_authority(
            connected.backend.kind(),
            &connected.backend.authority_sha256(),
        )
        .unwrap();
    drop(connected);
    drop(storage);

    block_runtime_packages(&loaded);

    for mode in [DoctorMode::Basic, DoctorMode::Full] {
        for (hard, soft, status, code) in [
            (1, 1, CheckStatus::Ok, None),
            (1, u64::MAX, CheckStatus::Warning, None),
            (
                u64::MAX,
                u64::MAX,
                CheckStatus::Failed,
                Some(ErrorCode::ObjectStorageCapacity),
            ),
        ] {
            let ObjectStorageConfig::Local(local) = &mut loaded.config.object_storage else {
                unreachable!("local test configuration");
            };
            local.free_space_hard_bytes = hard;
            local.free_space_soft_bytes = soft;

            let report = doctor_report(&loaded, mode, ServiceScope::User, None).await;
            let capacity = assert_diagnostic(&report, "local_free_space", status, code);
            assert!(capacity.value.as_deref().unwrap().parse::<u64>().is_ok());
            if status == CheckStatus::Warning {
                assert!(capacity.message.contains("soft limit"));
            }
            if soft == 1 {
                let format = assert_diagnostic(&report, "local_format", CheckStatus::Ok, None);
                assert_eq!(format.value.as_deref(), Some("format_v1"));
                let connectivity = assert_diagnostic(
                    &report,
                    "object_storage_connectivity",
                    CheckStatus::Ok,
                    None,
                );
                assert_eq!(
                    connectivity.value.as_deref(),
                    (mode == DoctorMode::Basic).then_some("local"),
                );
            }
            if mode == DoctorMode::Full {
                assert_diagnostic(
                    &report,
                    "runtime_cycle",
                    CheckStatus::Failed,
                    Some(ErrorCode::PathInvalid),
                );
                assert_diagnostic(
                    &report,
                    "local_fsync",
                    if code.is_some() {
                        CheckStatus::Failed
                    } else {
                        CheckStatus::Ok
                    },
                    code,
                );
                let r2 = if code.is_some() {
                    assert_diagnostic(
                        &report,
                        "r2_canary",
                        CheckStatus::Failed,
                        Some(ErrorCode::R2ProviderUnavailable),
                    )
                } else {
                    assert_diagnostic(&report, "r2_canary", CheckStatus::Ok, None)
                };
                if code.is_none() {
                    assert_eq!(r2.value.as_deref(), Some("single_delete_fallback"));
                }
            }
        }
    }
}

#[tokio::test]
async fn local_doctor_rejects_same_instance_with_a_different_authority_binding() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    let connected = connect_object_backend(&loaded.config, storage.identity()).unwrap();
    let mut wrong_digest = connected.backend.authority_sha256();
    wrong_digest[0] ^= 1;
    storage
        .bind_object_authority(connected.backend.kind(), &wrong_digest)
        .unwrap();
    drop(connected);
    drop(storage);
    block_runtime_packages(&loaded);

    for (mode, detail) in [
        (DoctorMode::Basic, "local_format"),
        (DoctorMode::Full, "local_root"),
    ] {
        let report = doctor_report(&loaded, mode, ServiceScope::User, None).await;
        for name in [detail, "object_storage_connectivity"] {
            assert_diagnostic(
                &report,
                name,
                CheckStatus::Failed,
                Some(ErrorCode::ObjectStorageAuthorityMismatch),
            );
        }
    }
    let root = loaded.config.data.path.join("objects");
    std::fs::rename(root, temporary.path().join("offline-objects")).unwrap();
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert_diagnostic(
        &report,
        "local_root",
        CheckStatus::Failed,
        Some(ErrorCode::ObjectStorageIntegrityError),
    );
}

fn initialize_scheduler(loaded: &LoadedConfig, storage: &open_compute_storage::PlatformStorage) {
    open_compute_storage::scheduler::SchedulerStore::open(
        &storage.data_dir().ensure_scheduler_db().unwrap(),
        loaded.config.data.sqlite_busy_timeout_ms,
        open_compute_core::wall_time_ms(),
        storage.identity().instance_id,
    )
    .unwrap();
}

#[tokio::test]
async fn doctor_reports_catalog_health_and_scheduler_drift() {
    let temporary = tempfile::tempdir().unwrap();
    let (mut loaded, storage) = bootstrapped_loaded(&temporary);
    initialize_scheduler(&loaded, &storage);
    drop(storage);
    loaded.config.data.free_space_hard_bytes = 1;
    loaded.config.data.free_space_soft_bytes = u64::MAX;
    let path = loaded.config.data.path.join("control.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        false,
    )
    .unwrap();
    // Inject an orphan Cron projection and a delivery to a missing dead-letter queue.
    db.execute_batch(
        "PRAGMA journal_mode = DELETE;
         INSERT INTO cron_schedules
             (activation_id, worker_id, version_id, execution_generation, expression,
              expression_sha256, parser_version, next_fire_at_ms, updated_at_ms)
         VALUES ('00000000-0000-7000-8000-000000000001', '00000000-0000-7000-8000-000000000002',
                 '00000000-0000-7000-8000-000000000003', 1, '* * * * *', zeroblob(32), 2, 1, 0);
         INSERT INTO resources
             (id, kind, name, state, availability, availability_code,
              driver_schema_version, created_at_ms, updated_at_ms)
         VALUES ('00000000-0000-7000-8000-000000000005',
                 'kv_namespace', 'degraded', 'ready', 'degraded', 'fixture_degraded', 1, 0, 0);
         PRAGMA foreign_keys = OFF;
         INSERT INTO queue_dlq_pending
             (message_id, source_queue_id, target_queue_id, target_queue_generation,
              terminal_attempts, next_attempt_at_ms, created_at_ms)
         VALUES ('00000000-0000-7000-8000-000000000006', '00000000-0000-7000-8000-000000000007',
                 '00000000-0000-7000-8000-000000000008', 1, 1, 0, 0);",
    )
    .unwrap();
    drop(db);

    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert_diagnostic(&report, "free_space", CheckStatus::Warning, None);
    let catalog = assert_diagnostic(&report, "resource_catalog", CheckStatus::Warning, None);
    assert!(
        catalog
            .value
            .as_deref()
            .unwrap()
            .ends_with("degraded fixture_degraded")
    );
    let code = Some(ErrorCode::SchedulerCorrupt);
    assert_diagnostic(&report, "scheduler_sqlite", CheckStatus::Failed, code);
    for (name, value) in [
        ("scheduler_invariants", "3"),
        (
            "queue_consumer_invariants",
            "orphan_batches=0 unavailable_dlq_targets=1",
        ),
        ("cron_invariants", "parser_mismatch=1 invalid_next_fire=1"),
        ("p2_3_cross_database", "queue=0 cron=1 referrers=0"),
    ] {
        let check = assert_diagnostic(&report, name, CheckStatus::Failed, code);
        assert_eq!(check.value.as_deref(), Some(value));
    }

    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "UPDATE scheduler_identity SET instance_id = ?1",
        [open_compute_core::InstanceId::generate().to_string()],
    )
    .unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        false,
    )
    .unwrap();
    db.execute(
        "UPDATE resources SET id = '00000000-0000-4000-8000-000000000005'",
        [],
    )
    .unwrap();
    drop(db);
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert_diagnostic(
        &report,
        "resource_catalog",
        CheckStatus::Failed,
        Some(ErrorCode::ResourceInvariantViolation),
    );
    let cross = assert_diagnostic(&report, "p2_3_cross_database", CheckStatus::Failed, code);
    assert_eq!(cross.value, None);

    std::fs::remove_file(path).unwrap();
    let report = doctor_report(&loaded, DoctorMode::Basic, ServiceScope::User, None).await;
    assert_diagnostic(
        &report,
        "sqlite",
        CheckStatus::Failed,
        Some(ErrorCode::PathInvalid),
    );
    assert_diagnostic(&report, "scheduler_summary", CheckStatus::Skipped, None);
    loaded.config.data.path = temporary.path().join("missing");
    loaded.config.data.master_key_file = loaded.config.data.path.join("keys/master.key");
    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    let cycle = assert_diagnostic(&report, "runtime_cycle", CheckStatus::Skipped, None);
    assert_eq!(cycle.message, "data directory is missing");
}

#[test]
fn workflow_doctor_reports_pending_receipt_and_interrupted_operation() {
    let temporary = tempfile::tempdir().unwrap();
    let (loaded, storage) = bootstrapped_loaded(&temporary);
    initialize_scheduler(&loaded, &storage);
    drop(storage);
    let root = &loaded.config.data.path;
    let db = rusqlite::Connection::open(root.join("control.sqlite")).unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        false,
    )
    .unwrap();
    // Model a committed purge whose receipt still needs to be swept.
    db.execute_batch(
        "PRAGMA journal_mode = DELETE;
         INSERT INTO workflow_gc_receipts
             (operation_id, instance_id, creation_nonce, creation_operation_id,
              instance_generation, deleted_at_ms)
         VALUES ('00000000-0000-7000-8000-000000000001', '00000000-0000-7000-8000-000000000002',
                 zeroblob(32), '00000000-0000-7000-8000-000000000003', 1, 0);
         INSERT INTO workflow_operation_progress
             (instance_id, operation_id, operation_sequence, creation_nonce, expected_generation,
              target_generation, kind, outcome, decided_at_ms)
         SELECT instance_id, operation_id, 1, creation_nonce, instance_generation,
                instance_generation, 'purge', 'applied', deleted_at_ms
         FROM workflow_gc_receipts;",
    )
    .unwrap();
    let pending = workflow::inspect(&loaded, root);
    assert_eq!(pending.status, CheckStatus::Warning, "{pending:?}");
    assert_eq!(
        pending.value.as_deref(),
        Some("inspected=0 creates=0 releases=0 restarts=0 purges=0 receipt_sweeps=1")
    );

    db.execute_batch(
        "INSERT INTO workflow_mutation_context
             (instance_id, operation_id, creation_nonce, expected_generation, target_generation,
              kind, authorized_at_ms)
         VALUES ('00000000-0000-7000-8000-000000000004', '00000000-0000-7000-8000-000000000005',
                 zeroblob(32), 1, 1, 'purge', 0);",
    )
    .unwrap();
    let interrupted = workflow::inspect(&loaded, root);
    assert_eq!(interrupted.status, CheckStatus::Failed);
    assert_eq!(
        interrupted.code,
        Some(ErrorCode::WorkflowInvariantViolation.as_str())
    );
    assert_eq!(
        interrupted.value.as_deref(),
        Some("identity=0 history=0 referrers=0 operations=1")
    );
}

#[tokio::test]
async fn mock_s3_doctor_reports_provider_capability_and_permission_failure() {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let temporary = tempfile::tempdir().unwrap();
    let (mut loaded, storage) = bootstrapped_loaded(&temporary);
    let mock = open_compute_artifacts::MockS3::spawn("open-compute").await;
    let access = temporary.path().join("access");
    let secret = temporary.path().join("secret");
    for (path, value) in [
        (&access, b"fixture-access".as_slice()),
        (&secret, b"fixture-secret".as_slice()),
    ] {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        options.open(path).unwrap().write_all(value).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(path).unwrap();
    }
    loaded.config.object_storage = ObjectStorageConfig::S3(open_compute_core::S3Config {
        endpoint: mock.endpoint.clone(),
        access_key_id_env: None,
        access_key_id_file: Some(access),
        secret_access_key_env: None,
        secret_access_key_file: Some(secret),
        max_retries: 1,
        request_timeout_ms: 2_000,
        ..Default::default()
    });
    let connected = connect_object_backend(&loaded.config, storage.identity()).unwrap();
    storage
        .bind_object_authority(
            connected.backend.kind(),
            &connected.backend.authority_sha256(),
        )
        .unwrap();
    drop(connected);
    drop(storage);
    block_runtime_packages(&loaded);

    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    assert_diagnostic(&report, "s3_connectivity", CheckStatus::Ok, None);
    let capability = assert_diagnostic(&report, "s3_provider_capability", CheckStatus::Ok, None);
    assert_eq!(capability.value.as_deref(), Some("multi_delete"));
    assert_eq!(mock.object_count(), 2);

    mock.set_fault(open_compute_artifacts::Fault::Permission);
    let report = doctor_report(&loaded, DoctorMode::Full, ServiceScope::User, None).await;
    assert_diagnostic(
        &report,
        "s3_connectivity",
        CheckStatus::Failed,
        Some(ErrorCode::ObjectStorageUnavailable),
    );
    assert_diagnostic(
        &report,
        "s3_provider_capability",
        CheckStatus::Failed,
        Some(ErrorCode::R2ProviderUnavailable),
    );
    assert_eq!(mock.object_count(), 2);
}
