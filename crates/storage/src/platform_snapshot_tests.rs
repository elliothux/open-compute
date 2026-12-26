use super::*;
use crate::PlatformStorage;
use crate::schema_migrations::{DatabaseKind, current_version, migrate_to_for_test};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;

fn data_config(root: &Path) -> DataConfig {
    DataConfig {
        path: root.to_path_buf(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

fn release_identity() -> PlatformReleaseIdentityV1 {
    PlatformReleaseIdentityV1 {
        schema_version: 1,
        platform_version: env!("CARGO_PKG_VERSION").to_owned(),
        git_revision: "test".to_owned(),
        rust_msrv: "1.98.0".to_owned(),
        workerd_version: "workerd test".to_owned(),
        workerd_lock_sha256: "a".repeat(64),
        runtime_assets_sha256: "b".repeat(64),
        dashboard_assets_sha256: "c".repeat(64),
        facade_capability_version: 1,
        snapshot_format_version: 1,
    }
}

fn build_request<'a>(
    snapshot_id: &'a str,
    label: &'a str,
    master_key_fingerprint: &'a str,
    object_authority: &'a str,
    r2_prefix: &'a str,
    config_policy: &'a str,
    object_prefix: &'a str,
    hardening: &'a HardeningConfig,
) -> PreparePlatformSnapshotRequest<'a> {
    PreparePlatformSnapshotRequest {
        snapshot_id,
        label,
        created_at_ms: 1_000,
        release: release_identity(),
        master_key_fingerprint,
        object_backend_kind: ObjectStorageKind::Local,
        object_authority_fingerprint: object_authority,
        r2_prefix_fingerprint: r2_prefix,
        config_policy_sha256: config_policy,
        object_prefix,
        hardening,
        sqlite_busy_timeout_ms: 5_000,
    }
}

fn write_ai_search_db(path: &Path, resource_id: ResourceId, refs: &[(&str, [u8; 32], i64)]) {
    let mut conn = Connection::open(path).unwrap();
    let latest = i32::try_from(current_version(DatabaseKind::AiSearch)).unwrap();
    migrate_to_for_test(&mut conn, DatabaseKind::AiSearch, latest);
    conn.execute(
        "INSERT INTO instance_meta(singleton, resource_id, model_contract_sha256,
           model_contract_json, public_config_json, dimensions, vector_enabled,
           keyword_enabled, active_index_generation, active_epoch, config_generation,
           created_at_ms, updated_at_ms)
         VALUES(1, ?1, ?2, X'7B7D', X'7B7D', 0, 0, 1, 1, 1, 1, 0, 0)",
        rusqlite::params![resource_id, [7_u8; 32].as_slice()],
    )
    .unwrap();
    for (idx, (key, sha, size)) in refs.iter().enumerate() {
        let item_id = format!("item-{idx}");
        conn.execute(
            "INSERT INTO items(id, source, source_provider, source_namespace, key, status,
               active_generation, desired_generation, metadata_json, created_at_ms, updated_at_ms)
             VALUES(?1, 'builtin', NULL, NULL, ?2, 'completed', 1, 1, X'7B7D', 1, 1)",
            rusqlite::params![item_id, key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO item_generations(item_id, generation, index_generation, state,
               object_key, object_sha256, object_size, content_type, created_at_ms, completed_at_ms)
             VALUES(?1, 1, 1, 'completed', ?2, ?3, ?4, 'text/plain', 1, 1)",
            rusqlite::params![item_id, key, sha.as_slice(), size],
        )
        .unwrap();
    }
    conn.close().unwrap();
}

