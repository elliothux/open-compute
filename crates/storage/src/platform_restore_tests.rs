use super::*;
use crate::PlatformStorage;
use crate::schema_migrations::{DatabaseKind, current_version, migrate_to_for_test};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;
use open_compute_core::{PlatformReleaseIdentityV1, SnapshotFileV1, SnapshotTotalsV1};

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

fn manifest_with_control(
    instance_id: &str,
    master_key_fingerprint: &str,
    control_path: &Path,
) -> PlatformSnapshotManifestV1 {
    let bytes = std::fs::read(control_path).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let sha256 = hex::encode(Sha256::digest(&bytes));
    PlatformSnapshotManifestV1 {
        schema_version: 1,
        snapshot_id: Uuid::now_v7().hyphenated().to_string(),
        instance_id: instance_id.to_owned(),
        label: "restore-test".to_owned(),
        created_at_ms: 1_000,
        source_release: release_identity(),
        master_key_fingerprint: master_key_fingerprint.to_owned(),
        object_backend_kind: open_compute_core::ObjectStorageKind::Local,
        object_authority_fingerprint: "d".repeat(64),
        r2_prefix_fingerprint: "e".repeat(64),
        config_policy_sha256: "f".repeat(64),
        excluded_local_state: vec![
            "ann_cache".to_owned(),
            "images_sessions".to_owned(),
            "objects".to_owned(),
            "response_cache".to_owned(),
            "runtime_cache".to_owned(),
            "vector_search_cache".to_owned(),
        ],
        immutable_references: Vec::new(),
        files: vec![SnapshotFileV1 {
            role: SnapshotFileRole::ControlSqlite,
            logical_id: "control".to_owned(),
            restore_path: "control.sqlite".to_owned(),
            object_key: "system/snapshots/v1/obj/000000.bin".to_owned(),
            size,
            sha256,
            mode: 0o600,
        }],
        totals: SnapshotTotalsV1 {
            files: 1,
            bytes: size,
        },
        manifest_mac: "0".repeat(64),
    }
}

fn empty_manifest() -> PlatformSnapshotManifestV1 {
    PlatformSnapshotManifestV1 {
        schema_version: 1,
        snapshot_id: Uuid::now_v7().hyphenated().to_string(),
        instance_id: InstanceId::generate().to_string(),
        label: "empty".to_owned(),
        created_at_ms: 1_000,
        source_release: release_identity(),
        master_key_fingerprint: "a".repeat(64),
        object_backend_kind: open_compute_core::ObjectStorageKind::Local,
        object_authority_fingerprint: "d".repeat(64),
        r2_prefix_fingerprint: "e".repeat(64),
        config_policy_sha256: "f".repeat(64),
        excluded_local_state: Vec::new(),
        immutable_references: Vec::new(),
        files: Vec::new(),
        totals: SnapshotTotalsV1 { files: 0, bytes: 0 },
        manifest_mac: "0".repeat(64),
    }
}

#[test]
fn acquire_and_empty_target_reject_invalid_paths_and_lock_dirs() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::fs::canonicalize_local(temp.path()).unwrap();
    assert_eq!(
        RestoreTarget::acquire(&parent.join("a/../b"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
    let regular_file = parent.join("file-target");
    std::fs::write(&regular_file, b"occupied").unwrap();
    assert_eq!(
        RestoreTarget::acquire(&regular_file).unwrap_err().code(),
        ErrorCode::RestoreInvalid
    );
    let lock_dir = parent.join(".blocked.restore.lock");
    std::fs::create_dir(&lock_dir).unwrap();
    assert_eq!(
        RestoreTarget::acquire(&parent.join("blocked"))
            .unwrap_err()
            .code(),
        ErrorCode::RestoreInvalid
    );
}

#[test]
fn validate_staging_rejects_bad_control_and_missing_scheduler() {
    let temp = tempfile::tempdir().unwrap();
    let stage_bad = temp.path().join("stage-bad-control");
    std::fs::create_dir(&stage_bad).unwrap();
    let bad_control = stage_bad.join("control.sqlite");
    Connection::open(&bad_control).unwrap().close().unwrap();
    crate::fs::chmod(&bad_control, 0o600).unwrap();
    let bad_manifest = manifest_with_control(
        &InstanceId::generate().to_string(),
        &"a".repeat(64),
        &bad_control,
    );
    let err = validate_staging(&stage_bad, &bad_manifest, &"a".repeat(64), 5_000).unwrap_err();
    assert_eq!(err.message(), "restore control authority is invalid");

    let root = temp.path().join("data");
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: root.clone(),
            master_key_file: root.join("keys/master.key"),
            master_key_env: None,
            sqlite_busy_timeout_ms: 5_000,
            free_space_soft_bytes: 1_073_741_824,
            free_space_hard_bytes: 268_435_456,
        },
        &SystemClock,
    )
    .unwrap();
    let instance_id = storage.identity().instance_id.to_string();
    let key_fp = storage.identity().master_key_id.clone();
    let src_control = storage.data_dir().control_db_path();
    drop(storage);

    let stage_no_sched = temp.path().join("stage-no-scheduler");
    std::fs::create_dir(&stage_no_sched).unwrap();
    let src_conn = Connection::open(&src_control).unwrap();
    src_conn
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    src_conn.close().unwrap();
    let staged_control = stage_no_sched.join("control.sqlite");
    std::fs::copy(&src_control, &staged_control).unwrap();
    let conn = Connection::open(&staged_control).unwrap();
    conn.execute_batch("DELETE FROM scheduler_meta;").unwrap();
    conn.close().unwrap();
    crate::fs::chmod(&staged_control, 0o600).unwrap();
    let manifest = manifest_with_control(&instance_id, &key_fp, &staged_control);
    let err = validate_staging(&stage_no_sched, &manifest, &key_fp, 5_000).unwrap_err();
    assert_eq!(err.message(), "restore scheduler authority is invalid");
}

