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

#[test]
fn strip_backup_sql_wrappers_preserves_user_literals_migrations_and_triggers() {
    let raw = "\
BEGIN TRANSACTION;
PRAGMA defer_foreign_keys = TRUE;
CREATE TABLE \"__open_compute_meta\" (key TEXT PRIMARY KEY, value BLOB);
INSERT INTO \"__open_compute_meta\" VALUES('resource_id', X'01');
CREATE TABLE refinery_schema_history (version INTEGER PRIMARY KEY);
INSERT INTO \"main\".\"refinery_schema_history\" VALUES(1);
CREATE TABLE \"__open_compute_migrations\" (id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO \"__open_compute_migrations\" VALUES(1, '0001_init.sql');
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
INSERT INTO notes (id, body) VALUES (1, 'mentions refinery_schema_history and __open_compute_meta; keep me');
INSERT INTO notes (id, body) VALUES (2, '__OPEN_COMPUTE_USER_TEXT');
CREATE TRIGGER notes_ai AFTER INSERT ON notes BEGIN INSERT INTO notes (id, body) VALUES (NEW.id + 100, CASE WHEN NEW.id = 1 THEN 'one' ELSE 'other' END); END;
COMMIT;
";
    let filtered = strip_backup_sql_wrappers(raw);
    assert!(!filtered.contains("BEGIN TRANSACTION"));
    assert!(!filtered.contains("defer_foreign_keys"));
    assert!(!filtered.contains("COMMIT"));
    assert!(!filtered.contains("CREATE TABLE \"__open_compute_meta\""));
    assert!(!filtered.contains("INSERT INTO \"__open_compute_meta\""));
    assert!(!filtered.contains("CREATE TABLE refinery_schema_history"));
    assert!(!filtered.contains("INSERT INTO \"main\".\"refinery_schema_history\""));
    assert!(!filtered.contains("CREATE TABLE \"__open_compute_migrations\""));
    assert!(
        filtered.contains("INSERT INTO \"__open_compute_migrations\" VALUES(1, '0001_init.sql')")
    );
    assert!(filtered.contains("mentions refinery_schema_history and __open_compute_meta; keep me"));
    assert!(filtered.contains("__OPEN_COMPUTE_USER_TEXT"));
    assert!(filtered.contains("CREATE TRIGGER notes_ai AFTER INSERT ON notes BEGIN"));
    assert!(filtered.contains("CASE WHEN NEW.id = 1 THEN 'one' ELSE 'other' END"));

    // Verify filtered SQL actually replays cleanly onto a DB that already has `__open_compute_migrations`
    // (matching `D1Engine::create`) and preserves both rows + trigger + migration ledger row.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE \"__open_compute_migrations\" (id INTEGER PRIMARY KEY, name TEXT);",
    )
    .unwrap();
    conn.execute_batch(&filtered).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM notes WHERE id IN (1, 2)", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 2);
    let mig_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM __open_compute_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(mig_count, 1);
}

#[test]
fn strip_backup_sql_wrappers_preserves_dotted_user_table_and_coerces_legacy_migration_hex() {
    let hex_digest = "ab".repeat(32);
    let wrapped_hex = hex::encode(hex_digest.as_bytes());
    let raw = format!(
        "\
CREATE TABLE \"user.refinery_schema_history\" (id INTEGER PRIMARY KEY, val TEXT);
INSERT INTO \"user.refinery_schema_history\" VALUES(1, 'keep-dotted');
CREATE TABLE main.\"refinery_schema_history\" (version INTEGER PRIMARY KEY);
INSERT INTO main.\"refinery_schema_history\" VALUES(1);
INSERT INTO \"__open_compute_migrations\" (id, name, sha256, applied_at_ms) VALUES (1, '001.sql', '{hex_digest}', 10);
INSERT INTO __open_compute_migrations VALUES (2, '002.sql', CAST(X'{wrapped_hex}' AS TEXT), 20);
"
    );
    let filtered = strip_backup_sql_wrappers(&raw);
    assert!(
        filtered.contains("CREATE TABLE \"user.refinery_schema_history\""),
        "3B-R12: dotted quoted user table CREATE must survive: {filtered}"
    );
    assert!(
        filtered.contains("INSERT INTO \"user.refinery_schema_history\""),
        "3B-R12: dotted quoted user table INSERT must survive: {filtered}"
    );
    assert!(!filtered.contains("main.\"refinery_schema_history\""));
    let expected_blob = format!("X'{hex_digest}'");
    assert_eq!(
        filtered.matches(&expected_blob).count(),
        2,
        "3B-R13: both legacy TEXT hex encodings must coerce to X'...' BLOB: {filtered}"
    );

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE __open_compute_migrations (
             id INTEGER PRIMARY KEY,
             name TEXT NOT NULL UNIQUE,
             sha256 BLOB NOT NULL CHECK(length(sha256) = 32),
             applied_at_ms INTEGER NOT NULL
         ) STRICT;",
    )
    .unwrap();
    conn.execute_batch(&filtered).unwrap();
    let dotted_val: String = conn
        .query_row(
            "SELECT val FROM \"user.refinery_schema_history\" WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dotted_val, "keep-dotted");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM __open_compute_migrations WHERE typeof(sha256) = 'blob'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn strip_backup_sql_wrappers_rewrites_all_tuples_in_multirow_migration_insert() {
    let hex_a = "11".repeat(32);
    let hex_b = "22".repeat(32);
    let hex_c = "33".repeat(32);
    let raw = format!(
        "INSERT INTO __open_compute_migrations (id, name, sha256, applied_at_ms) VALUES \
         (1, '001.sql', '{hex_a}', 10), \
         (2, '002, (quoted)', X'{hex_b}', 20), \
         (3, '003.sql', '{hex_c}', 30);"
    );
    let filtered = strip_backup_sql_wrappers(&raw);
    assert!(
        filtered.contains(&format!("X'{hex_a}'")),
        "first tuple hex TEXT must rewrite to BLOB: {filtered}"
    );
    assert!(
        filtered.contains(&format!("X'{hex_b}'")),
        "existing BLOB tuple must survive: {filtered}"
    );
    assert!(
        filtered.contains(&format!("X'{hex_c}'")),
        "third tuple hex TEXT must rewrite to BLOB: {filtered}"
    );
    assert!(filtered.contains("'002, (quoted)'"));

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE __open_compute_migrations (
             id INTEGER PRIMARY KEY,
             name TEXT NOT NULL UNIQUE,
             sha256 BLOB NOT NULL CHECK(length(sha256) = 32),
             applied_at_ms INTEGER NOT NULL
         ) STRICT;",
    )
    .unwrap();
    conn.execute_batch(&filtered).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM __open_compute_migrations WHERE typeof(sha256) = 'blob'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 3);
}

