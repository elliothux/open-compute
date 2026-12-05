use super::*;

#[test]
fn p1_schema_inspection_checks_current_kv_and_d1_files_without_mutation() {
    let (tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let scheduler_path = storage.data_dir().ensure_scheduler_db().unwrap();
    drop(
        crate::scheduler::SchedulerStore::open(
            &scheduler_path,
            5_000,
            1,
            storage.identity().instance_id,
        )
        .unwrap(),
    );
    let account = storage.identity().instance_id;

    let reserve = |kind, name: &str, key: &str, driver_schema_version: i64| {
        let fingerprint = storage.crypto().fingerprint_request(key.as_bytes());
        let reserved = ResourceRepository::new(storage.db())
            .reserve_create(
                &ReserveResourceCreate {
                    instance_id: account,
                    kind,
                    name,
                    idempotency_key: key,
                    fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                    request_fingerprint: &fingerprint,
                    resource_id: ResourceId::generate(),
                    driver_schema_version: driver_schema_version.try_into().unwrap(),
                    request_id: open_compute_core::RequestId::generate(),
                    now_ms: 1,
                    expires_at_ms: 10,
                },
                1_000_000,
            )
            .unwrap();
        let ResourceCreateReservation::Reserved(resource) = reserved else {
            panic!("resource must be newly reserved");
        };
        resource
    };

    let kv = reserve(BindingKind::KvNamespace, "schema-kv", "schema-kv", 1);
    let kv_paths = crate::kv::KvPaths::open(&root).unwrap();
    let kv_key = crate::kv::KvPaths::storage_key(account, kv.id);
    crate::kv::KvNamespaceRepository::new(storage.db())
        .ensure_namespace(
            &kv,
            &kv_key,
            crate::kv::KV_SCHEMA_VERSION,
            256 * 1024 * 1024,
        )
        .unwrap();
    let kv_staging = kv_paths.create_namespace_staging(kv.id).unwrap();
    drop(
        crate::kv::KvEngine::create(
            &kv_staging.join("data.sqlite"),
            account,
            kv.id,
            1,
            256 * 1024 * 1024,
        )
        .unwrap(),
    );
    kv_paths
        .publish_staging(&kv_staging, account, kv.id)
        .unwrap();

    let d1 = reserve(BindingKind::D1Database, "schema-d1", "schema-d1", 1);
    let d1_paths = crate::d1::D1Paths::open(&root).unwrap();
    let d1_key = crate::d1::D1Paths::storage_key(account, d1.id);
    crate::d1::D1DatabaseRepository::new(storage.db())
        .ensure_database(
            &d1,
            &d1_key,
            crate::d1::D1_DATABASE_SCHEMA_VERSION,
            64 * 1024 * 1024,
        )
        .unwrap();
    let d1_staging = d1_paths.create_database_staging(d1.id).unwrap();
    drop(
        crate::d1::D1Engine::create(
            &d1_staging.join("data.sqlite"),
            account,
            d1.id,
            1,
            64 * 1024 * 1024,
        )
        .unwrap(),
    );
    d1_paths
        .publish_staging(&d1_staging, account, d1.id)
        .unwrap();
    for resource in [kv.id, d1.id] {
        ResourceRepository::new(storage.db())
            .mark_ready(resource, 2)
            .unwrap();
    }

    // Current Vectorize and AI Search files exercise both inspection arms.
    let vectorize = reserve(
        BindingKind::VectorizeIndex,
        "schema-vectorize",
        "schema-vectorize",
        i64::from(crate::vectorize::VECTORIZE_SCHEMA_VERSION),
    );
    let vectorize_key = crate::vectorize::VectorizePaths::storage_key(account, vectorize.id);
    crate::vectorize::VectorizeIndexRepository::new(storage.db())
        .ensure_index(
            &vectorize,
            &vectorize_key,
            crate::vectorize::VECTORIZE_SCHEMA_VERSION,
            32,
            "cosine",
            100,
            16 * 1024 * 1024,
        )
        .unwrap();
    let vectorize_root = root
        .join("vectorize")
        .join(account.to_string())
        .join(vectorize.id.to_string());
    fs::create_dir_all(&vectorize_root).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(vectorize_root.join("data.sqlite"), b"").unwrap();
    fs::set_permissions(
        vectorize_root.join("data.sqlite"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut vectorize_connection = Connection::open(vectorize_root.join("data.sqlite")).unwrap();
    crate::schema_migrations::migrate_to_for_test(
        &mut vectorize_connection,
        crate::schema_migrations::DatabaseKind::Vectorize,
        1,
    );
    vectorize_connection
        .execute(
            "INSERT INTO index_meta(singleton, resource_id, dimensions, metric, quota_vectors,
               quota_bytes) VALUES(1, ?1, 32, 'cosine', 100, 16777216)",
            rusqlite::params![vectorize.id],
        )
        .unwrap();
    drop(vectorize_connection);

    let ai_namespace = reserve(
        BindingKind::AiSearchNamespace,
        "schema-ai-search-namespace",
        "schema-ai-search-namespace",
        i64::from(crate::ai_search::AI_SEARCH_NAMESPACE_SCHEMA_VERSION),
    );
    let catalog = crate::ai_search::AiSearchCatalog::new(storage.db());
    catalog.ensure_namespace(&ai_namespace).unwrap();
    ResourceRepository::new(storage.db())
        .mark_ready(ai_namespace.id, 3)
        .unwrap();
    let ai_search = reserve(
        BindingKind::AiSearchInstance,
        "schema-ai-search",
        "schema-ai-search",
        i64::from(crate::ai_search::AI_SEARCH_SCHEMA_VERSION),
    );
    let ai_search_key = crate::ai_search::AiSearchPaths::storage_key(account, ai_search.id);
    catalog
        .ensure_instance(
            &ai_search,
            ai_namespace.id,
            "primary_v1",
            &ai_search_key,
            crate::ai_search::AI_SEARCH_SCHEMA_VERSION,
            [7; 32],
        )
        .unwrap();
    let ai_search_root = root
        .join("ai-search")
        .join(account.to_string())
        .join(ai_search.id.to_string());
    fs::create_dir_all(&ai_search_root).unwrap();
    fs::write(ai_search_root.join("data.sqlite"), b"").unwrap();
    fs::set_permissions(
        ai_search_root.join("data.sqlite"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut ai_search_connection = Connection::open(ai_search_root.join("data.sqlite")).unwrap();
    crate::schema_migrations::migrate_to_for_test(
        &mut ai_search_connection,
        crate::schema_migrations::DatabaseKind::AiSearch,
        1,
    );
    ai_search_connection
        .execute(
            "INSERT INTO instance_meta(singleton, resource_id, model_contract_sha256,
               model_contract_json, public_config_json, dimensions, vector_enabled,
               keyword_enabled, active_index_generation, active_epoch, config_generation,
               created_at_ms, updated_at_ms)
             VALUES(1, ?1, ?2, X'7B7D', X'7B7D', 0, 0, 1, 1, 1, 1, 0, 0)",
            rusqlite::params![ai_search.id, [7u8; 32].as_slice()],
        )
        .unwrap();
    drop(ai_search_connection);
    for resource in [vectorize.id, ai_search.id] {
        ResourceRepository::new(storage.db())
            .mark_ready(resource, 3)
            .unwrap();
    }

    let owned =
        crate::schema_inspection::inspect_current_schema(storage.data_dir(), storage.db(), 5_000)
            .unwrap();
    assert_eq!(owned.kv_files, 1);
    assert_eq!(owned.d1_files, 1);
    assert_eq!(owned.vectorize_files, 1);
    assert_eq!(owned.ai_search_files, 1);
    let kv_file = kv_paths.database_path(account, kv.id);
    let foreign = InstanceId::generate().to_string();
    let connection = Connection::open(&kv_file).unwrap();
    connection
        .execute(
            "UPDATE kv_meta SET value=?1 WHERE key='instance_id'",
            [foreign.as_bytes()],
        )
        .unwrap();
    drop(connection);
    assert_eq!(
        crate::schema_inspection::inspect_current_schema(storage.data_dir(), storage.db(), 5_000)
            .unwrap_err()
            .code(),
        ErrorCode::SchemaUnsupported
    );
    let connection = Connection::open(&kv_file).unwrap();
    let unchanged: Vec<u8> = connection
        .query_row(
            "SELECT value FROM kv_meta WHERE key='instance_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unchanged, foreign.as_bytes());
    connection
        .execute(
            "UPDATE kv_meta SET value=?1 WHERE key='instance_id'",
            [account.to_string().as_bytes()],
        )
        .unwrap();
    drop(connection);
    storage
        .bind_object_authority(ObjectStorageKind::Local, &[0xdd; 32])
        .unwrap();
    drop(storage);

    let data_dir = DataDir::acquire_existing_offline(&config).unwrap();
    let control =
        crate::control_db::ControlDb::open_readonly_wal_aware(&data_dir.control_db_path(), 5_000)
            .unwrap();
    let offline =
        crate::schema_inspection::inspect_current_schema(&data_dir, &control, 5_000).unwrap();
    assert_eq!(offline, owned);
    let key = crate::inspect::inspect_master_key(&config).unwrap();
    let snapshot_id = uuid::Uuid::now_v7().hyphenated().to_string();
    let authority = crate::inspect::inspect_control_db(&data_dir.control_db_path(), 5_000)
        .unwrap()
        .1;
    let object_prefix = format!(
        "system/snapshots/v1/{}/{snapshot_id}/objects/",
        authority.instance_id
    );
    let hardening = HardeningConfig::default();
    let request = crate::platform_snapshot::PreparePlatformSnapshotRequest {
        snapshot_id: &snapshot_id,
        label: "resource-schema-snapshot",
        created_at_ms: 2,
        release: p1_release_identity(),
        master_key_fingerprint: key.fingerprint(),
        object_backend_kind: ObjectStorageKind::Local,
        object_authority_fingerprint: &"d".repeat(64),
        r2_prefix_fingerprint: &"e".repeat(64),
        config_policy_sha256: &"f".repeat(64),
        object_prefix: &object_prefix,
        hardening: &hardening,
        sqlite_busy_timeout_ms: 5_000,
    };
    assert!(
        crate::platform_snapshot::estimate_platform_snapshot_bytes(
            &data_dir,
            &request,
            &authority.instance_id.to_string()
        )
        .unwrap()
            > 0
    );
    let prepared =
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request).unwrap();
    assert!(
        prepared
            .manifest
            .files
            .iter()
            .any(|file| file.role == open_compute_core::SnapshotFileRole::KvSqlite)
    );
    assert!(
        prepared
            .manifest
            .files
            .iter()
            .any(|file| file.role == open_compute_core::SnapshotFileRole::D1Sqlite)
    );
    assert_eq!(
        crate::schema_inspection::inspect_current_schema(&data_dir, &control, 5_000).unwrap(),
        owned
    );
    reject_resource_restore_faults(
        &prepared,
        &fs::canonicalize(tmp.path()).unwrap(),
        key.fingerprint(),
        &root,
    );
    drop(prepared);
    let file = kv_paths.database_path(account, kv.id);
    fs::remove_file(&file).unwrap();
    let control_before = fs::read(data_dir.control_db_path()).unwrap();
    let error =
        crate::platform_snapshot::prepare_platform_snapshot(&data_dir, &request).unwrap_err();
    assert_eq!(error.message(), "snapshot resource enumeration failed");
    assert_eq!(
        fs::read(data_dir.control_db_path()).unwrap(),
        control_before
    );
    assert_eq!(
        fs::read_dir(data_dir.backup_staging_dir()).unwrap().count(),
        0
    );
    assert!(crate::schema_inspection::inspect_current_schema(&data_dir, &control, 5_000).is_err());
    assert!(
        !file.exists(),
        "inspection must not recreate missing authority"
    );
}

fn reject_resource_restore_faults(
    prepared: &crate::platform_snapshot::PreparedPlatformSnapshot,
    parent: &Path,
    key_fingerprint: &str,
    source: &Path,
) {
    use crate::platform_restore::RestoreTarget;
    use open_compute_core::SnapshotFileRole;
    use sha2::{Digest as _, Sha256};

    for (fault, role, sql, corrupt_sqlite) in [
        ("omitted-kv", SnapshotFileRole::KvSqlite, None, false),
        (
            "invalid-storage-key",
            SnapshotFileRole::ControlSqlite,
            Some("UPDATE kv_namespaces SET storage_key='v1/wrong/data.sqlite'"),
            false,
        ),
        (
            "foreign-kv",
            SnapshotFileRole::KvSqlite,
            Some("UPDATE kv_meta SET value=?1 WHERE key='resource_id'"),
            false,
        ),
        (
            "foreign-d1",
            SnapshotFileRole::D1Sqlite,
            Some("UPDATE __open_compute_meta SET value=?1 WHERE key='resource_id'"),
            false,
        ),
        (
            "foreign-vectorize",
            SnapshotFileRole::VectorizeSqlite,
            Some("UPDATE index_meta SET resource_id=CAST(?1 AS TEXT)"),
            false,
        ),
        (
            "foreign-ai-search",
            SnapshotFileRole::AiSearchSqlite,
            Some("UPDATE instance_meta SET resource_id=CAST(?1 AS TEXT)"),
            false,
        ),
        ("corrupt-sqlite", SnapshotFileRole::D1Sqlite, None, true),
    ] {
        let target = parent.join(fault);
        let restore = RestoreTarget::acquire(&target).unwrap();
        let staging = restore.staging_root().to_path_buf();
        let mut manifest = prepared.manifest.clone();
        let changed_path = manifest
            .files
            .iter()
            .find(|entry| entry.role == role)
            .unwrap()
            .restore_path
            .clone();
        let source_before = fs::read(source.join(&changed_path)).unwrap();
        if fault == "omitted-kv" {
            manifest.files.retain(|entry| entry.role != role);
        }
        for entry in &mut manifest.files {
            let original = prepared
                .files
                .iter()
                .find(|f| f.entry.restore_path == entry.restore_path)
                .unwrap();
            let destination = restore.destination_for(&entry.restore_path).unwrap();
            fs::copy(&original.staging_path, &destination).unwrap();
            if entry.role != role {
                continue;
            }
            if let Some(sql) = sql {
                let db = Connection::open(&destination).unwrap();
                let updated = if role == SnapshotFileRole::ControlSqlite {
                    // Model corrupt catalog data while keeping the schema intact.
                    db.set_db_config(
                        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
                        false,
                    )
                    .unwrap();
                    db.execute(sql, []).unwrap()
                } else {
                    let foreign = ResourceId::generate().to_string();
                    db.execute(sql, [foreign.as_bytes()]).unwrap()
                };
                assert_eq!(updated, 1, "{fault}");
                db.close().unwrap();
            }
            if corrupt_sqlite {
                fs::write(&destination, b"not a SQLite database").unwrap();
            }
            let bytes = fs::read(&destination).unwrap();
            entry.size = bytes.len() as u64;
            entry.sha256 = hex::encode(Sha256::digest(bytes));
        }
        let staged_before = fs::read(staging.join(&changed_path)).ok();
        let error = restore
            .validate_and_publish(&manifest, key_fingerprint, 5_000, b"{}")
            .expect_err(fault);
        assert_eq!(
            error.code(),
            ErrorCode::RestoreInvalid,
            "{fault}: {error:?}"
        );
        let expected = if corrupt_sqlite {
            "restore staged SQLite file is invalid"
        } else {
            "restore resource catalog is invalid"
        };
        assert_eq!(error.message(), expected, "{fault}");
        assert!(!target.exists(), "{fault}");
        assert!(!staging.join("operations").exists(), "{fault}");
        assert_eq!(
            fs::read(staging.join(&changed_path)).ok(),
            staged_before,
            "{fault}"
        );
        assert_eq!(
            fs::read(source.join(&changed_path)).unwrap(),
            source_before,
            "{fault}"
        );
    }
}
