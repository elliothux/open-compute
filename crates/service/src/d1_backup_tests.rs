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
        sqlite_user_version: 1,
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

#[tokio::test]
async fn logical_restore_rejects_bad_backup_and_preserves_destination() {
    use open_compute_artifacts::{ArtifactStore, ObjectBackend};
    use open_compute_core::config::DataConfig;
    use open_compute_core::{LocalObjectStorageConfig, SystemClock};
    use open_compute_workers::ResourcePins;
    use open_compute_workers::{CreateResourceRequest, D1ResourceDriver, ResourceController};
    use std::time::Duration;

    let temp = tempfile::tempdir().unwrap();
    let root = if cfg!(unix) {
        temp.path().canonicalize().unwrap().join("data")
    } else {
        temp.path().join("data")
    };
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
    let snapshot = temp.path().join("backup.sqlite");
    rusqlite::Connection::open(&source_path).unwrap().execute_batch(
        "CREATE TABLE tenant_data(value TEXT); INSERT INTO tenant_data VALUES ('kept'); PRAGMA user_version=7",
    ).unwrap();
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
    let backend = Arc::new(crate::d1_backend::D1BindingService::new(
        storage.clone(),
        pins.clone(),
        config.clone(),
    ));
    let api = D1ApiState::new(
        storage.clone(),
        artifacts.clone(),
        pins,
        backend,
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
        assert_eq!(
            catalog.get_backup(instance, &backup_id).unwrap().sha256,
            Some(digest)
        );
    }

    let (backup_id, prefix) = ready_backup("direct-backup");
    let key = artifacts
        .put_d1_backup_file(
            &format!("{prefix}/data.sqlite"),
            &snapshot,
            &hex::encode(digest),
            size,
        )
        .await
        .unwrap();
    assert_eq!(
        catalog
            .get_backup(instance, &backup_id)
            .unwrap()
            .object_key
            .as_deref(),
        Some(key.as_str())
    );
    let operation = RestoreOperation {
        instance_id: instance,

        backup_id,
        new_name: "restored".into(),
        idempotency_key: "restore-backup-test".into(),
        request_id: RequestId::generate(),
        now_ms: 3,
        quota_bytes,
        max_resources_per_instance: 32,
    };
    let invalid = temp.path().join("invalid.sqlite");
    std::fs::copy(&snapshot, &invalid).unwrap();
    rusqlite::Connection::open(&invalid)
        .unwrap()
        .execute(
            "DELETE FROM __open_compute_meta WHERE key='resource_id'",
            [],
        )
        .unwrap();
    assert_eq!(
        restore_downloaded_database(&storage, &invalid, &operation)
            .err()
            .unwrap()
            .code(),
        ErrorCode::D1IdentityMismatch,
    );
    let pending = catalog
        .list(instance)
        .unwrap()
        .into_iter()
        .find(|record| record.resource.name == operation.new_name)
        .unwrap();
    let id = pending.resource.id;
    let live = paths.database_path(instance, id);
    let assert_creating = || {
        assert_eq!(
            catalog.get(instance, id).unwrap().resource.state,
            ResourceState::Creating
        );
    };
    assert_creating();
    assert!(!live.exists());
    assert!(paths.staging_candidates(id).unwrap().is_empty());

    let stale = paths.create_database_staging(id).unwrap();
    std::fs::copy(&invalid, stale.join("data.sqlite")).unwrap();
    let other = paths.create_database_staging(id).unwrap();
    let error = restore_downloaded_database(&storage, &snapshot, &operation)
        .err()
        .unwrap();
    assert_eq!(
        error.message(),
        "D1 restore has multiple physical candidates"
    );
    assert_creating();
    assert!(!live.exists());
    assert_eq!(paths.staging_candidates(id).unwrap().len(), 2);
    paths.remove_operation_dir(&other).unwrap();

    std::fs::create_dir(live.parent().unwrap()).unwrap();
    std::fs::copy(&snapshot, &live).unwrap();
    let occupied_bytes = hash_file(&live).unwrap();
    let error = restore_downloaded_database(&storage, &snapshot, &operation)
        .err()
        .unwrap();
    assert_eq!(error.code(), ErrorCode::D1IdentityMismatch);
    assert_eq!(hash_file(&live).unwrap(), occupied_bytes);
    assert_creating();
    assert_eq!(
        hash_file(&stale.join("data.sqlite")).unwrap(),
        hash_file(&invalid).unwrap()
    );
    std::fs::remove_dir_all(live.parent().unwrap()).unwrap();

    let CreateResourceOutcome::Applied(result) =
        restore_downloaded_database(&storage, &snapshot, &operation).unwrap()
    else {
        panic!("unpublished restore replayed")
    };
    assert_eq!(result.resource_id, id);
    assert!(paths.staging_candidates(id).unwrap().is_empty());
    assert_eq!(
        catalog.get(instance, id).unwrap().resource.state,
        ResourceState::Ready
    );
    let live_before = hash_file(&live).unwrap();
    let CreateResourceOutcome::Replay(bytes) =
        restore_downloaded_database(&storage, &invalid, &operation).unwrap()
    else {
        panic!("completed restore applied again")
    };
    assert_eq!(
        serde_json::from_slice::<CreateResourceResult>(&bytes)
            .unwrap()
            .resource_id,
        id
    );
    assert_eq!(hash_file(&live).unwrap(), live_before);
    assert_eq!(hash_file(&snapshot).unwrap(), (digest, size));
    let restored =
        rusqlite::Connection::open_with_flags(&live, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let value: String = restored
        .query_row("SELECT value FROM tenant_data", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "kept");
}