#[test]
fn materialize_backup_replays_100_column_implicit_rowid_single_row_inserts() {
    let temp = tempfile::tempdir().unwrap();
    let stage = temp.path().join("wide-implicit.sqlite");
    let instance_id = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let config = open_compute_core::D1Config::default();

    let col_names: Vec<String> = (0..100).map(|i| format!("c{i}")).collect();
    let ddl_cols = col_names
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(",");
    let insert_cols = std::iter::once("\"_rowid_\"".to_owned())
        .chain(col_names.iter().map(|c| format!("\"{c}\"")))
        .collect::<Vec<_>>()
        .join(",");

    let text_with_ctrl = "first:part\nsecond\r\t\x00end";
    let text_ctrl_hex = hex::encode(text_with_ctrl.as_bytes());
    let text_ctrl_literal = format!("CAST(X'{text_ctrl_hex}' AS TEXT)");
    let blob_bytes: Vec<u8> = vec![0x00, 0x01, 0x3a, 0x7f, 0xff];
    let blob_literal = format!("X'{}'", hex::encode_upper(&blob_bytes));

    let make_row = |rowid: i64, c0: &str, c1: &str, c2: &str, c3: &str, c99: &str| -> String {
        let mut literals = vec![
            rowid.to_string(),
            c0.to_owned(),
            c1.to_owned(),
            c2.to_owned(),
            c3.to_owned(),
        ];
        for i in 4..99 {
            literals.push(i.to_string());
        }
        literals.push(c99.to_owned());
        format!(
            "INSERT INTO \"wide_implicit\" ({insert_cols}) VALUES({});",
            literals.join(",")
        )
    };

    let row1 = make_row(
        -5,
        "NULL",
        &text_ctrl_literal,
        &blob_literal,
        "1.0",
        "'r1:end'",
    );
    let row2 = make_row(
        77,
        &text_ctrl_literal,
        &blob_literal,
        "1.0",
        "NULL",
        "'r2:end'",
    );
    let row3 = make_row(
        9_007_199_254_740_993,
        "'a:b:c'",
        "NULL",
        &blob_literal,
        "1.0",
        &text_ctrl_literal,
    );

    let sql = format!(
        "PRAGMA defer_foreign_keys=TRUE;\n\
         CREATE TABLE \"wide_implicit\" ({ddl_cols});\n\
         {row1}\n\
         {row2}\n\
         {row3}\n"
    );

    let (_digest, size) = materialize_backup_sqlite(
        &stage,
        instance_id,
        resource_id,
        1_700_000_000_000,
        config.database_quota_bytes,
        &config,
        sql.as_bytes(),
    )
    .unwrap();
    assert!(size > 0);

    let conn = rusqlite::Connection::open(&stage).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT \"_rowid_\", c0, c1, c2, c3, c4, c98, c99, typeof(c3) \
             FROM \"wide_implicit\" ORDER BY \"_rowid_\"",
        )
        .unwrap();
    let rows: Vec<(
        i64,
        rusqlite::types::Value,
        rusqlite::types::Value,
        rusqlite::types::Value,
        rusqlite::types::Value,
        i64,
        i64,
        rusqlite::types::Value,
        String,
    )> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();

    use rusqlite::types::Value as SqlVal;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        (
            -5,
            SqlVal::Null,
            SqlVal::Text(text_with_ctrl.to_owned()),
            SqlVal::Blob(blob_bytes.clone()),
            SqlVal::Real(1.0),
            4,
            98,
            SqlVal::Text("r1:end".to_owned()),
            "real".to_owned(),
        )
    );
    assert_eq!(
        rows[1],
        (
            77,
            SqlVal::Text(text_with_ctrl.to_owned()),
            SqlVal::Blob(blob_bytes.clone()),
            SqlVal::Real(1.0),
            SqlVal::Null,
            4,
            98,
            SqlVal::Text("r2:end".to_owned()),
            "null".to_owned(),
        )
    );
    assert_eq!(
        rows[2],
        (
            9_007_199_254_740_993,
            SqlVal::Text("a:b:c".to_owned()),
            SqlVal::Null,
            SqlVal::Blob(blob_bytes),
            SqlVal::Real(1.0),
            4,
            98,
            SqlVal::Text(text_with_ctrl.to_owned()),
            "real".to_owned(),
        )
    );
}
