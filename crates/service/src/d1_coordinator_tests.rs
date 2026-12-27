use super::*;
use open_compute_core::config::DataConfig;
use open_compute_core::{BindingKind, RequestId, SystemClock};
use open_compute_storage::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1Engine, D1ExportOptions, D1Migration, D1Paths,
    D1SnapshotRepository, D1Statement, D1Value,
};
use open_compute_workers::{
    CreateResourceOutcome, CreateResourceRequest, D1ResourceDriver, ResourceController,
};
use sha2::{Digest as _, Sha256};

const QUOTA: u64 = 256 * 1024 * 1024;

#[cfg(unix)]
async fn fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Arc<PlatformStorage>,
    InstanceId,
    ResourceId,
    Arc<D1Coordinator>,
) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: root.clone(),
                master_key_file: root.join("keys/master.key"),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 1_073_741_824,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .unwrap(),
    );
    let account = storage.identity().instance_id;
    let resource = match ResourceController::new(
        storage.as_ref(),
        ResourcePins::new(),
        D1ResourceDriver::new(storage.as_ref(), QUOTA),
    )
    .create(&CreateResourceRequest {
        instance_id: account,
        kind: BindingKind::D1Database,
        name: "coordinator-db".to_owned(),
        idempotency_key: "coordinator-db".to_owned(),
        driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
        request_id: RequestId::generate(),
        now_ms: 10,
    })
    .unwrap()
    {
        CreateResourceOutcome::Applied(result) => result.resource_id,
        CreateResourceOutcome::Replay(_) => panic!("first create replayed"),
    };
    let (mock_dir, transport) =
        crate::runtime_bridge::d1_test_mock::spawn_mock_d1_admin_transport().await;
    let coordinator = Arc::new(D1Coordinator::new(
        storage.clone(),
        ResourcePins::new(),
        transport,
        D1Config::default(),
    ));
    (temp, mock_dir, storage, account, resource, coordinator)
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_queries_do_not_create_snapshots_and_time_travel_restores_sql_and_legacy_snapshots()
 {
    let (_temp, _mock, storage, account, resource, coordinator) = fixture().await;
    let history = D1SnapshotRepository::new(storage.db());
    assert_eq!(history.latest_snapshot(account, resource).unwrap(), None);

    coordinator
        .operator_query(
            account,
            resource,
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)".to_owned(),
        )
        .await
        .unwrap();
    coordinator
        .operator_query(
            account,
            resource,
            "INSERT INTO notes VALUES (1, 'v1')".to_owned(),
        )
        .await
        .unwrap();
    assert_eq!(history.latest_snapshot(account, resource).unwrap(), None);

    // First bookmark captures SQL snapshot v1.
    let bm1 = coordinator
        .time_travel_bookmark(account, resource, None)
        .await
        .unwrap();
    let bm1_again = coordinator
        .time_travel_bookmark(account, resource, None)
        .await
        .unwrap();
    assert_eq!(
        storage
            .crypto()
            .open_d1_bookmark(account, resource, &bm1)
            .unwrap(),
        1
    );
    assert_eq!(
        storage
            .crypto()
            .open_d1_bookmark(account, resource, &bm1_again)
            .unwrap(),
        1,
        "unchanged DB must reuse latest snapshot version"
    );
    assert_eq!(
        history
            .latest_snapshot(account, resource)
            .unwrap()
            .unwrap()
            .session_version,
        1
    );

    // Write v2 and capture bookmark v2.
    coordinator
        .operator_query(
            account,
            resource,
            "INSERT INTO notes VALUES (2, 'v2')".to_owned(),
        )
        .await
        .unwrap();
    let bm2 = coordinator
        .time_travel_bookmark(account, resource, None)
        .await
        .unwrap();
    assert_ne!(bm1, bm2);

    // Restore back to bm1 via WorkerdTransport /internal/admin/d1/restore.
    let restored = coordinator
        .time_travel_restore(account, resource, D1TimeTravelTarget::Bookmark(bm1))
        .await
        .unwrap();
    assert_ne!(restored.bookmark, bm2);
    assert_eq!(
        storage
            .crypto()
            .open_d1_bookmark(account, resource, &restored.previous_bookmark)
            .unwrap(),
        2
    );
    let rows = coordinator
        .cloudflare_v4_query(
            account,
            resource,
            vec![D1Statement {
                sql: "SELECT id, body FROM notes ORDER BY id".to_owned(),
                params: vec![],
            }],
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        rows[0].rows,
        vec![vec![D1Value::Integer(1), D1Value::Text("v1".to_owned())]]
    );

    // Seed a pre-existing legacy binary SQLite snapshot into d1_snapshots and restore it!
    let paths = D1Paths::open(storage.data_dir().root()).unwrap();
    let legacy_ver = history
        .latest_snapshot(account, resource)
        .unwrap()
        .unwrap()
        .session_version
        + 1;
    let staging = paths
        .snapshot_staging_path(account, resource, legacy_ver)
        .unwrap();
    let legacy_src = paths.database_path(account, resource);
    rusqlite::Connection::open(&legacy_src)
        .unwrap()
        .execute_batch(
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT); \
             INSERT INTO notes VALUES (99, 'from-legacy-binary-snapshot')",
        )
        .unwrap();
    let catalog = D1DatabaseRepository::new(storage.db())
        .get(account, resource)
        .unwrap();
    D1Engine::from_record(legacy_src, &catalog)
        .unwrap()
        .online_backup(&staging)
        .unwrap();
    paths
        .publish_snapshot(&staging, account, resource, legacy_ver)
        .unwrap();
    let key = D1Paths::snapshot_key(account, resource, legacy_ver);
    let dest = paths
        .resolve_snapshot_key(&key, account, resource, legacy_ver)
        .unwrap();
    let bytes = std::fs::read(&dest).unwrap();
    let sha: [u8; 32] = Sha256::digest(&bytes).into();
    let now_ms = open_compute_core::wall_time_ms().max(
        history
            .latest_snapshot(account, resource)
            .unwrap()
            .unwrap()
            .created_at_ms
            + 1,
    );
    history
        .record_completed_snapshot(
            account,
            resource,
            legacy_ver,
            &key,
            &sha,
            bytes.len() as u64,
            now_ms,
        )
        .unwrap();
    let legacy_bm = storage
        .crypto()
        .seal_d1_bookmark(account, resource, legacy_ver)
        .unwrap();

    coordinator
        .time_travel_restore(account, resource, D1TimeTravelTarget::Bookmark(legacy_bm))
        .await
        .unwrap();
    let restored_legacy = coordinator
        .cloudflare_v4_query(
            account,
            resource,
            vec![D1Statement {
                sql: "SELECT id, body FROM notes ORDER BY id".to_owned(),
                params: vec![],
            }],
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        restored_legacy[0].rows,
        vec![vec![
            D1Value::Integer(99),
            D1Value::Text("from-legacy-binary-snapshot".to_owned()),
        ]]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn migrations_apply_atomically_and_reject_drift() {
    let (_temp, _mock, _storage, account, resource, coordinator) = fixture().await;
    assert!(
        coordinator
            .migrations(account, resource)
            .await
            .unwrap()
            .is_empty()
    );

    let sql =
        "CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT); INSERT INTO items VALUES (1, 'ok')";
    let sha256: [u8; 32] = Sha256::digest(sql.as_bytes()).into();
    let applied = coordinator
        .apply_migrations(
            account,
            resource,
            vec![D1Migration {
                id: 1,
                name: "0001_init.sql".to_owned(),
                sha256,
                sql: sql.to_owned(),
            }],
            100,
        )
        .await
        .unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].name, "0001_init.sql");

    // Replaying identical migrations is idempotent.
    let replayed = coordinator
        .apply_migrations(
            account,
            resource,
            vec![D1Migration {
                id: 1,
                name: "0001_init.sql".to_owned(),
                sha256,
                sql: sql.to_owned(),
            }],
            200,
        )
        .await
        .unwrap();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].applied_at_ms, 100);

    // Mutated migration hash is rejected with D1MigrationDrift.
    let drift_sql = "SELECT 1";
    let err = coordinator
        .apply_migrations(
            account,
            resource,
            vec![D1Migration {
                id: 1,
                name: "0001_init.sql".to_owned(),
                sha256: Sha256::digest(drift_sql.as_bytes()).into(),
                sql: drift_sql.to_owned(),
            }],
            300,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::D1MigrationDrift);

    // Export reflects applied schema & data.
    let exported = coordinator
        .export_live_sql(account, resource, &D1ExportOptions::default())
        .await
        .unwrap();
    let text = std::str::from_utf8(&exported.sql).unwrap();
    assert!(text.contains("items"));
    assert!(text.contains("ok"));
}

