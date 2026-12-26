use super::*;

#[test]
fn backup_error_mapping_and_file_hashing_are_stable() {
    for code in [
        ErrorCode::ResourceNotFound,
        ErrorCode::ResourceNotReady,
        ErrorCode::ResourceInvariantViolation,
        ErrorCode::IdempotencyConflict,
        ErrorCode::ArtifactUnavailable,
        ErrorCode::ArtifactIntegrityError,
        ErrorCode::ObjectStorageUnavailable,
        ErrorCode::DiskHardLimit,
        ErrorCode::LimitInvalid,
        ErrorCode::D1DatabaseFull,
        ErrorCode::D1DatabaseCorrupt,
        ErrorCode::D1IdentityMismatch,
        ErrorCode::D1MigrationDrift,
        ErrorCode::Internal,
    ] {
        assert_eq!(d1_error_code(code.as_str()), code);
    }
    assert_eq!(d1_error_code("UNKNOWN"), ErrorCode::Internal);

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("data.sqlite");
    std::fs::write(&path, b"abc").unwrap();
    let (digest, size) = hash_file(&path).unwrap();
    assert_eq!(
        hex::encode(digest),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(size, 3);
    assert_eq!(
        hash_file(&temp.path().join("missing")).unwrap_err().code(),
        ErrorCode::Internal
    );
    assert_eq!(internal().code(), ErrorCode::Internal);
}

#[test]
fn replayed_backup_failure_maps_stored_error_code() {
    let backup = open_compute_storage::d1::D1BackupRecord {
        id: "01aaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        source_resource_id: ResourceId::generate(),
        state: D1BackupState::Failed,
        object_key: None,
        sha256: None,
        size_bytes: None,
        d1_schema_version: 1,
        sqlite_user_version: 0,
        created_at_ms: 1,
        completed_at_ms: Some(2),
        error_code: Some(ErrorCode::D1DatabaseCorrupt.as_str().to_owned()),
    };
    let err = replayed_backup_failure(&backup);
    assert_eq!(err.code(), ErrorCode::D1DatabaseCorrupt);
    let backup = open_compute_storage::d1::D1BackupRecord {
        error_code: None,
        ..backup
    };
    assert_eq!(replayed_backup_failure(&backup).code(), ErrorCode::Internal);
}

#[cfg(unix)]
#[tokio::test]
async fn logical_restore_rejects_bad_backup_and_restores_legacy_and_hybrid_backups() {
    use open_compute_artifacts::{ArtifactStore, ObjectBackend};
    use open_compute_core::config::DataConfig;
    use open_compute_core::{LocalObjectStorageConfig, SystemClock};
    use open_compute_storage::d1::{D1Statement, D1Value};
    use open_compute_workers::ResourcePins;
    use open_compute_workers::{CreateResourceRequest, D1ResourceDriver, ResourceController};
    use std::time::Duration;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("data");
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                master_key_file: root.join("keys/master.key"),
                path: root.clone(),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 2,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .unwrap(),
    );
    let instance = storage.identity().instance_id;
    let config = open_compute_core::D1Config::default();
    let quota_bytes = config.database_quota_bytes;
    let pins = ResourcePins::new();
    let CreateResourceOutcome::Applied(source) = ResourceController::new(
        &storage,
        pins.clone(),
        D1ResourceDriver::new(&storage, quota_bytes),
    )
    .create(&CreateResourceRequest {
        instance_id: instance,
        kind: BindingKind::D1Database,
        name: "source".into(),
        idempotency_key: "source".into(),
        driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
        request_id: RequestId::generate(),
        now_ms: 1,
    })
    .unwrap() else {
        panic!("source creation replayed")
    };
    let source_id = source.resource_id;
    let catalog = D1DatabaseRepository::new(storage.db());
    let paths = D1Paths::open(&root).unwrap();
    let source_path = paths.database_path(instance, source_id);
    let snapshot = temp.path().join("legacy-backup.sqlite");
    rusqlite::Connection::open(&source_path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE tenant_data(value TEXT); INSERT INTO tenant_data VALUES ('kept'); PRAGMA user_version=7",
        )
        .unwrap();
    D1Engine::from_record(source_path, &catalog.get(instance, source_id).unwrap())
        .unwrap()
        .online_backup(&snapshot)
        .unwrap();
    let (digest, size) = hash_file(&snapshot).unwrap();
    let artifacts = ArtifactStore::new(
        ObjectBackend::open_local(
            &LocalObjectStorageConfig {
                path: root.join("objects"),
                ..Default::default()
            },
            instance,
            quota_bytes,
        )
        .unwrap(),
    );
    let (_mock_dir, transport) =
        crate::runtime_bridge::d1_test_mock::spawn_mock_d1_admin_transport().await;
    let api = D1ApiState::new(
        storage.clone(),
        artifacts.clone(),
        pins,
        transport.clone(),
        config,
        32,
        Duration::from_secs(1),
    );

    let ready_backup = |label: &str| {
        let id = uuid::Uuid::now_v7().to_string();
        let prefix = format!("backups/d1/{source_id}/{id}");
        let key = artifacts
            .d1_backup_key(&format!("{prefix}/data.sqlite"))
            .unwrap();
        catalog
            .create_backup(
                source_id,
                &id,
                D1_DATABASE_SCHEMA_VERSION,
                7,
                label,
                &digest,
                1,
            )
            .unwrap();
        catalog
            .complete_backup(&id, &key, &digest, size, 2)
            .unwrap();
        (id, prefix)
    };
    for fault in ["version", "hash", "size", "identity", "missing-object"] {
        let (backup_id, prefix) = ready_backup(fault);
        let mut manifest = D1BackupManifest {
            backup_schema: D1_BACKUP_MANIFEST_SCHEMA,
            backup_id: backup_id.clone(),
            source_resource_id: source_id,
            d1_schema_version: D1_DATABASE_SCHEMA_VERSION,
            sqlite_user_version: 7,
            sha256: hex::encode(digest),
            size_bytes: size,
            created_at_ms: 1,
        };
        match fault {
            "version" => manifest.backup_schema += 1,
            "hash" => manifest.sha256 = hex::encode([0; 32]),
            "size" => manifest.size_bytes += 1,
            "identity" => manifest.source_resource_id = ResourceId::generate(),
            "missing-object" => {}
            _ => unreachable!(),
        }
        let bytes = bytes::Bytes::from(serde_json::to_vec(&manifest).unwrap());
        let key = artifacts
            .put_d1_backup_manifest(&format!("{prefix}/manifest.json"), bytes.clone())
            .await
            .unwrap();
        let error = restore_backup(
            &api,
            instance,
            backup_id.clone(),
            fault.into(),
            fault.into(),
            RequestId::generate(),
            3,
        )
        .await
        .unwrap_err();
        if fault == "missing-object" {
            assert_eq!(error.message(), "object storage object was not found");
        } else {
            assert_eq!(error.code(), ErrorCode::ArtifactIntegrityError, "{fault}");
            assert_eq!(
                error.message(),
                "D1 backup manifest failed integrity validation",
                "{fault}"
            );
        }
        assert_eq!(catalog.list(instance).unwrap().len(), 1, "{fault}");
        assert_eq!(
            std::fs::read_dir(storage.data_dir().backup_staging_dir())
                .unwrap()
                .count(),
            0
        );
        assert_eq!(artifacts.get_d1_backup_manifest(&key).await.unwrap(), bytes);
    }

    // Corrupt SQLite backup fails closed before creating any database resource.
    let (backup_id, prefix) = ready_backup("direct-backup");
    artifacts
        .put_d1_backup_file(
            &format!("{prefix}/data.sqlite"),
            &snapshot,
            &hex::encode(digest),
            size,
        )
        .await
        .unwrap();
    let operation = RestoreOperation {
        instance_id: instance,
        backup_id: backup_id.clone(),
        new_name: "restored-legacy".into(),
        idempotency_key: "restore-backup-test".into(),
        request_id: RequestId::generate(),
        now_ms: 3,
        quota_bytes,
        max_resources_per_instance: 32,
    };
    let invalid = temp.path().join("invalid.sqlite");
    std::fs::write(&invalid, b"not-a-sqlite-file").unwrap();
    assert!(
        restore_downloaded_database(&api, &invalid, &operation)
            .await
            .is_err()
    );
    assert_eq!(catalog.list(instance).unwrap().len(), 1);

    // Valid legacy SQLite backup restores cleanly into a new Hybrid D1 DO database.
    let CreateResourceOutcome::Applied(result) =
        restore_downloaded_database(&api, &snapshot, &operation)
            .await
            .unwrap()
    else {
        panic!("unpublished restore replayed")
    };
    let restored_id = result.resource_id;
    assert_eq!(
        catalog.get(instance, restored_id).unwrap().resource.state,
        ResourceState::Ready
    );
    let rows = api
        .coordinator()
        .cloudflare_v4_query(
            instance,
            restored_id,
            vec![D1Statement {
                sql: "SELECT value FROM tenant_data".to_owned(),
                params: vec![],
            }],
            true,
        )
        .await
        .unwrap();
    assert_eq!(rows[0].rows, vec![vec![D1Value::Text("kept".to_owned())]]);

    // Idempotent replay returns the same resource_id without mutating live DO data.
    let CreateResourceOutcome::Replay(bytes) =
        restore_downloaded_database(&api, &snapshot, &operation)
            .await
            .unwrap()
    else {
        panic!("completed restore applied again")
    };
    assert_eq!(
        serde_json::from_slice::<CreateResourceResult>(&bytes)
            .unwrap()
            .resource_id,
        restored_id
    );

    // Hybrid create_backup -> restore_backup round-trip through WorkerdTransport.
    api.coordinator()
        .cloudflare_v4_query(
            instance,
            restored_id,
            vec![D1Statement {
                sql: "INSERT INTO tenant_data VALUES ('hybrid-row')".to_owned(),
                params: vec![],
            }],
            false,
        )
        .await
        .unwrap();
    let hybrid_backup = create_backup(&api, instance, restored_id, "hybrid-bk".into(), 10)
        .await
        .unwrap();
    assert_eq!(hybrid_backup.state, D1BackupState::Ready);
    let cloned_id = restore_backup(
        &api,
        instance,
        hybrid_backup.id,
        "cloned-hybrid".into(),
        "hybrid-restore".into(),
        RequestId::generate(),
        11,
    )
    .await
    .unwrap();
    let cloned_rows = api
        .coordinator()
        .cloudflare_v4_query(
            instance,
            cloned_id,
            vec![D1Statement {
                sql: "SELECT value FROM tenant_data ORDER BY value".to_owned(),
                params: vec![],
            }],
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        cloned_rows[0].rows,
        vec![
            vec![D1Value::Text("hybrid-row".to_owned())],
            vec![D1Value::Text("kept".to_owned())],
        ]
    );
}
