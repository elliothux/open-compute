//! R8.3 Batch 6C tests for workerd D1 DO actor ID derivation, offline D1-to-DO migration,
//! compound SELECT <= 5 rejection, Time Travel snapshot preservation, and R5 preflight/copy wiring.

use super::{storage_config, unique_root};
use crate::PlatformStorage;
use crate::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1_DO_STORAGE_SUBDIR, D1_DO_UNIQUE_KEY, D1_MAX_TRANSFER_SQL_BYTES,
    D1DatabaseRepository, D1DoDatabaseMigrationRequest, D1Engine, D1ExportOptions, D1Paths,
    D1QueryLimits, D1SnapshotRepository, migrate_legacy_d1_database_to_workerd_do,
    migrate_storage_legacy_d1_to_workerd_do, workerd_actor_id_hex, workerd_d1_actor_sqlite_path,
    workerd_d1_database_name, workerd_d1_do_storage_root,
};
use crate::kv::KV_DO_UNIQUE_KEY;
use crate::resources::{ReserveResourceCreate, ResourceCreateReservation, ResourceRepository};
use crate::upgrade_migrate::{CopyMigrationRequest, migrate_data_root_to_staging};
use crate::upgrade_preflight::{
    PreflightDatabaseKind, PreflightFindingCategory, PreflightLimits, PreflightStatus,
};
use open_compute_core::clock::SystemClock;
use open_compute_core::{
    BindingKind, D1Config, ErrorCode, InstanceId, RequestId, ResourceAvailability, ResourceId,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

fn assert_no_wal_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        assert!(
            fs::symlink_metadata(Path::new(&os)).is_err(),
            "unexpected SQLite sidecar remained: {}",
            Path::new(&os).display()
        );
    }
}

fn limits() -> D1QueryLimits {
    D1QueryLimits::query(&D1Config::default()).unwrap()
}

fn create_ready_d1_resource(
    storage: &PlatformStorage,
    name: &str,
    with_legacy_db: bool,
) -> (ResourceId, Option<D1Engine>) {
    let instance_id = storage.identity().instance_id;
    let resource_id = ResourceId::generate();
    let fingerprint = storage.crypto().fingerprint_request(name.as_bytes());
    let resources = ResourceRepository::new(storage.db());
    let created = match resources
        .reserve_create(
            &ReserveResourceCreate {
                instance_id,
                resource_id,
                kind: BindingKind::D1Database,
                name,
                idempotency_key: name,
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &fingerprint,
                driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 1_000,
                expires_at_ms: 10_000,
            },
            100,
        )
        .unwrap()
    {
        ResourceCreateReservation::Reserved(record) => record,
        other => panic!("unexpected reservation outcome: {other:?}"),
    };
    let d1_repo = D1DatabaseRepository::new(storage.db());
    let storage_key = D1Paths::storage_key(instance_id, resource_id);
    let quota_bytes = 64 * 1024 * 1024;
    let record = d1_repo
        .ensure_database(
            &created,
            &storage_key,
            D1_DATABASE_SCHEMA_VERSION,
            quota_bytes,
        )
        .unwrap();
    let engine = if with_legacy_db {
        let paths = D1Paths::open(storage.data_dir().root()).unwrap();
        let staging = paths.create_database_staging(resource_id).unwrap();
        let staged_db = staging.join("data.sqlite");
        let _ = D1Engine::create(&staged_db, instance_id, resource_id, 1_000, quota_bytes).unwrap();
        paths
            .publish_staging(&staging, instance_id, resource_id)
            .unwrap();
        let live_db = paths.database_path(instance_id, resource_id);
        Some(D1Engine::from_record(live_db, &record).unwrap())
    } else {
        None
    };
    resources.mark_ready(resource_id, 1_001).unwrap();
    (resource_id, engine)
}

