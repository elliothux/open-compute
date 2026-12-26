use super::*;
use open_compute_core::{D1Config, InstanceId, ResourceId};

fn engine() -> (tempfile::TempDir, D1Engine) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("data.sqlite");
    let engine = D1Engine::create(
        &path,
        InstanceId::generate(),
        ResourceId::generate(),
        10,
        256 * 1024 * 1024,
    )
    .unwrap();
    (temp, engine)
}

fn limits() -> D1QueryLimits {
    D1QueryLimits::query(&D1Config::default()).unwrap()
}

fn statement(sql: impl Into<String>, params: Vec<D1Value>) -> D1Statement {
    D1Statement {
        sql: sql.into(),
        params,
    }
}

#[test]
fn readonly_preflight_query_and_batch_reject_every_invalid_shape() {
    let (_temp, engine) = engine();
    assert_eq!(
        engine
            .statements_readonly(&[], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1InvalidBatch
    );
    let oversized = vec![statement("SELECT 1", vec![]); D1_MAX_BATCH_STATEMENTS + 1];
    assert_eq!(
        engine
            .statements_readonly(&oversized, limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1InvalidBatch
    );
    assert_eq!(
        engine
            .statements_readonly(&[statement("SELECT ?1", vec![])], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1ParameterMismatch
    );
    assert_eq!(
        engine
            .statements_readonly(&[statement("not valid SQL", vec![])], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1SqlInvalid
    );
    assert!(
        engine
            .statements_readonly(&[statement("SELECT 1", vec![])], limits())
            .unwrap()
    );
    assert!(
        !engine
            .statements_readonly(
                &[statement("CREATE TABLE shaped(id INTEGER)", vec![])],
                limits()
            )
            .unwrap()
    );

    for invalid in [
        statement("", vec![]),
        statement("SELECT 1; SELECT 2", vec![]),
        statement("SELECT ?1", vec![]),
        statement("SELECT ?1", vec![D1Value::Real(f64::INFINITY)]),
        statement(
            "SELECT ?1",
            vec![D1Value::Blob(vec![0; D1_MAX_VALUE_OR_ROW_BYTES + 1])],
        ),
    ] {
        assert!(engine.query(&invalid, limits()).is_err());
    }
    assert_eq!(
        engine.batch(&[], limits()).unwrap_err().code(),
        ErrorCode::D1InvalidBatch
    );
    assert_eq!(
        engine.batch(&oversized, limits()).unwrap_err().code(),
        ErrorCode::D1InvalidBatch
    );
    assert_eq!(
        engine
            .batch(&[statement("", vec![])], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1InvalidBatch
    );
    assert_eq!(
        engine
            .batch(&[statement("SELECT ?1", vec![])], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1ParameterMismatch
    );
    assert_eq!(
        engine
            .batch(&[statement("not valid SQL", vec![])], limits())
            .unwrap_err()
            .code(),
        ErrorCode::D1SqlInvalid
    );
    let readonly = engine
        .batch(
            &[statement("SELECT 1", vec![]), statement("SELECT 2", vec![])],
            limits(),
        )
        .unwrap();
    assert_eq!(readonly.len(), 2);
}

#[test]
fn query_batch_splits_query_objects_and_rolls_back_the_whole_sequence() {
    let (_temp, engine) = engine();
    let results = engine
        .query_batch(
            &[
                statement(
                    "CREATE TABLE items(id INTEGER PRIMARY KEY, value TEXT NOT NULL);\
                     INSERT INTO items VALUES (1, ?1);\
                     INSERT INTO items VALUES (2, ?1);",
                    vec![D1Value::Text("alpha".into()), D1Value::Text("beta".into())],
                ),
                statement("SELECT value FROM items ORDER BY id", vec![]),
            ],
            limits(),
        )
        .unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(
        results[3].rows,
        vec![
            vec![D1Value::Text("alpha".into())],
            vec![D1Value::Text("beta".into())]
        ]
    );

    assert_eq!(
        engine
            .query_batch(
                &[statement(
                    "INSERT INTO items VALUES (3, 'rolled back');\
                     INSERT INTO items VALUES (1, 'duplicate');",
                    vec![],
                )],
                limits(),
            )
            .unwrap_err()
            .code(),
        ErrorCode::D1SqlInvalid
    );
    let count = engine
        .query(&statement("SELECT count(*) FROM items", vec![]), limits())
        .unwrap();
    assert_eq!(count.rows, vec![vec![D1Value::Integer(2)]]);
}

#[test]
fn exec_and_migration_validation_fail_closed_before_mutation() {
    let (_temp, engine) = engine();
    for sql in ["", " -- comment only", "SELECT ?1"] {
        assert!(engine.exec(sql, limits()).is_err());
    }
    let too_long = "x".repeat(D1_MAX_SQL_BYTES + 1);
    assert_eq!(
        engine.exec(&too_long, limits()).unwrap_err().code(),
        ErrorCode::D1SqlInvalid
    );
    assert_eq!(
        engine
            .apply_migrations(&[], limits(), 20)
            .unwrap_err()
            .code(),
        ErrorCode::D1SqlInvalid
    );
    let sql = "CREATE TABLE migrated(id INTEGER)";
    let migration = |id, name: &str, sql: &str| D1Migration {
        id,
        name: name.to_owned(),
        sha256: Sha256::digest(sql.as_bytes()).into(),
        sql: sql.to_owned(),
    };
    for migrations in [
        vec![migration(0, "zero.sql", sql)],
        vec![migration(1, "", sql)],
        vec![
            migration(1, "same.sql", sql),
            migration(1, "other.sql", sql),
        ],
        vec![migration(1, "same.sql", sql), migration(2, "same.sql", sql)],
        vec![D1Migration {
            sha256: [0; 32],
            ..migration(1, "hash.sql", sql)
        }],
    ] {
        assert_eq!(
            engine
                .apply_migrations(&migrations, limits(), 20)
                .unwrap_err()
                .code(),
            ErrorCode::D1MigrationDrift
        );
    }
    let long_name = "x".repeat(256);
    assert_eq!(
        engine
            .apply_migrations(&[migration(1, &long_name, sql)], limits(), 20)
            .unwrap_err()
            .code(),
        ErrorCode::D1MigrationDrift
    );
}

fn assert_code<T: std::fmt::Debug>(result: Result<T, PlatformError>, code: ErrorCode) {
    assert_eq!(result.unwrap_err().code(), code);
}

#[test]
fn query_batch_rolls_back_rebuild_when_tail_results_or_parameters_fail() {
    let (_temp, engine) = engine();
    engine
        .exec(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, value TEXT);
             INSERT INTO items VALUES (1, 'original')",
            limits(),
        )
        .unwrap();
    let before = engine.session_version().unwrap();
    let rebuild = statement(
        "CREATE TABLE replacement(id INTEGER PRIMARY KEY, label TEXT);
         INSERT INTO replacement SELECT id, 'changed' FROM items;
         DROP TABLE items;
         ALTER TABLE replacement RENAME TO items",
        vec![],
    );
    let one_row = D1QueryLimits {
        max_result_rows: 1,
        ..limits()
    };
    let six_bytes = D1QueryLimits {
        max_result_bytes: 6,
        ..limits()
    };
    assert_code(
        engine.batch(
            &[
                statement("INSERT INTO items VALUES (2, 'rolled back')", vec![]),
                statement("SELECT id AS i FROM items WHERE id = 1", vec![]),
                statement("SELECT id AS i FROM items WHERE id = 2", vec![]),
            ],
            one_row,
        ),
        ErrorCode::D1LimitError,
    );
    let cases = [
        (
            statement("SELECT 'ab' AS v; SELECT 'cd' AS v", vec![]),
            one_row,
            ErrorCode::D1LimitError,
        ),
        (
            statement("SELECT 'ab' AS v; SELECT 'cde' AS v", vec![]),
            six_bytes,
            ErrorCode::D1LimitError,
        ),
        (
            statement("SELECT zeroblob(1000000), zeroblob(1000001)", vec![]),
            limits(),
            ErrorCode::D1LimitError,
        ),
        (
            statement("SELECT 1e999", vec![]),
            limits(),
            ErrorCode::D1InternalProtocolError,
        ),
        (
            statement("SELECT CAST(X'80' AS TEXT)", vec![]),
            limits(),
            ErrorCode::D1InternalProtocolError,
        ),
        (
            statement("SELECT ?1; SELECT ?1", vec![D1Value::Null]),
            limits(),
            ErrorCode::D1ParameterMismatch,
        ),
        (
            statement("SELECT 1", vec![D1Value::Null]),
            limits(),
            ErrorCode::D1ParameterMismatch,
        ),
    ];
    for (tail, budget, code) in cases {
        assert_eq!(
            engine
                .query_batch(&[rebuild.clone(), tail.clone()], budget)
                .unwrap_err()
                .code(),
            code,
            "{}",
            tail.sql
        );
        let result = engine
            .query(&statement("SELECT value FROM items", vec![]), limits())
            .unwrap();
        assert_eq!(result.rows, vec![vec![D1Value::Text("original".into())]]);
        assert_eq!(engine.session_version().unwrap(), before);
    }
    assert_code(
        engine.query_batch(&[statement("-- comment-only batch", vec![])], limits()),
        ErrorCode::D1SqlInvalid,
    );
    // A small input array can still expand beyond the statement budget.
    let chunk = statement("SELECT 0 WHERE 0;".repeat(4_096), vec![]);
    let mut expanded = vec![rebuild.clone()];
    expanded.extend(std::iter::repeat_n(chunk, 16));
    assert_code(
        engine.query_batch(&expanded, limits()),
        ErrorCode::D1LimitError,
    );
    assert_eq!(engine.session_version().unwrap(), before);
    assert_eq!(
        engine
            .query(&statement("SELECT value FROM items", vec![]), limits())
            .unwrap()
            .rows,
        vec![vec![D1Value::Text("original".into())]]
    );
    engine.query_batch(&[rebuild], limits()).unwrap();
    let result = engine
        .query(&statement("SELECT label FROM items", vec![]), limits())
        .unwrap();
    assert_eq!(result.rows, vec![vec![D1Value::Text("changed".into())]]);
    assert_eq!(engine.session_version().unwrap(), before + 1);
}

#[test]
fn migration_chain_rolls_back_pending_schema_and_ledger_on_late_failure() {
    let (_temp, engine) = engine();
    let migration = |id, sql: &str| D1Migration {
        id,
        name: format!("{id:04}.sql"),
        sha256: Sha256::digest(sql.as_bytes()).into(),
        sql: sql.into(),
    };
    let first = migration(
        1,
        "CREATE TABLE items(value); INSERT INTO items VALUES ('kept')",
    );
    let original = engine
        .apply_migrations(std::slice::from_ref(&first), limits(), 20)
        .unwrap();
    let before = engine.session_version().unwrap();
    let second = migration(
        2,
        "ALTER TABLE items ADD COLUMN tag TEXT; UPDATE items SET tag = 'pending'",
    );
    let third = migration(
        3,
        "CREATE TABLE dependent(tag UNIQUE);
         INSERT INTO dependent SELECT tag FROM items RETURNING tag",
    );
    for (chain, code) in [
        (
            vec![first.clone(), third.clone(), second.clone()],
            ErrorCode::D1MigrationDrift,
        ),
        (
            vec![first.clone(), second.clone(), migration(3, "-- no SQL")],
            ErrorCode::D1SqlInvalid,
        ),
        (
            vec![first.clone(), second.clone(), migration(3, "SELECT ?1")],
            ErrorCode::D1ParameterMismatch,
        ),
        (
            vec![
                first.clone(),
                second.clone(),
                migration(
                    3,
                    "CREATE TABLE duplicates(value UNIQUE);
                 INSERT INTO duplicates VALUES (1), (1)",
                ),
            ],
            ErrorCode::D1SqlInvalid,
        ),
    ] {
        assert_eq!(
            engine
                .apply_migrations(&chain, limits(), 21)
                .unwrap_err()
                .code(),
            code
        );
        assert_eq!(engine.migrations().unwrap(), original);
        assert_eq!(engine.session_version().unwrap(), before);
        let result = engine
            .query(&statement("SELECT * FROM items", vec![]), limits())
            .unwrap();
        assert_eq!(result.columns, ["value"]);
        assert_eq!(result.rows, vec![vec![D1Value::Text("kept".into())]]);
    }

    let chain = [first, second, third];
    let internal = engine.open().unwrap();
    internal
        .execute_batch(
            "CREATE TRIGGER reject_third BEFORE INSERT ON __open_compute_migrations
         WHEN NEW.id = 3 BEGIN SELECT RAISE(ABORT, 'test ledger failure'); END;",
        )
        .unwrap();
    assert_code(
        engine.apply_migrations(&chain, limits(), 22),
        ErrorCode::D1DatabaseCorrupt,
    );
    assert_eq!(engine.migrations().unwrap(), original);
    assert_eq!(engine.session_version().unwrap(), before);
    assert!(
        engine
            .query(&statement("SELECT * FROM dependent", vec![]), limits())
            .is_err()
    );
    assert!(
        engine
            .query(&statement("SELECT tag FROM items", vec![]), limits())
            .is_err()
    );
    internal.execute_batch("DROP TRIGGER reject_third").unwrap();
    internal
        .execute(
            "INSERT INTO __open_compute_migrations VALUES (3, ?1, ?2, 22)",
            params![chain[2].name, chain[2].sha256.as_slice()],
        )
        .unwrap();
    let gapped = engine.migrations().unwrap();
    assert_eq!(
        gapped.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        [1, 3]
    );
    assert_code(
        engine.apply_migrations(&chain, limits(), 22),
        ErrorCode::D1MigrationDrift,
    );
    assert_eq!(engine.migrations().unwrap(), gapped);
    assert_eq!(engine.session_version().unwrap(), before);
    assert_code(
        engine.query(&statement("SELECT tag FROM items", vec![]), limits()),
        ErrorCode::D1SqlInvalid,
    );
    internal
        .execute("DELETE FROM __open_compute_migrations WHERE id = 3", [])
        .unwrap();

    internal
        .execute_batch("ALTER TABLE __open_compute_migrations RENAME TO saved_ledger")
        .unwrap();
    assert_code(engine.migrations(), ErrorCode::D1DatabaseCorrupt);
    assert_code(
        engine.apply_migrations(&chain, limits(), 22),
        ErrorCode::D1DatabaseCorrupt,
    );
    assert_eq!(engine.session_version().unwrap(), before);
    internal
        .execute_batch("ALTER TABLE saved_ledger RENAME TO __open_compute_migrations")
        .unwrap();
    assert_eq!(engine.migrations().unwrap(), original);

    let applied = engine.apply_migrations(&chain, limits(), 23).unwrap();
    assert_eq!(applied[0], original[0]);
    assert_eq!(applied[1].applied_at_ms, 23);
    assert_eq!(engine.migrations().unwrap(), applied);
    assert_eq!(engine.session_version().unwrap(), before + 1);
    let result = engine
        .query(&statement("SELECT tag FROM dependent", vec![]), limits())
        .unwrap();
    assert_eq!(result.rows, vec![vec![D1Value::Text("pending".into())]]);
}

#[test]
fn session_version_commit_failure_leaves_ddl_and_migration_history_unchanged() {
    let (_temp, engine) = engine();
    engine
        .exec(
            "CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(parent_id REFERENCES parent DEFERRABLE INITIALLY DEFERRED)",
            limits(),
        )
        .unwrap();
    let before = engine.session_version().unwrap();
    let internal = engine.open().unwrap();
    internal
        .execute_batch(
            "CREATE TRIGGER fail_version_commit AFTER UPDATE ON __open_compute_meta
         WHEN NEW.key = 'session_version' BEGIN INSERT INTO child VALUES (1); END;",
        )
        .unwrap();
    let sql = "CREATE TABLE pending(value); INSERT INTO pending VALUES (42)";
    assert_code(engine.exec(sql, limits()), ErrorCode::D1ResultUnknown);
    assert_code(
        engine.query_batch(&[statement(sql, vec![])], limits()),
        ErrorCode::D1SqlInvalid,
    );
    let migration = D1Migration {
        id: 1,
        name: "0001.sql".into(),
        sha256: Sha256::digest(sql.as_bytes()).into(),
        sql: sql.into(),
    };
    assert_code(
        engine.apply_migrations(std::slice::from_ref(&migration), limits(), 20),
        ErrorCode::D1SqlInvalid,
    );
    assert!(engine.migrations().unwrap().is_empty());
    assert_eq!(engine.session_version().unwrap(), before);
    assert!(
        engine
            .query(&statement("SELECT * FROM child", vec![]), limits())
            .unwrap()
            .rows
            .is_empty()
    );
    assert_code(
        engine.query(&statement("SELECT * FROM pending", vec![]), limits()),
        ErrorCode::D1SqlInvalid,
    );

    // A fully exhausted history clock must also roll back work before the commit phase.
    internal
        .execute_batch("DROP TRIGGER fail_version_commit")
        .unwrap();
    super::super::engine::write_session_version(&internal, u64::MAX).unwrap();
    let ddl = statement("CREATE TABLE pending(value)", vec![]);
    assert_code(engine.query(&ddl, limits()), ErrorCode::D1LimitError);
    assert_code(engine.batch(&[ddl], limits()), ErrorCode::D1LimitError);
    assert_code(
        engine.query_batch(&[statement(sql, vec![])], limits()),
        ErrorCode::D1LimitError,
    );
    assert_code(
        engine.apply_migrations(&[migration], limits(), 21),
        ErrorCode::D1LimitError,
    );
    assert!(engine.migrations().unwrap().is_empty());
    assert_eq!(engine.session_version().unwrap(), u64::MAX);
    assert_code(
        engine.query(&statement("SELECT * FROM pending", vec![]), limits()),
        ErrorCode::D1SqlInvalid,
    );
}

#[test]
fn competing_writer_leaves_d1_write_entry_points_unmodified() {
    let (_temp, engine) = engine();
    engine
        .exec(
            "CREATE TABLE items(value); INSERT INTO items VALUES (1)",
            limits(),
        )
        .unwrap();
    let before = engine.session_version().unwrap();
    let locked = engine.open().unwrap();
    locked
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO items VALUES (2)")
        .unwrap();
    let sql = "CREATE TABLE blocked(value)";
    let ddl = statement(sql, vec![]);
    let migration = D1Migration {
        id: 1,
        name: "0001.sql".into(),
        sha256: Sha256::digest(sql.as_bytes()).into(),
        sql: sql.into(),
    };
    std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query(&ddl, limits()).unwrap_err().code());
        let batch = scope.spawn(|| {
            engine
                .batch(std::slice::from_ref(&ddl), limits())
                .unwrap_err()
                .code()
        });
        let query_batch = scope.spawn(|| {
            engine
                .query_batch(std::slice::from_ref(&ddl), limits())
                .unwrap_err()
                .code()
        });
        let exec = scope.spawn(|| engine.exec(sql, limits()).unwrap_err().code());
        let apply = scope.spawn(|| {
            engine
                .apply_migrations(&[migration], limits(), 20)
                .unwrap_err()
                .code()
        });
        for operation in [query, batch, query_batch, exec] {
            assert_eq!(operation.join().unwrap(), ErrorCode::D1Overloaded);
        }
        assert_eq!(apply.join().unwrap(), ErrorCode::D1DatabaseCorrupt);
    });
    locked.execute_batch("COMMIT").unwrap();
    let rows = engine
        .query(
            &statement("SELECT value FROM items ORDER BY value", vec![]),
            limits(),
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![D1Value::Integer(1)], vec![D1Value::Integer(2)]]);
    assert_eq!(engine.session_version().unwrap(), before);
    assert!(engine.migrations().unwrap().is_empty());
    assert_code(
        engine.query(&statement("SELECT * FROM blocked", vec![]), limits()),
        ErrorCode::D1SqlInvalid,
    );
}

#[test]
fn from_record_reuses_connection_across_query_rollback_quota_and_restore() {
    let temp = tempfile::tempdir().unwrap();
    let live = temp.path().join("live.sqlite");
    let snapshot = temp.path().join("snapshot.sqlite");
    let instance_id = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let quota_bytes = 64 * 1024 * 1024;
    let created = D1Engine::create(&live, instance_id, resource_id, 10, quota_bytes).unwrap();
    drop(created);

    let record = super::super::D1DatabaseRecord {
        resource: crate::resources::ResourceRecord {
            id: resource_id,
            instance_id,
            kind: open_compute_core::BindingKind::D1Database,
            name: "reuse-db".into(),
            state: open_compute_core::ResourceState::Ready,
            availability: open_compute_core::ResourceAvailability::Healthy,
            availability_code: None,
            spec_generation: 1,
            driver_schema_version: super::super::D1_DATABASE_SCHEMA_VERSION,
            created_at_ms: 10,
            updated_at_ms: 10,
            deleted_at_ms: None,
        },
        storage_key: "reuse-db".into(),
        schema_version: super::super::D1_DATABASE_SCHEMA_VERSION,
        quota_bytes,
        last_opened_at_ms: None,
        last_quick_check_ms: None,
        last_backup_at_ms: None,
        restore_backup_id: None,
    };

    let engine = D1Engine::from_record(live.clone(), &record).unwrap();
    assert_eq!(engine.session_version().unwrap(), 0);
    engine
        .exec(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'v1');",
            limits(),
        )
        .unwrap();
    assert_eq!(engine.session_version().unwrap(), 1);
    engine.checkpoint(true).unwrap();
    engine.online_backup(&snapshot).unwrap();

    // Failed write rolls back cleanly without poisoning the reused connection.
    assert_code(
        engine.query(
            &statement("INSERT INTO items VALUES (1, 'dup')", vec![]),
            limits(),
        ),
        ErrorCode::D1SqlInvalid,
    );
    assert_eq!(engine.session_version().unwrap(), 1);

    // Mutate forward so we can verify in-place file replacement drops the old cached fd.
    engine
        .query(
            &statement("INSERT INTO items VALUES (2, 'v2')", vec![]),
            limits(),
        )
        .unwrap();
    assert_eq!(engine.session_version().unwrap(), 2);

    // Quota exhaustion maps cleanly and leaves the connection usable for reads.
    let overflow = D1QueryLimits {
        max_vm_steps: 2_000_000,
        ..limits()
    };
    let blob = vec![b'x'; 1_000_000];
    let mut hit_full = false;
    for index in 10..90 {
        match engine.query(
            &statement(
                "INSERT INTO items VALUES (?1, ?2)",
                vec![D1Value::Integer(index), D1Value::Blob(blob.clone())],
            ),
            overflow,
        ) {
            Ok(_) => {}
            Err(error) if error.code() == ErrorCode::D1DatabaseFull => {
                hit_full = true;
                break;
            }
            Err(error) => panic!("unexpected quota error: {error:?}"),
        }
    }
    assert!(hit_full, "expected D1DatabaseFull at 64 MiB quota");

    let before_restore = engine.session_version().unwrap();
    let restored_version = before_restore + 1;
    engine
        .restore_in_place(&snapshot, &record, 1, restored_version)
        .unwrap();
    assert_eq!(engine.session_version().unwrap(), restored_version);
    let rows = engine
        .query(
            &statement("SELECT id, body FROM items ORDER BY id", vec![]),
            limits(),
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![D1Value::Integer(1), D1Value::Text("v1".into())]]
    );
}
