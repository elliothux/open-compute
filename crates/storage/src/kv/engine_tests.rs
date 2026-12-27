use super::*;
use open_compute_core::{ErrorCode, InstanceId, ResourceId};
use serde_json::json;

fn fixture() -> (tempfile::TempDir, KvEngine, InstanceId, ResourceId) {
    let dir = tempfile::tempdir().unwrap();
    fs::chmod(dir.path(), 0o700).unwrap();
    let account = InstanceId::generate();
    let resource = ResourceId::generate();
    let engine = KvEngine::create(
        &dir.path().join("data.sqlite"),
        account,
        resource,
        1_000,
        256 * 1024 * 1024,
    )
    .unwrap();
    (dir, engine, account, resource)
}

#[test]
fn namespace_identity_uses_instance_id_and_rejects_old_metadata() {
    let (dir, engine, instance_id, _) = fixture();
    let path = dir.path().join("data.sqlite");
    let connection = Connection::open(&path).unwrap();
    let stored: Vec<u8> = connection
        .query_row(
            "SELECT value FROM kv_meta WHERE key='instance_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, instance_id.to_string().as_bytes());
    connection
        .execute(
            "UPDATE kv_meta SET key='account_id' WHERE key='instance_id'",
            [],
        )
        .unwrap();
    drop(connection);
    assert_eq!(engine.verify().unwrap_err().code(), ErrorCode::KvCorrupt);
    let connection = Connection::open(&path).unwrap();
    let unchanged: Vec<u8> = connection
        .query_row(
            "SELECT value FROM kv_meta WHERE key='account_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unchanged, stored);
}

#[test]
fn key_metadata_and_option_boundaries_are_authoritative() {
    assert_eq!(
        validate_key("").unwrap_err().code(),
        ErrorCode::KvKeyInvalid
    );
    assert_eq!(
        validate_key(".").unwrap_err().code(),
        ErrorCode::KvKeyInvalid
    );
    assert_eq!(
        validate_key("..").unwrap_err().code(),
        ErrorCode::KvKeyInvalid
    );
    assert_eq!(validate_key(&"x".repeat(512)).unwrap().len(), 512);
    assert_eq!(
        validate_key(&"x".repeat(513)).unwrap_err().code(),
        ErrorCode::KvKeyTooLarge
    );
    assert_eq!(
        canonical_metadata(&json!({"b": 1, "a": [true, null]})).unwrap(),
        br#"{"a":[true,null],"b":1}"#
    );
    let too_large = json!("x".repeat(1024));
    assert_eq!(
        canonical_metadata(&too_large).unwrap_err().code(),
        ErrorCode::KvMetadataTooLarge
    );

    let (_dir, engine, _, _) = fixture();
    assert!(engine.list(&"x".repeat(512), None, 1, 0).is_ok());
    assert_eq!(
        engine
            .list(&"x".repeat(513), None, 1, 0)
            .unwrap_err()
            .code(),
        ErrorCode::KvKeyTooLarge
    );
}

#[test]
fn crud_ttl_and_list_are_snapshot_consistent() {
    let (_dir, engine, _, _) = fixture();
    let metadata = canonical_metadata(&json!({"kind": "fixture"})).unwrap();
    let options = KvPutOptions {
        expires_at_ms: Some(70_000),
        metadata_json: Some(metadata.clone()),
    };
    engine.put("a", b"one", &options, 1_000).unwrap();
    engine
        .put("a/\0", b"two", &KvPutOptions::default(), 1_000)
        .unwrap();
    engine
        .put("é", b"three", &KvPutOptions::default(), 1_000)
        .unwrap();
    engine
        .put("e\u{301}", b"four", &KvPutOptions::default(), 1_000)
        .unwrap();

    let entry = engine.get("a", 1_000).unwrap().unwrap();
    assert_eq!(entry.value, b"one");
    assert_eq!(entry.metadata_json, Some(metadata));
    assert!(engine.get("a", 70_000).unwrap().is_none());

    let first = engine.list("", None, 2, 1_000).unwrap();
    assert!(!first.complete);
    assert_eq!(first.rows.len(), 2);
    assert!(first.rows[0].key < first.rows[1].key);
    let second = engine
        .list("", Some(&first.rows[1].key), 1000, 1_000)
        .unwrap();
    assert!(second.complete);
    assert!(second.rows.iter().all(|row| row.key > first.rows[1].key));
    let prefixed = engine.list("a", None, 1000, 1_000).unwrap();
    assert_eq!(prefixed.rows.len(), 2);
}

#[test]
fn backup_restores_as_new_identity() {
    let (dir, engine, account, resource) = fixture();
    let old = vec![7_u8; 128 * 1024];
    engine
        .put("blob", &old, &KvPutOptions::default(), 2_000)
        .unwrap();

    let backup = dir.path().join("backup.sqlite");
    engine.online_backup(&backup).unwrap();
    let restored_dir = dir.path().join("restored");
    std::fs::create_dir(&restored_dir).unwrap();
    fs::chmod(&restored_dir, 0o700).unwrap();
    let new_account = InstanceId::generate();
    let new_resource = ResourceId::generate();
    let restored = KvEngine::restore(
        &backup,
        &restored_dir.join("data.sqlite"),
        account,
        resource,
        new_account,
        new_resource,
        "550e8400-e29b-41d4-a716-446655440000",
        3_000,
        256 * 1024 * 1024,
    )
    .unwrap();
    restored.quick_check().unwrap();
    assert_eq!(
        restored.restore_backup_id().unwrap().as_deref(),
        Some("550e8400-e29b-41d4-a716-446655440000")
    );
    assert_eq!(restored.get("blob", 3_000).unwrap().unwrap().value, old);
    assert_eq!(
        KvEngine::restore(
            &backup,
            &restored_dir.join("data.sqlite"),
            account,
            resource,
            InstanceId::generate(),
            ResourceId::generate(),
            "550e8400-e29b-41d4-a716-446655440001",
            3_001,
            256 * 1024 * 1024,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceInvariantViolation
    );
}

#[test]
fn value_and_list_limits_fail_without_mutating_old_value() {
    let (_dir, engine, _, _) = fixture();
    engine
        .put("key", b"old", &KvPutOptions::default(), 1_000)
        .unwrap();
    let boundary = vec![3_u8; KV_MAX_VALUE_BYTES];
    engine
        .put("boundary", &boundary, &KvPutOptions::default(), 1_000)
        .unwrap();
    let read = engine.get("boundary", 1_001).unwrap().unwrap().value;
    assert_eq!(read.len(), KV_MAX_VALUE_BYTES);
    assert_eq!((read[0], read[KV_MAX_VALUE_BYTES - 1]), (3, 3));
    let oversized = vec![0_u8; KV_MAX_VALUE_BYTES + 1];
    assert_eq!(
        engine
            .put("key", &oversized, &KvPutOptions::default(), 1_001)
            .unwrap_err()
            .code(),
        ErrorCode::KvValueTooLarge
    );
    assert_eq!(engine.get("key", 1_002).unwrap().unwrap().value, b"old");
    assert_eq!(
        engine.list("", None, 0, 1_000).unwrap_err().code(),
        ErrorCode::KvInvalidOptions
    );
    engine.checkpoint(false).unwrap();
    engine.checkpoint(true).unwrap();
}

#[test]
fn private_validation_and_sqlite_error_classification_matrix_is_stable() {
    let dir = tempfile::tempdir().unwrap();
    fs::chmod(dir.path(), 0o700).unwrap();
    assert_eq!(
        KvEngine::create(
            &dir.path().join("invalid.sqlite"),
            InstanceId::generate(),
            ResourceId::generate(),
            -1,
            1,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let (_owned, engine, _, _) = fixture();
    assert_eq!(
        engine
            .put("x", b"x", &KvPutOptions::default(), -1)
            .unwrap_err()
            .code(),
        ErrorCode::KvInvalidOptions
    );
    assert_eq!(
        engine.list("", Some(&[0xff]), 1, 0).unwrap_err().code(),
        ErrorCode::KvCursorInvalid
    );
    assert_eq!(
        validate_stored_metadata(Some(&vec![b'x'; KV_MAX_METADATA_BYTES + 1]))
            .unwrap_err()
            .code(),
        ErrorCode::KvCorrupt
    );
    assert_eq!(
        validate_stored_metadata(Some(b"not-json"))
            .unwrap_err()
            .code(),
        ErrorCode::KvCorrupt
    );
    assert_eq!(
        validate_stored_metadata(Some(br#"{ "a": 1 }"#))
            .unwrap_err()
            .code(),
        ErrorCode::KvCorrupt
    );
    assert_eq!(prefix_successor(b"a\xff"), Some(b"b".to_vec()));
    assert_eq!(prefix_successor(&[0xff]), None);

    for (sqlite_code, expected) in [
        (rusqlite::ffi::SQLITE_CORRUPT, ErrorCode::KvCorrupt),
        (rusqlite::ffi::SQLITE_NOTADB, ErrorCode::KvCorrupt),
        (rusqlite::ffi::SQLITE_BUSY, ErrorCode::KvBusy),
        (rusqlite::ffi::SQLITE_LOCKED, ErrorCode::KvBusy),
        (rusqlite::ffi::SQLITE_FULL, ErrorCode::KvStorageFull),
        (rusqlite::ffi::SQLITE_IOERR, ErrorCode::KvUnavailable),
    ] {
        assert_eq!(
            map_sql(SqlError::SqliteFailure(
                rusqlite::ffi::Error::new(sqlite_code),
                None,
            ))
            .code(),
            expected
        );
    }
    assert_eq!(
        map_sql(SqlError::InvalidQuery).code(),
        ErrorCode::KvUnavailable
    );
    assert_eq!(metadata_invalid().code(), ErrorCode::KvMetadataInvalid);
    assert_eq!(value_too_large().code(), ErrorCode::KvValueTooLarge);
    assert_eq!(cursor_invalid().code(), ErrorCode::KvCursorInvalid);
    assert_eq!(corrupt().code(), ErrorCode::KvCorrupt);
    assert_eq!(storage_unavailable().code(), ErrorCode::KvUnavailable);
    assert_eq!(invariant().code(), ErrorCode::ResourceInvariantViolation);
}

#[test]
fn committed_kv_wal_survives_operation_close_and_backup_remains_standalone() {
    let (dir, engine, _, _) = fixture();
    engine
        .put("key", b"committed", &KvPutOptions::default(), 1_000)
        .unwrap();
    let reopened = engine.clone();
    drop(engine);
    assert_eq!(
        reopened.get("key", 1_001).unwrap().unwrap().value,
        b"committed"
    );
    let backup = dir.path().join("backup.sqlite");
    reopened.online_backup(&backup).unwrap();
    let conn = Connection::open(&backup).unwrap();
    let value: Vec<u8> = conn
        .query_row(
            "SELECT value FROM kv_entries WHERE key=?1",
            [b"key".as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, b"committed");
    drop(conn);
    assert!(!dir.path().join("backup.sqlite-wal").exists());
    reopened.checkpoint(true).unwrap();
    reopened.quick_check().unwrap();
}

#[test]
fn put_backup_entry_accepts_sub_60s_ttl_and_canonicalizes_metadata() {
    let (_dir, engine, _, _) = fixture();
    let options = KvPutOptions {
        expires_at_ms: Some(31_000),
        metadata_json: Some(br#"{"z":1,"a":2}"#.to_vec()),
    };
    engine
        .put_backup_entry("backup-key", b"payload", &options, 1_000)
        .unwrap();
    let entry = engine.get("backup-key", 1_000).unwrap().unwrap();
    assert_eq!(entry.value, b"payload");
    assert_eq!(entry.expires_at_ms, Some(31_000));
    assert_eq!(entry.metadata_json, Some(br#"{"a":2,"z":1}"#.to_vec()));
    assert!(engine.get("backup-key", 31_000).unwrap().is_none());

    // Already-expired entry and invalid JSON metadata are still rejected.
    assert_eq!(
        engine
            .put_backup_entry(
                "expired",
                b"x",
                &KvPutOptions {
                    expires_at_ms: Some(1_000),
                    metadata_json: None,
                },
                1_000,
            )
            .unwrap_err()
            .code(),
        ErrorCode::KvInvalidOptions
    );
    assert_eq!(
        engine
            .put_backup_entry(
                "bad-meta",
                b"x",
                &KvPutOptions {
                    expires_at_ms: None,
                    metadata_json: Some(b"{not-json".to_vec()),
                },
                1_000,
            )
            .unwrap_err()
            .code(),
        ErrorCode::KvMetadataInvalid
    );
    assert_eq!(
        engine
            .put_backup_entry(
                "big-meta",
                b"x",
                &KvPutOptions {
                    expires_at_ms: None,
                    metadata_json: Some(format!(r#"{{"k":"{}"}}"#, "x".repeat(1024)).into_bytes()),
                },
                1_000,
            )
            .unwrap_err()
            .code(),
        ErrorCode::KvMetadataTooLarge
    );
}

#[test]
fn shared_connection_limit_evicts_idle_namespaces_and_rejects_replaced_files() {
    let (_dir, mut first, _, _) = fixture();
    let (_other_dir, mut other, _, _) = fixture();
    let pool = Arc::new(KvConnectionPool::new(1));
    first.owner = Arc::new(connections::ConnectionOwner {
        path: first.path.clone(),
        pool: pool.clone(),
    });
    other.owner = Arc::new(connections::ConnectionOwner {
        path: other.path.clone(),
        pool: pool.clone(),
    });
    first
        .put("key", b"first", &KvPutOptions::default(), 1_000)
        .unwrap();
    // An occupied connection cannot be replaced or bypass the physical ceiling.
    first
        .with_connection(false, |_| {
            assert_eq!(
                other.get("key", 1_001).unwrap_err().code(),
                ErrorCode::KvBusy
            );
            Ok(())
        })
        .unwrap();
    other
        .put("key", b"other", &KvPutOptions::default(), 1_002)
        .unwrap();
    assert_eq!(first.get("key", 1_003).unwrap().unwrap().value, b"first");
    assert_eq!(other.get("key", 1_003).unwrap().unwrap().value, b"other");
    let last_wal = other.path.with_file_name("data.sqlite-wal");
    drop(other);
    assert!(!last_wal.exists());
    first
        .put("fresh", b"value", &KvPutOptions::default(), 1_004)
        .unwrap();
    // NTFS rejects renaming a file while SQLite holds it open without `FILE_SHARE_DELETE`.
    #[cfg(unix)]
    {
        let moved = first.path.with_extension("moved");
        std::fs::rename(&first.path, &moved).unwrap();
        let replacement = Connection::open(&first.path).unwrap();
        fs::chmod(&first.path, DATABASE_FILE_MODE).unwrap();
        assert_eq!(
            first.get("key", 1_005).unwrap_err().code(),
            ErrorCode::KvCorrupt
        );
        drop(replacement);
    }
    drop(first);
}
