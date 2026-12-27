use super::*;
use open_compute_core::{D1Config, InstanceId, ResourceId};
use std::sync::atomic::{AtomicU64, Ordering};

const QUOTA: u64 = 256 * 1024 * 1024;

fn limits() -> D1QueryLimits {
    D1QueryLimits::batch(&D1Config::default()).unwrap()
}

#[test]
fn verified_sql_export_round_trips_through_fenced_import() {
    let temp = tempfile::tempdir().unwrap();
    let source_account = InstanceId::generate();
    let source_resource = ResourceId::generate();
    let source = D1Engine::create(
        &temp.path().join("source.sqlite"),
        source_account,
        source_resource,
        10,
        QUOTA,
    )
    .unwrap();
    source
        .exec(
            "CREATE TABLE items(
               id INTEGER PRIMARY KEY,
               value TEXT,
               payload BLOB,
               derived TEXT GENERATED ALWAYS AS (value || '!') STORED
             );
             CREATE INDEX items_value ON items(value);
             INSERT INTO items(value, payload) VALUES ('it''s safe' || char(0) || 'tail', X'00ff');
             CREATE TABLE z_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE a_child(parent_id INTEGER REFERENCES z_parent(id));
             INSERT INTO z_parent VALUES (7);
             INSERT INTO a_child VALUES (7)",
            limits(),
        )
        .unwrap();
    let snapshot = temp.path().join("snapshot.sqlite");
    source.online_backup(&snapshot).unwrap();
    let sql = D1Engine::export_sqlite_to_sql(
        &snapshot,
        &D1ExportOptions::default(),
        super::super::D1_MAX_TRANSFER_SQL_BYTES,
    )
    .unwrap();
    let sql = String::from_utf8(sql).unwrap();
    assert!(!sql.contains("__open_compute_meta") && !sql.contains("refinery_schema_history"));

    let schema_only = String::from_utf8(
        D1Engine::export_sqlite_to_sql(
            &snapshot,
            &D1ExportOptions {
                no_schema: false,
                no_data: true,
                tables: ["items".to_owned()].into_iter().collect(),
            },
            super::super::D1_MAX_TRANSFER_SQL_BYTES,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(schema_only.contains("CREATE TABLE items"));
    assert!(!schema_only.contains("INSERT INTO \"items\""));
    let data_only = String::from_utf8(
        D1Engine::export_sqlite_to_sql(
            &snapshot,
            &D1ExportOptions {
                no_schema: true,
                no_data: false,
                tables: ["items".to_owned()].into_iter().collect(),
            },
            super::super::D1_MAX_TRANSFER_SQL_BYTES,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!data_only.contains("CREATE TABLE"));
    assert!(data_only.contains("INSERT INTO \"items\""));
    assert!(
        D1Engine::export_sqlite_to_sql(
            &snapshot,
            &D1ExportOptions {
                no_schema: false,
                no_data: false,
                tables: ["missing".to_owned()].into_iter().collect(),
            },
            super::super::D1_MAX_TRANSFER_SQL_BYTES,
        )
        .is_err()
    );

    let destination = D1Engine::create(
        &temp.path().join("destination.sqlite"),
        InstanceId::generate(),
        ResourceId::generate(),
        20,
        QUOTA,
    )
    .unwrap();
    let fenced_count = AtomicU64::new(0);
    let count = destination
        .import_sql(&sql, limits(), |result| {
            fenced_count.store(result.num_queries, Ordering::Release);
            Ok(())
        })
        .unwrap();
    assert_eq!(fenced_count.load(Ordering::Acquire), count.num_queries);
    assert!(count.num_queries >= 3);
    assert!(count.duration_ms >= 0.0);
    assert_eq!(count.rows_read, 0);
    assert!(count.rows_written >= 2);
    assert!(count.size_after > 0);
    let connection = destination.open().unwrap();
    let row: (String, Vec<u8>, String) = connection
        .query_row("SELECT value, payload, derived FROM items", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(
        row,
        (
            "it's safe\0tail".to_owned(),
            vec![0, 255],
            "it's safe\0tail!".to_owned()
        )
    );
    let child: i64 = connection
        .query_row("SELECT parent_id FROM a_child", [], |row| row.get(0))
        .unwrap();
    assert_eq!(child, 7);
}

#[test]
fn import_rolls_back_before_and_after_the_external_fence() {
    let temp = tempfile::tempdir().unwrap();
    let engine = D1Engine::create(
        &temp.path().join("database.sqlite"),
        InstanceId::generate(),
        ResourceId::generate(),
        10,
        QUOTA,
    )
    .unwrap();
    let called = AtomicU64::new(0);
    assert!(
        engine
            .import_sql(
                "CREATE TABLE rolled_back(value TEXT); INSERT INTO missing VALUES (1)",
                limits(),
                |result| {
                    called.store(result.num_queries, Ordering::Release);
                    Ok(())
                },
            )
            .is_err()
    );
    assert_eq!(called.load(Ordering::Acquire), 0);

    let rejected = PlatformError::new(ErrorCode::ResourceInvariantViolation, "fence rejected");
    assert_eq!(
        engine
            .import_sql("CREATE TABLE fenced(value TEXT)", limits(), |_| {
                Err(rejected.clone())
            })
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let connection = engine.open().unwrap();
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema
             WHERE type = 'table' AND name IN ('rolled_back', 'fenced')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn export_sqlite_to_sql_preserves_implicit_rowid_and_sqlite_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.sqlite");
    let src = Connection::open(&src_path).unwrap();
    src.execute_batch(
        "CREATE TABLE implicit_rows (body TEXT);
         INSERT INTO implicit_rows (rowid, body) VALUES (7, 'kept');
         CREATE TABLE auto_rows (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT);
         INSERT INTO auto_rows (id, body) VALUES (41, 'gone');
         DELETE FROM auto_rows;",
    )
    .unwrap();
    drop(src);

    let sql_bytes =
        D1Engine::export_sqlite_to_sql(&src_path, &D1ExportOptions::default(), 1024 * 1024)
            .unwrap();
    let sql = String::from_utf8(sql_bytes).unwrap();
    let dst = Connection::open_in_memory().unwrap();
    dst.execute_batch(&sql).unwrap();

    let rowid: i64 = dst
        .query_row(
            "SELECT _rowid_ FROM implicit_rows WHERE body = 'kept'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rowid, 7, "3B-R11: implicit rowid must be preserved");

    dst.execute("INSERT INTO auto_rows (body) VALUES ('next')", [])
        .unwrap();
    let next_id: i64 = dst
        .query_row("SELECT id FROM auto_rows WHERE body = 'next'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        next_id, 42,
        "3B-R11: sqlite_sequence must be preserved for emptied AUTOINCREMENT table"
    );
}