#[test]
fn workerd_d1_actor_id_and_paths_follow_locked_identity() {
    assert_eq!(D1_DO_UNIQUE_KEY, "open-compute-d1-v1");
    assert_eq!(D1_DO_STORAGE_SUBDIR, "d1/workerd-do");

    let inst_a = InstanceId::generate();
    let inst_b = InstanceId::generate();
    let res = ResourceId::generate();
    let name_a = workerd_d1_database_name(inst_a, res);
    let name_b = workerd_d1_database_name(inst_b, res);
    assert_eq!(name_a, format!("{inst_a}:{res}"));

    let hex_a = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &name_a);
    let hex_b = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &name_b);
    let kv_hex_a = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &name_a);
    assert_eq!(hex_a.len(), 64);
    assert!(
        hex_a
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_ne!(hex_a, hex_b);
    assert_ne!(hex_a, kv_hex_a);

    let root = Path::new("/var/lib/open-compute");
    let do_root = workerd_d1_do_storage_root(root);
    assert_eq!(do_root, root.join("d1/workerd-do"));
    assert_eq!(
        workerd_d1_actor_sqlite_path(&do_root, &hex_a),
        root.join(format!("d1/workerd-do/open-compute-d1-v1/{hex_a}.sqlite"))
    );
}

#[test]
fn offline_d1_migration_merges_uncheckpointed_wal_strips_legacy_tables_and_is_idempotent() {
    let (_temp, root) = unique_root();
    fs::create_dir_all(&root).unwrap();
    let instance_id = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let paths = D1Paths::open(&root).unwrap();
    let staging = paths.create_database_staging(resource_id).unwrap();
    let staged_db = staging.join("data.sqlite");
    let _ = D1Engine::create(
        &staged_db,
        instance_id,
        resource_id,
        1_000,
        64 * 1024 * 1024,
    )
    .unwrap();
    paths
        .publish_staging(&staging, instance_id, resource_id)
        .unwrap();
    let legacy_db = paths.database_path(instance_id, resource_id);

    // Seed user tables, indexes, triggers, 5-term view, _cf_KV, d1_migrations, and leave
    // uncheckpointed WAL frames open during migration.
    {
        let conn = Connection::open(&legacy_db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0_i64)
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL, payload BLOB);
             CREATE INDEX idx_items_label ON items(label);
             CREATE TABLE audit_log (id INTEGER PRIMARY KEY, item_label TEXT NOT NULL);
             CREATE TRIGGER tr_items_audit AFTER INSERT ON items BEGIN
               INSERT INTO audit_log(item_label) VALUES (NEW.label);
             END;
             CREATE VIEW v_five_ok AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5;
             CREATE TABLE d1_migrations (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO d1_migrations (id, name) VALUES (1, '0001_init.sql');
             CREATE TABLE _cf_KV (key TEXT PRIMARY KEY, value BLOB);
             INSERT INTO _cf_KV (key, value) VALUES ('tenant-key', X'CAFE');
             INSERT INTO items (label, payload) VALUES ('alpha', X'0102'), ('beta', X'0304');",
        )
        .unwrap();

        // Confirm uncheckpointed WAL frames exist before migration.
        let mut wal_os = legacy_db.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = std::path::PathBuf::from(wal_os);
        assert!(
            fs::metadata(&wal_path).is_ok_and(|m| m.len() > 0),
            "expected non-empty uncheckpointed -wal file"
        );
        let src_bytes_before = Sha256::digest(fs::read(&legacy_db).unwrap());

        let d1_do_root = workerd_d1_do_storage_root(&root);
        let outcome = migrate_legacy_d1_database_to_workerd_do(&D1DoDatabaseMigrationRequest {
            legacy_db_path: &legacy_db,
            d1_do_storage_root: &d1_do_root,
            instance_id,
            resource_id,
            busy_timeout_ms: 5_000,
        })
        .unwrap();

        // Source DB file was never mutated.
        let src_bytes_after = Sha256::digest(fs::read(&legacy_db).unwrap());
        assert_eq!(src_bytes_before, src_bytes_after);
        drop(conn);

        assert!(!outcome.skipped_existing);
        assert_eq!(outcome.resource_id, resource_id);
        assert_eq!(
            outcome.database_name,
            workerd_d1_database_name(instance_id, resource_id)
        );
        assert_eq!(
            outcome.actor_hex,
            workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &outcome.database_name)
        );
        // 4 non-_cf_ tables: __open_compute_migrations (0), audit_log (2), d1_migrations (1), items (2) => 5 rows.
        // (`_cf_KV` is physically preserved in the actor SQLite file but excluded from user parity counts per 3B-F14.)
        assert_eq!(outcome.migrated_tables, 4);
        assert_eq!(outcome.migrated_rows, 5);

        let actor_db = workerd_d1_actor_sqlite_path(&d1_do_root, &outcome.actor_hex);
        assert!(actor_db.is_file());
        assert_no_wal_sidecars(&actor_db);

        let target = Connection::open(&actor_db).unwrap();
        let page_size: i64 = target
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .unwrap();
        let journal_mode: String = target
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        let quick_check: String = target
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .unwrap();
        assert_eq!(page_size, 4096);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(quick_check, "ok");

        // Legacy platform-internal metadata tables must be removed while `__open_compute_migrations` is kept (3B-F5).
        let legacy_table_count: i64 = target
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table'
                   AND name IN ('__open_compute_meta', 'refinery_schema_history')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_table_count, 0);
        let migrations_table_count: i64 = target
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = '__open_compute_migrations'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(migrations_table_count, 1);

        // User tables, rows from uncheckpointed WAL, _cf_KV, d1_migrations, index, trigger, 5-term view intact.
        let items: Vec<(String, Vec<u8>)> = target
            .prepare("SELECT label, payload FROM items ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            items,
            vec![
                ("alpha".to_owned(), vec![0x01, 0x02]),
                ("beta".to_owned(), vec![0x03, 0x04]),
            ]
        );
        let audit_count: i64 = target
            .query_row("SELECT COUNT(*) FROM audit_log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(audit_count, 2);
        let migration_name: String = target
            .query_row("SELECT name FROM d1_migrations WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(migration_name, "0001_init.sql");
        let kv_val: Vec<u8> = target
            .query_row(
                "SELECT value FROM _cf_KV WHERE key = 'tenant-key'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kv_val, vec![0xCA, 0xFE]);
        let five_count: i64 = target
            .query_row("SELECT COUNT(*) FROM v_five_ok", [], |row| row.get(0))
            .unwrap();
        assert_eq!(five_count, 5);
        let has_index: bool = target
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_items_label')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(has_index);

        // Simulate post-boot write on the Hybrid DO SQLite, verifying trigger still fires too!
        target
            .execute(
                "INSERT INTO items(label, payload) VALUES ('post-boot', X'BEEF')",
                [],
            )
            .unwrap();
        let audit_after_live: i64 = target
            .query_row("SELECT COUNT(*) FROM audit_log", [], |row| row.get(0))
            .unwrap();
        assert_eq!(audit_after_live, 3);
        drop(target);

        // Idempotent second run must skip existing DO file and preserve post-boot live writes.
        let second = migrate_legacy_d1_database_to_workerd_do(&D1DoDatabaseMigrationRequest {
            legacy_db_path: &legacy_db,
            d1_do_storage_root: &d1_do_root,
            instance_id,
            resource_id,
            busy_timeout_ms: 5_000,
        })
        .unwrap();
        assert!(second.skipped_existing);
        assert_eq!(second.migrated_tables, 0);
        assert_eq!(second.migrated_rows, 0);

        let reopened = Connection::open(&actor_db).unwrap();
        let live_exists: bool = reopened
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM items WHERE label = 'post-boot')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(live_exists);
    }
}