#[cfg(unix)]
#[tokio::test]
async fn coordinator_rejects_creating_database_and_handles_trailing_comment_and_orphan_snapshot() {
    let (_temp, _mock, storage, account, resource, coordinator) = fixture().await;

    // 5-R20: Trailing line comment must never absorb the statement terminator.
    let comment_sql = "CREATE TABLE comment_tbl (id INTEGER PRIMARY KEY) -- trailing comment";
    let sha: [u8; 32] = Sha256::digest(comment_sql.as_bytes()).into();
    let applied = coordinator
        .apply_migrations(
            account,
            resource,
            vec![D1Migration {
                id: 1,
                name: "0001_comment.sql".to_owned(),
                sha256: sha,
                sql: comment_sql.to_owned(),
            }],
            10,
        )
        .await
        .unwrap();
    assert_eq!(applied.len(), 1);

    // 3B-R15: Creating database must be rejected by acquire_lane even when availability='healthy'.
    let creating_id = ResourceId::generate();
    open_compute_storage::resources::ResourceRepository::new(storage.db())
        .reserve_create_direct(
            account,
            BindingKind::D1Database,
            "creating-db",
            creating_id,
            D1_DATABASE_SCHEMA_VERSION,
            RequestId::generate(),
            10,
            100,
        )
        .unwrap();
    let creating_resource = open_compute_storage::resources::ResourceRepository::new(storage.db())
        .get(account, creating_id)
        .unwrap();
    D1DatabaseRepository::new(storage.db())
        .ensure_database(
            &creating_resource,
            &D1Paths::storage_key(account, creating_id),
            D1_DATABASE_SCHEMA_VERSION,
            QUOTA,
        )
        .unwrap();
    let err = coordinator
        .cloudflare_v4_query(
            account,
            creating_id,
            vec![D1Statement {
                sql: "SELECT 1".to_owned(),
                params: vec![],
            }],
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceNotReady);

    // 3B-R18: Interrupted snapshot publication leaves an unregistered orphan file at next_version;
    // the next checkpoint must overwrite it cleanly instead of failing forever.
    let bm1 = coordinator
        .time_travel_bookmark(account, resource, None)
        .await
        .unwrap();
    assert!(!bm1.is_empty());
    let paths = D1Paths::open(storage.data_dir().root()).unwrap();
    let next_ver = D1SnapshotRepository::new(storage.db())
        .latest_snapshot(account, resource)
        .unwrap()
        .unwrap()
        .session_version
        + 1;
    let orphan_staging = paths
        .snapshot_staging_path(account, resource, next_ver)
        .unwrap();
    std::fs::write(&orphan_staging, b"-- stale orphan bytes --\n").unwrap();
    paths
        .publish_snapshot(&orphan_staging, account, resource, next_ver)
        .unwrap();
    coordinator
        .cloudflare_v4_query(
            account,
            resource,
            vec![D1Statement {
                sql: "INSERT INTO comment_tbl VALUES (1)".to_owned(),
                params: vec![],
            }],
            false,
        )
        .await
        .unwrap();
    let bm2 = coordinator
        .time_travel_bookmark(account, resource, None)
        .await
        .unwrap();
    assert_ne!(bm1, bm2);
}

#[test]
fn checkpoint_sync_handles_regular_file_and_rejects_missing_or_directory() {
    let temp = tempfile::tempdir().unwrap();
    let checkpoint = temp.path().join("checkpoint.sql");
    std::fs::write(&checkpoint, b"-- checkpoint --\n").unwrap();
    transfer::sync_checkpoint_file_and_parent(&checkpoint).unwrap();

    let missing = temp.path().join("missing.sql");
    assert_eq!(
        transfer::sync_checkpoint_file_and_parent(&missing)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    assert_eq!(
        transfer::sync_checkpoint_file_and_parent(temp.path())
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
}