#[test]
fn ai_search_references_sorts_dedups_and_rejects_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let id1 = ResourceId::generate();
    let id2 = ResourceId::generate();
    let p1 = temp.path().join("a1.sqlite");
    let p2 = temp.path().join("a2.sqlite");
    write_ai_search_db(&p1, id1, &[("k/b", [2_u8; 32], 10), ("k/a", [1_u8; 32], 5)]);
    write_ai_search_db(&p2, id2, &[("k/a", [1_u8; 32], 5)]);
    let entry = |id: ResourceId, key: &str, path: &Path| PreparedSnapshotFile {
        entry: SnapshotFileV1 {
            role: SnapshotFileRole::AiSearchSqlite,
            logical_id: id.to_string(),
            restore_path: format!("ai-search/x/{id}/data.sqlite"),
            object_key: key.to_owned(),
            size: 1,
            sha256: "a".repeat(64),
            mode: 0o600,
        },
        staging_path: path.to_path_buf(),
    };
    let deduped =
        ai_search_references(&[entry(id1, "o1", &p1), entry(id2, "o2", &p2)], 5_000).unwrap();
    assert_eq!(deduped.len(), 2);
    assert_eq!(deduped[0].object_key, "k/a");
    assert_eq!(deduped[1].object_key, "k/b");

    let p3 = temp.path().join("a3.sqlite");
    let id3 = ResourceId::generate();
    write_ai_search_db(&p3, id3, &[("k/a", [9_u8; 32], 5)]);
    let err =
        ai_search_references(&[entry(id1, "o1", &p1), entry(id3, "o3", &p3)], 5_000).unwrap_err();
    assert_eq!(err.code(), ErrorCode::SnapshotInvalid);
}

#[test]
fn prepare_rejects_control_label_and_scheduler_faults() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = data_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    storage
        .bind_object_authority(ObjectStorageKind::Local, &[0xdd; 32])
        .unwrap();
    let instance_id = storage.identity().instance_id;
    let scheduler_path = storage.data_dir().ensure_scheduler_db().unwrap();
    drop(crate::scheduler::SchedulerStore::open(&scheduler_path, 5_000, 1, instance_id).unwrap());
    drop(storage);

    let data_dir = DataDir::acquire_existing_offline(&config).unwrap();
    let key = crate::inspect::inspect_master_key(&config).unwrap();
    let snap = uuid::Uuid::now_v7().hyphenated().to_string();
    let auth = "d".repeat(64);
    let r2 = "e".repeat(64);
    let policy = "f".repeat(64);
    let prefix = format!("system/snapshots/v1/{instance_id}/{snap}/objects/");
    let hardening = HardeningConfig::default();

    let bad_label = build_request(
        &snap,
        "bad\nlabel",
        key.fingerprint(),
        &auth,
        &r2,
        &policy,
        &prefix,
        &hardening,
    );
    assert_eq!(
        prepare_platform_snapshot(&data_dir, &bad_label)
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );

    let tiny = HardeningConfig {
        max_snapshot_file_bytes: 1,
        ..HardeningConfig::default()
    };
    let req_tiny = build_request(
        &snap,
        "ok",
        key.fingerprint(),
        &auth,
        &r2,
        &policy,
        &prefix,
        &tiny,
    );
    assert_eq!(
        estimate_platform_snapshot_bytes(&data_dir, &req_tiny, &instance_id.to_string())
            .unwrap_err()
            .code(),
        ErrorCode::SnapshotInvalid
    );

    let req = build_request(
        &snap,
        "ok",
        key.fingerprint(),
        &auth,
        &r2,
        &policy,
        &prefix,
        &hardening,
    );
    assert_scheduler_and_control_preflight_faults(&data_dir, &req);
}

fn assert_scheduler_and_control_preflight_faults(
    data_dir: &DataDir,
    req: &PreparePlatformSnapshotRequest<'_>,
) {
    let conn = Connection::open(data_dir.control_db_path()).unwrap();
    conn.execute_batch(
        "PRAGMA ignore_check_constraints = ON;
         INSERT INTO scheduled_jobs(
           id, kind, namespace_resource_id, object_id, object_generation, row_token,
           due_at_ms, target_version_id, execution_generation, state, retry_count,
           last_error_code, created_at_ms, updated_at_ms
         ) VALUES(
           'j1', 'do_alarm', 'ns', 'bad', 1, '0123456789abcdef',
           10, 'v1', 0, 'scheduled', 0, NULL, 1, 1
         );
         PRAGMA ignore_check_constraints = OFF;",
    )
    .unwrap();
    assert_eq!(
        prepare_platform_snapshot(data_dir, req)
            .unwrap_err()
            .message(),
        "snapshot scheduler invariants failed"
    );

    conn.execute(
        "UPDATE scheduler_meta SET data_format = 'bad' WHERE singleton = 1",
        [],
    )
    .unwrap();
    conn.close().unwrap();
    assert_eq!(
        prepare_platform_snapshot(data_dir, req)
            .unwrap_err()
            .message(),
        "snapshot scheduler preflight failed"
    );

    std::fs::write(data_dir.control_db_path(), b"not-sqlite").unwrap();
    assert_eq!(
        prepare_platform_snapshot(data_dir, req)
            .unwrap_err()
            .message(),
        "snapshot control preflight failed"
    );
}