#[test]
fn offline_d1_migration_rejects_six_term_compound_select_without_mutating_source_or_history() {
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;

    let (resource_id, engine) = create_ready_d1_resource(&storage, "six-term-db", true);
    let engine = engine.unwrap();
    engine
        .exec(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
             INSERT INTO items (label) VALUES ('healthy-row');
             CREATE VIEW six_term_view AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6;
             CREATE TRIGGER six_term_trigger AFTER INSERT ON items BEGIN
               INSERT INTO items(label)
                 SELECT 'a' UNION ALL SELECT 'b' UNION ALL SELECT 'c'
                 UNION ALL SELECT 'd' UNION ALL SELECT 'e' UNION ALL SELECT 'f';
             END;",
            limits(),
        )
        .unwrap();

    // Capture a real Time Travel snapshot file and catalog record before migration attempt.
    let paths = D1Paths::open(&root).unwrap();
    let snap_stage = paths
        .snapshot_staging_path(instance_id, resource_id, 1)
        .unwrap();
    engine.online_backup(&snap_stage).unwrap();
    let snap_file = paths
        .publish_snapshot(&snap_stage, instance_id, resource_id, 1)
        .unwrap();
    let snap_bytes = fs::read(&snap_file).unwrap();
    let snap_sha: [u8; 32] = Sha256::digest(&snap_bytes).into();
    let snap_key = D1Paths::snapshot_key(instance_id, resource_id, 1);
    let history = D1SnapshotRepository::new(storage.db());
    let recorded = history
        .record_completed_snapshot(
            instance_id,
            resource_id,
            1,
            &snap_key,
            &snap_sha,
            snap_bytes.len() as u64,
            2_000,
        )
        .unwrap();

    let legacy_path = paths.database_path(instance_id, resource_id);
    let legacy_sha_before = Sha256::digest(fs::read(&legacy_path).unwrap());

    let err = migrate_storage_legacy_d1_to_workerd_do(&storage).unwrap_err();
    assert_eq!(err.code(), ErrorCode::SchemaUnsupported);
    assert_ne!(err.code(), ErrorCode::D1DatabaseCorrupt);
    assert_ne!(err.code(), ErrorCode::ResourceUnavailable);
    assert!(
        err.message().contains("SQLITE_LIMIT_COMPOUND_SELECT = 5"),
        "expected compound SELECT limit explanation: {}",
        err.message()
    );
    assert!(
        !err.message().contains("UNION ALL") && !err.message().contains("SELECT 1"),
        "error message must not leak raw SQL: {}",
        err.message()
    );
    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::Blocked);
    let finding = report
        .findings
        .iter()
        .find(|f| f.category == PreflightFindingCategory::D1CompoundSelectLimitExceeded)
        .expect("expected D1CompoundSelectLimitExceeded finding");
    assert_eq!(
        finding.offending_objects,
        vec![
            "trigger:six_term_trigger".to_owned(),
            "view:six_term_view".to_owned(),
        ]
    );

    // Target DO namespace dir must have zero files (no partial DB left behind).
    let do_ns_dir = workerd_d1_do_storage_root(&root).join(D1_DO_UNIQUE_KEY);
    assert_eq!(fs::read_dir(&do_ns_dir).unwrap().count(), 0);

    // Source DB stays untouched, healthy in catalog, and fully queryable.
    assert_eq!(
        Sha256::digest(fs::read(&legacy_path).unwrap()),
        legacy_sha_before
    );
    let record = D1DatabaseRepository::new(storage.db())
        .get(instance_id, resource_id)
        .unwrap();
    assert_eq!(record.resource.availability, ResourceAvailability::Healthy);
    assert_eq!(record.resource.availability_code, None);
    let legacy_conn = Connection::open(&legacy_path).unwrap();
    let label: String = legacy_conn
        .query_row("SELECT label FROM items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(label, "healthy-row");

    // Time Travel history metadata & snapshot file remain completely intact.
    assert_eq!(
        history.latest_snapshot(instance_id, resource_id).unwrap(),
        Some(recorded)
    );
    assert_eq!(fs::read(&snap_file).unwrap(), snap_bytes);
}

