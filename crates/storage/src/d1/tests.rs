use super::engine::{map_internal_error, map_open_error};
use super::*;
use open_compute_core::{D1Config, ErrorCode, InstanceId, ResourceId};

fn limits() -> D1QueryLimits {
    D1QueryLimits::query(&D1Config::default()).unwrap()
}

#[test]
fn engine_rejects_invalid_creation_and_maps_sqlite_failures_stably() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(
        D1Engine::create(
            &temp.path().join("too-small.sqlite"),
            InstanceId::generate(),
            ResourceId::generate(),
            0,
            1024,
        )
        .unwrap_err()
        .code(),
        ErrorCode::D1IdentityMismatch
    );

    for (sqlite_code, expected) in [
        (rusqlite::ffi::SQLITE_CORRUPT, ErrorCode::D1DatabaseCorrupt),
        (rusqlite::ffi::SQLITE_NOTADB, ErrorCode::D1DatabaseCorrupt),
        (rusqlite::ffi::SQLITE_FULL, ErrorCode::D1DatabaseFull),
        (rusqlite::ffi::SQLITE_BUSY, ErrorCode::D1Overloaded),
        (rusqlite::ffi::SQLITE_LOCKED, ErrorCode::D1Overloaded),
        (
            rusqlite::ffi::SQLITE_CANTOPEN,
            ErrorCode::ResourceUnavailable,
        ),
    ] {
        let error = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(sqlite_code), None);
        assert_eq!(map_open_error(&error).code(), expected);
    }
    assert_eq!(
        map_internal_error(rusqlite::Error::InvalidQuery).code(),
        ErrorCode::D1DatabaseCorrupt
    );
}

#[test]
fn exec_persists_no_write_when_the_history_bump_fails() {
    let temp = tempfile::tempdir().unwrap();
    let engine = D1Engine::create(
        &temp.path().join("data.sqlite"),
        InstanceId::generate(),
        ResourceId::generate(),
        1_700_000_000_000,
        64 * 1024 * 1024,
    )
    .unwrap();
    let connection = engine.open().unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_session_bump
             BEFORE UPDATE ON __open_compute_meta
             WHEN old.key = 'session_version'
             BEGIN
               SELECT RAISE(ABORT, 'injected bump failure');
             END;",
        )
        .unwrap();
    drop(connection);

    assert!(
        engine
            .exec("CREATE TABLE must_not_exist(value TEXT)", limits())
            .is_err()
    );
    let connection = engine.open().unwrap();
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'must_not_exist'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}