#[test]
fn catalog_and_resource_db_validators_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let empty_root = temp.path().join("empty");
    std::fs::create_dir(&empty_root).unwrap();
    Connection::open(empty_root.join("control.sqlite"))
        .unwrap()
        .close()
        .unwrap();
    let manifest = empty_manifest();
    assert_eq!(
        validate_artifact_catalog(&empty_root, 5_000, &manifest)
            .unwrap_err()
            .code(),
        ErrorCode::RestoreInvalid
    );
    assert_eq!(
        validate_resource_catalog(&empty_root, 5_000, &manifest)
            .unwrap_err()
            .code(),
        ErrorCode::RestoreInvalid
    );

    let entry_for = |role: SnapshotFileRole, path: &str| SnapshotFileV1 {
        role,
        logical_id: ResourceId::generate().to_string(),
        restore_path: path.to_owned(),
        object_key: "unused".to_owned(),
        size: 0,
        sha256: "a".repeat(64),
        mode: 0o600,
    };
    let missing = entry_for(SnapshotFileRole::KvSqlite, "missing.sqlite");
    assert_eq!(
        validate_owned_resource_db(&empty_root, &missing, 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::RestoreInvalid
    );
    let do_entry = entry_for(SnapshotFileRole::DurableObjectFile, "control.sqlite");
    assert_eq!(
        validate_owned_resource_db(&empty_root, &do_entry, 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::RestoreInvalid
    );

    for (role, kind, name) in [
        (SnapshotFileRole::KvSqlite, DatabaseKind::Kv, "kv.sqlite"),
        (SnapshotFileRole::D1Sqlite, DatabaseKind::D1, "d1.sqlite"),
        (
            SnapshotFileRole::VectorizeSqlite,
            DatabaseKind::Vectorize,
            "vectorize.sqlite",
        ),
        (
            SnapshotFileRole::AiSearchSqlite,
            DatabaseKind::AiSearch,
            "ai_search.sqlite",
        ),
    ] {
        let mut conn = Connection::open(empty_root.join(name)).unwrap();
        let latest = i32::try_from(current_version(kind)).unwrap();
        migrate_to_for_test(&mut conn, kind, latest);
        conn.close().unwrap();
        let entry = entry_for(role, name);
        assert_eq!(
            validate_owned_resource_db(&empty_root, &entry, 5_000)
                .unwrap_err()
                .code(),
            ErrorCode::RestoreInvalid
        );
    }
}

#[test]
fn sqlite_normalize_and_sync_tree_error_paths() {
    let temp = tempfile::tempdir().unwrap();
    let corrupt = temp.path().join("corrupt.sqlite");
    std::fs::write(&corrupt, b"not-sqlite").unwrap();
    assert_eq!(
        sqlite_quick_check(&corrupt, 5_000).unwrap_err().code(),
        ErrorCode::RestoreInvalid
    );
    assert_eq!(
        normalize_restored_scheduler(&corrupt, 5_000, 1, InstanceId::generate())
            .unwrap_err()
            .message(),
        "restore scheduler runtime mode could not be initialized"
    );

    #[cfg(unix)]
    {
        let tree = temp.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&corrupt, tree.join("link")).unwrap();
        assert_eq!(
            sync_tree(&tree).unwrap_err().code(),
            ErrorCode::RestoreInvalid
        );
    }
}