#[test]
fn instance_d1_migration_preserves_time_travel_passes_hybrid_preflight_and_supports_hybrid_r5_copy()
{
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;

    let (db_history_id, engine_history) = create_ready_d1_resource(&storage, "d1-history", true);
    let (db_plain_id, engine_plain) = create_ready_d1_resource(&storage, "d1-plain", true);
    let (db_lazy_id, _) = create_ready_d1_resource(&storage, "d1-lazy-hybrid", false);

    let engine_history = engine_history.unwrap();
    engine_history
        .exec(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);
             INSERT INTO users (id, email) VALUES (1, 'a@example.com'), (2, 'b@example.com');",
            limits(),
        )
        .unwrap();

    // Create a completed Time Travel snapshot on db_history_id (metadata + on-disk snapshot file).
    let paths = D1Paths::open(&root).unwrap();
    let snap_stage = paths
        .snapshot_staging_path(instance_id, db_history_id, 1)
        .unwrap();
    engine_history.online_backup(&snap_stage).unwrap();
    let snap_file = paths
        .publish_snapshot(&snap_stage, instance_id, db_history_id, 1)
        .unwrap();
    let snap_bytes = fs::read(&snap_file).unwrap();
    let snap_sha: [u8; 32] = Sha256::digest(&snap_bytes).into();
    let snap_key = D1Paths::snapshot_key(instance_id, db_history_id, 1);
    let history = D1SnapshotRepository::new(storage.db());
    let recorded = history
        .record_completed_snapshot(
            instance_id,
            db_history_id,
            1,
            &snap_key,
            &snap_sha,
            snap_bytes.len() as u64,
            1_500,
        )
        .unwrap();

    // Verify standalone offline SQL export helper works on legacy binary snapshots without emitting
    // legacy internal tables or PRAGMA user_version.
    let exported_sql = String::from_utf8(
        D1Engine::export_sqlite_to_sql(
            &snap_file,
            &D1ExportOptions::default(),
            D1_MAX_TRANSFER_SQL_BYTES,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(exported_sql.contains("CREATE TABLE users"));
    assert!(!exported_sql.contains("__open_compute_meta"));
    assert!(!exported_sql.contains("refinery_schema_history"));
    assert!(exported_sql.contains("__open_compute_migrations"));
    assert!(!exported_sql.contains("PRAGMA user_version"));
    let replay_conn = Connection::open_in_memory().unwrap();
    replay_conn.execute_batch(&exported_sql).unwrap();
    let replayed_emails: Vec<String> = replay_conn
        .prepare("SELECT email FROM users ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        replayed_emails,
        vec!["a@example.com".to_owned(), "b@example.com".to_owned()]
    );

    // Verify D1Paths::snapshot_staging_path also works on brand-new lazy Hybrid DBs without legacy dir.
    let lazy_stage = paths
        .snapshot_staging_path(instance_id, db_lazy_id, 1)
        .unwrap();
    fs::write(&lazy_stage, b"SELECT 1;\n").unwrap();
    crate::fs::chmod(&lazy_stage, 0o600).unwrap();
    let lazy_snap = paths
        .publish_snapshot(&lazy_stage, instance_id, db_lazy_id, 1)
        .unwrap();
    assert!(lazy_snap.is_file());

    let engine_plain = engine_plain.unwrap();
    engine_plain
        .exec(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
             INSERT INTO notes (body) VALUES ('hello');
             CREATE VIEW v_five AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5;",
            limits(),
        )
        .unwrap();
    drop(engine_history);
    drop(engine_plain);

    // First pre-boot migration converts both legacy DBs and skips lazy Hybrid DB.
    let first = migrate_storage_legacy_d1_to_workerd_do(&storage).unwrap();
    assert_eq!(first.migrated_databases, 2);
    assert_eq!(first.skipped_existing_databases, 0);
    assert_eq!(first.skipped_missing_legacy_databases, 1);
    assert_eq!(first.migrated_tables, 4);
    assert_eq!(first.migrated_rows, 3);

    // Time Travel metadata & snapshot file are preserved untouched.
    assert_eq!(
        history.latest_snapshot(instance_id, db_history_id).unwrap(),
        Some(recorded.clone())
    );
    assert_eq!(fs::read(&snap_file).unwrap(), snap_bytes);

    // Second run is strictly idempotent.
    let second = migrate_storage_legacy_d1_to_workerd_do(&storage).unwrap();
    assert_eq!(second.migrated_databases, 0);
    assert_eq!(second.skipped_existing_databases, 2);
    assert_eq!(second.skipped_missing_legacy_databases, 1);

    drop(storage);

    // Remove legacy data.sqlite files; Hybrid preflight still passes CompatibleInPlace.
    for id in [db_history_id, db_plain_id] {
        fs::remove_file(root.join(format!("d1/{instance_id}/{id}/data.sqlite"))).unwrap();
    }
    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::CompatibleInPlace);

    // Hybrid -> Hybrid R5 copy migration copies DO SQLite files cleanly + preserves history files!
    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root.clone(),
        staged_target_dir: staged_root.clone(),
        master_key_file: config.master_key_file.clone(),
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 3_000,
    })
    .unwrap();
    assert_eq!(verified.preserved_d1_databases, 3);
    assert_eq!(verified.preserved_d1_tables, 4);
    assert_eq!(verified.preserved_d1_rows, 3);

    let staged_do_root = workerd_d1_do_storage_root(&staged_root);
    let hist_hex = workerd_actor_id_hex(
        D1_DO_UNIQUE_KEY,
        &workerd_d1_database_name(instance_id, db_history_id),
    );
    let plain_hex = workerd_actor_id_hex(
        D1_DO_UNIQUE_KEY,
        &workerd_d1_database_name(instance_id, db_plain_id),
    );
    let staged_hist_db = workerd_d1_actor_sqlite_path(&staged_do_root, &hist_hex);
    let staged_plain_db = workerd_d1_actor_sqlite_path(&staged_do_root, &plain_hex);
    assert_no_wal_sidecars(&staged_hist_db);
    assert_no_wal_sidecars(&staged_plain_db);

    let staged_conn = Connection::open(&staged_hist_db).unwrap();
    let user_count: i64 = staged_conn
        .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
        .unwrap();
    assert_eq!(user_count, 2);
    drop(staged_conn);

    // Verify Time Travel snapshot file AND d1_snapshots metadata survived R5 copy migration!
    let staged_paths = D1Paths::open(&staged_root).unwrap();
    let staged_snap_file = staged_paths
        .resolve_snapshot_key(&snap_key, instance_id, db_history_id, 1)
        .unwrap();
    assert_eq!(fs::read(&staged_snap_file).unwrap(), snap_bytes);
    let reopened = PlatformStorage::bootstrap(&storage_config(&staged_root), &SystemClock).unwrap();
    assert_eq!(
        D1SnapshotRepository::new(reopened.db())
            .latest_snapshot(instance_id, db_history_id)
            .unwrap(),
        Some(recorded)
    );
    drop(reopened);

    // Injecting a 6-term UNION ALL view into a Hybrid D1 DO SQLite must block Hybrid preflight
    // with D1CompoundSelectLimitExceeded -> SchemaUnsupported (never Corrupt!).
    {
        let src_plain_db =
            workerd_d1_actor_sqlite_path(&workerd_d1_do_storage_root(&root), &plain_hex);
        let conn = Connection::open(&src_plain_db).unwrap();
        conn.execute_batch(
            "CREATE VIEW bad_hybrid_view AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6;",
        )
        .unwrap();
    }
    let blocked =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(blocked.status, PreflightStatus::Blocked);
    assert_eq!(
        blocked.to_platform_error().unwrap().code(),
        ErrorCode::SchemaUnsupported
    );
    assert!(blocked.findings.iter().any(|f| {
        f.category == PreflightFindingCategory::D1CompoundSelectLimitExceeded
            && f.database_kind == PreflightDatabaseKind::D1
            && f.offending_objects
                .contains(&"view:bad_hybrid_view".to_owned())
    }));
}