#[test]
fn catalog_and_backup_helper_errors_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = data_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let artifacts = crate::cloudflare_artifacts::CloudflareArtifactsRepository::new(storage.db());
    let ns = artifacts
        .ensure_namespace(instance_id, "apps", None, 1)
        .unwrap();
    artifacts
        .reserve_repository(
            &ns,
            crate::cloudflare_artifacts::NewArtifactRepository {
                name: "pending",
                description: "",
                default_branch: "main",
                read_only: false,
                source: None,
                initial_state: crate::cloudflare_artifacts::ArtifactRepositoryState::Creating,
                now_ms: 1,
            },
        )
        .unwrap();
    assert_eq!(
        artifact_git_sources(
            &storage.data_dir().control_db_path(),
            &storage.data_dir().artifact_git_dir(),
            5_000,
        )
        .err()
        .expect("expected snapshot invalid error")
        .code(),
        ErrorCode::SnapshotInvalid
    );
    let kv_id = ResourceId::generate();
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO resources(id, kind, name, state, driver_schema_version, created_at_ms, updated_at_ms)
                 VALUES(?1, 'kv_namespace', 'bad-kv', 'creating', 1, 1, 1)",
                [kv_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO kv_namespaces(resource_id, storage_key, schema_version, quota_bytes, created_at_ms)
                 VALUES(?1, 'v1/wrong/key/data.sqlite', 1, 268435456, 1)",
                [kv_id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        resource_sources(
            &storage.data_dir().control_db_path(),
            storage.data_dir().root(),
            5_000
        )
        .err()
        .expect("expected snapshot invalid error")
        .code(),
        ErrorCode::SnapshotInvalid
    );
    let empty_db = temp.path().join("empty.sqlite");
    Connection::open(&empty_db).unwrap().close().unwrap();
    assert_eq!(
        artifact_git_sources(&empty_db, &storage.data_dir().artifact_git_dir(), 5_000)
            .err()
            .expect("expected snapshot invalid error")
            .code(),
        ErrorCode::SnapshotInvalid
    );
    assert_eq!(
        resource_sources(&empty_db, storage.data_dir().root(), 5_000)
            .err()
            .expect("expected snapshot invalid error")
            .code(),
        ErrorCode::SnapshotInvalid
    );
}

#[test]
fn prepare_files_and_staging_helper_errors_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let bad_db = temp.path().join("bad.sqlite");
    std::fs::write(&bad_db, b"not-sqlite").unwrap();
    assert!(sqlite_backup(&bad_db, &bad_db, 5_000).is_err());
    assert!(sqlite_backup(&bad_db, &temp.path().join("fresh.sqlite"), 5_000).is_err());
    assert!(sqlite_quick_check(&bad_db, 5_000).is_err());
    let staging = temp.path().join("flat");
    std::fs::create_dir_all(staging.join("nested")).unwrap();
    assert_eq!(
        remove_flat_staging(&staging).unwrap_err().code(),
        ErrorCode::SnapshotInvalid
    );
    let hardening = HardeningConfig::default();
    let snap = uuid::Uuid::now_v7().hyphenated().to_string();
    let auth = "d".repeat(64);
    let req = build_request(
        &snap,
        "ok",
        &auth,
        &auth,
        &auth,
        &auth,
        "p/objects/",
        &hardening,
    );
    let missing = temp.path().join("missing.bin");
    let sched = prepare_files(
        &req,
        &staging,
        vec![SnapshotSource {
            role: SnapshotFileRole::SchedulerSqlite,
            logical_id: "scheduler".into(),
            restore_path: "scheduler.sqlite".into(),
            path: missing.clone(),
            sqlite: true,
        }],
    );
    assert_eq!(
        sched.unwrap_err().message(),
        "snapshot scheduler copy failed"
    );
    let local = prepare_files(
        &req,
        &staging,
        vec![SnapshotSource {
            role: SnapshotFileRole::DurableObjectFile,
            logical_id: "do".into(),
            restore_path: "do/a.bin".into(),
            path: missing,
            sqlite: false,
        }],
    );
    assert_eq!(
        local.unwrap_err().message(),
        "snapshot localDisk copy failed"
    );
}