#[test]
fn offline_d1_migration_rejects_identity_mismatch_without_publishing_partial_do_file() {
    let (_temp, root) = unique_root();
    fs::create_dir_all(&root).unwrap();
    let instance_id = InstanceId::generate();
    let other_instance = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let paths = D1Paths::open(&root).unwrap();
    let staging = paths.create_database_staging(resource_id).unwrap();
    let staged_db = staging.join("data.sqlite");
    let _ = D1Engine::create(
        &staged_db,
        instance_id,
        resource_id,
        1_000,
        64 * 1024 * 1024,
    )
    .unwrap();
    paths
        .publish_staging(&staging, instance_id, resource_id)
        .unwrap();

    let d1_do_root = workerd_d1_do_storage_root(&root);
    let err = migrate_legacy_d1_database_to_workerd_do(&D1DoDatabaseMigrationRequest {
        legacy_db_path: &paths.database_path(instance_id, resource_id),
        d1_do_storage_root: &d1_do_root,
        instance_id: other_instance,
        resource_id,
        busy_timeout_ms: 5_000,
    })
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::MigrationFailed);

    let ns_dir = d1_do_root.join(D1_DO_UNIQUE_KEY);
    assert_eq!(fs::read_dir(&ns_dir).unwrap().count(), 0);
}

#[test]
fn copy_migration_skips_missing_failed_expired_and_complete_transfer_files_but_requires_active() {
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let (db_id, _) = create_ready_d1_resource(&storage, "transfers-db", false);
    let d1_do_root = workerd_d1_do_storage_root(&root);
    fs::create_dir_all(d1_do_root.join(D1_DO_UNIQUE_KEY)).unwrap();
    let paths = D1Paths::open(&root).unwrap();
    let snap_stage = paths.snapshot_staging_path(instance_id, db_id, 1).unwrap();
    let snap_bytes = b"SELECT 1;\n";
    fs::write(&snap_stage, snap_bytes).unwrap();
    crate::fs::chmod(&snap_stage, 0o600).unwrap();
    let _ = paths
        .publish_snapshot(&snap_stage, instance_id, db_id, 1)
        .unwrap();
    let snap_key = D1Paths::snapshot_key(instance_id, db_id, 1);
    let snap_sha: [u8; 32] = Sha256::digest(snap_bytes).into();
    D1SnapshotRepository::new(storage.db())
        .record_completed_snapshot(
            instance_id,
            db_id,
            1,
            &snap_key,
            &snap_sha,
            snap_bytes.len() as u64,
            10,
        )
        .unwrap();

    let insert_transfer = |storage: &PlatformStorage,
                           id: &str,
                           kind: &str,
                           state: &str,
                           filename: &str| {
        let key = D1Paths::transfer_key(instance_id, db_id, id, filename);
        let action = if kind == "import" {
            "upload"
        } else {
            "download"
        };
        let etag = (kind == "import").then_some([3_u8; 16]);
        let completed_at = matches!(state, "complete" | "failed" | "expired").then_some(20_i64);
        let error_code = (state == "failed").then_some("RESOURCE_UNAVAILABLE");
        storage
            .db()
            .with_immediate(|tx| {
                tx.execute(
                    "INSERT INTO d1_transfer_sessions
                     (id, resource_id, kind, state, at_session_version, filename, file_key, etag_md5,
                      sha256, size_bytes, token_fingerprint, token_action, token_expires_at_ms,
                      created_at_ms, updated_at_ms, completed_at_ms, error_code)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, 12, ?9, ?10, 99999, 10, 20, ?11, ?12)",
                    rusqlite::params![
                        id,
                        db_id,
                        kind,
                        state,
                        filename,
                        key,
                        etag.as_ref().map(<[u8; 16]>::as_slice),
                        [5_u8; 32].as_slice(),
                        [7_u8; 32].as_slice(),
                        action,
                        completed_at,
                        error_code,
                    ],
                )
                .map_err(|_| open_compute_core::PlatformError::new(ErrorCode::Internal, "failed to insert transfer fixture"))?;
                Ok(())
            })
            .unwrap();
    };
    insert_transfer(
        &storage,
        "00000000-0000-7000-8000-000000000001",
        "export",
        "failed",
        "f.sql",
    );
    insert_transfer(
        &storage,
        "00000000-0000-7000-8000-000000000002",
        "export",
        "expired",
        "e.sql",
    );
    insert_transfer(
        &storage,
        "00000000-0000-7000-8000-000000000003",
        "export",
        "complete",
        "c.sql",
    );
    drop(storage);

    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root.clone(),
        staged_target_dir: staged_root,
        master_key_file: config.master_key_file.clone(),
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 2_000,
    })
    .unwrap();
    assert_eq!(verified.preserved_d1_databases, 1);

    // An active uploaded transfer with a missing body must still fail migration.
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    insert_transfer(
        &storage,
        "00000000-0000-7000-8000-000000000004",
        "import",
        "uploaded",
        "u.sql",
    );
    drop(storage);
    let staged_temp_2 = tempfile::tempdir().unwrap();
    let err = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root,
        staged_target_dir: staged_temp_2.path().join("staged"),
        master_key_file: config.master_key_file,
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 2_000,
    })
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::MigrationFailed);
}
