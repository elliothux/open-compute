//! Refinery-backed migration execution shared by platform-owned SQLite databases.

use open_compute_core::{ErrorCode, PlatformError};
use refinery::{Runner, Target};
use rusqlite::{Connection, OptionalExtension as _};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) const HISTORY_TABLE: &str = "refinery_schema_history";
type SchemaObject = (String, String, String, Option<String>);
type ExpectedSchemaCache = Mutex<HashMap<(DatabaseKind, i64), Vec<SchemaObject>>>;

static EXPECTED_SCHEMA_CACHE: OnceLock<ExpectedSchemaCache> = OnceLock::new();

mod control {
    refinery::embed_migrations!("refinery-migrations/control");
}

mod scheduler {
    refinery::embed_migrations!("refinery-migrations/scheduler");
}

mod observability {
    refinery::embed_migrations!("refinery-migrations/observability");
}

mod kv {
    refinery::embed_migrations!("refinery-migrations/kv");
}

mod d1 {
    refinery::embed_migrations!("refinery-migrations/d1");
}

mod vectorize {
    refinery::embed_migrations!("refinery-migrations/vectorize");
}

mod ai_search {
    refinery::embed_migrations!("refinery-migrations/ai_search");
}

/// One independently versioned physical database type.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum DatabaseKind {
    Control,
    Scheduler,
    Observability,
    Kv,
    D1,
    Vectorize,
    AiSearch,
}

/// Detailed classification of a Refinery schema or history check failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SchemaCheckFailure {
    /// Non-empty database lacks `refinery_schema_history`.
    MissingHistory,
    /// Non-empty database has an empty `refinery_schema_history`.
    EmptyHistory,
    /// Recorded migration version exceeds this binary's embedded head.
    SchemaTooNew { on_disk: i64, binary_head: i64 },
    /// Recorded version sequence, name, checksum, or timestamp diverges from published SQL.
    HistoryMismatch {
        version: Option<i64>,
        binary_head: i64,
    },
    /// On-disk DDL diverges from the embedded schema materialized at `version`.
    SchemaDrift { version: i64 },
    /// SQLite query or in-memory verifier failed.
    QueryFailed,
}

impl SchemaCheckFailure {
    pub(crate) fn into_platform_error(self) -> PlatformError {
        match self {
            Self::SchemaTooNew { .. } => PlatformError::new(
                ErrorCode::SchemaTooNew,
                "SQLite migration history is newer than this binary",
            ),
            Self::SchemaDrift { .. } => migration_failed_at(
                "SQLite schema does not exactly match its embedded migration head",
            ),
            Self::MissingHistory
            | Self::EmptyHistory
            | Self::HistoryMismatch { .. }
            | Self::QueryFailed => migration_failed(),
        }
    }
}

/// Run the embedded lineage; databases without verified history must be empty.
pub(crate) fn migrate(
    connection: &mut Connection,
    kind: DatabaseKind,
) -> Result<(), PlatformError> {
    let runner = runner(kind);
    let history_exists = table_exists(connection, HISTORY_TABLE)?;
    let allow_empty = !has_application_schema_excluding_history(connection)?;
    let applied = inspect_history_detailed(connection, kind, allow_empty)
        .map_err(SchemaCheckFailure::into_platform_error)?;
    if applied > 0 {
        verify_schema_matches_version_detailed(connection, kind, applied)
            .map_err(SchemaCheckFailure::into_platform_error)?;
    } else if history_exists {
        // Refinery creates its history table before it starts the first migration
        // transaction. A crash at that boundary is a clean empty database, provided the
        // table definition is exactly the one this runner would create.
        verify_schema_matches_version_detailed(connection, kind, 0)
            .map_err(SchemaCheckFailure::into_platform_error)?;
    }
    let current = current_version_from_runner(&runner)?;
    if applied < current {
        runner
            .run(connection)
            .map_err(|_| migration_failed_at("Refinery rejected SQLite migration history"))?;
        let migrated = inspect_history_detailed(connection, kind, false)
            .map_err(SchemaCheckFailure::into_platform_error)?;
        if migrated != current {
            return Err(migration_failed());
        }
        verify_schema_matches_version_detailed(connection, kind, current)
            .map_err(SchemaCheckFailure::into_platform_error)?;
    }
    Ok(())
}

/// Validate an existing database's complete Refinery history without applying migrations.
pub(crate) fn inspect(
    connection: &mut Connection,
    kind: DatabaseKind,
) -> Result<i64, PlatformError> {
    let applied = inspect_history_detailed(connection, kind, false)
        .map_err(SchemaCheckFailure::into_platform_error)?;
    verify_schema_matches_version_detailed(connection, kind, applied)
        .map_err(SchemaCheckFailure::into_platform_error)?;
    Ok(applied)
}

/// Inspect Refinery history and classify mismatches without mutating the database.
pub(crate) fn inspect_history_detailed(
    connection: &Connection,
    kind: DatabaseKind,
    allow_empty: bool,
) -> Result<i64, SchemaCheckFailure> {
    let runner = runner(kind);
    verify_history_detailed(connection, &runner, allow_empty)
}

/// Sorted list of embedded migration versions strictly greater than `applied`.
pub(crate) fn pending_versions(kind: DatabaseKind, applied: i64) -> Vec<i64> {
    let mut versions: Vec<i64> = runner(kind)
        .get_migrations()
        .iter()
        .map(|migration| i64::from(migration.version()))
        .filter(|version| *version > applied)
        .collect();
    versions.sort_unstable();
    versions.dedup();
    versions
}

/// Apply embedded migrations up to `target_version` on a snapshot connection.
pub(crate) fn apply_to_version(
    connection: &mut Connection,
    kind: DatabaseKind,
    target_version: i64,
) -> Result<(), PlatformError> {
    let version = i32::try_from(target_version).map_err(|_| migration_failed())?;
    runner(kind)
        .set_target(Target::Version(version))
        .run(connection)
        .map_err(|_| migration_failed_at("Refinery rejected SQLite migration step"))?;
    Ok(())
}

/// Embedded head for one database lineage.
pub(crate) fn current_version(kind: DatabaseKind) -> i64 {
    runner(kind)
        .get_migrations()
        .iter()
        .map(|migration| i64::from(migration.version()))
        .max()
        .unwrap_or(0)
}

fn runner(kind: DatabaseKind) -> Runner {
    let runner = match kind {
        DatabaseKind::Control => control::migrations::runner(),
        DatabaseKind::Scheduler => scheduler::migrations::runner(),
        DatabaseKind::Observability => observability::migrations::runner(),
        DatabaseKind::Kv => kv::migrations::runner(),
        DatabaseKind::D1 => d1::migrations::runner(),
        DatabaseKind::Vectorize => vectorize::migrations::runner(),
        DatabaseKind::AiSearch => ai_search::migrations::runner(),
    };
    // SQLite must commit migration SQL and its history together, including on SIGKILL.
    runner.set_grouped(true)
}

#[cfg(test)]
pub(crate) fn migrate_to_for_test(connection: &mut Connection, kind: DatabaseKind, version: i32) {
    runner(kind)
        .set_target(Target::Version(version))
        .run(connection)
        .unwrap();
}

pub(crate) fn verify_schema_matches_version_detailed(
    actual: &Connection,
    kind: DatabaseKind,
    version: i64,
) -> Result<(), SchemaCheckFailure> {
    let expected = expected_schema_signature(kind, version)?;
    let actual = schema_signature(actual, kind).map_err(|_| SchemaCheckFailure::QueryFailed)?;
    if actual == expected {
        Ok(())
    } else {
        Err(SchemaCheckFailure::SchemaDrift { version })
    }
}

fn expected_schema_signature(
    kind: DatabaseKind,
    version: i64,
) -> Result<Vec<SchemaObject>, SchemaCheckFailure> {
    let cache = EXPECTED_SCHEMA_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(&(kind, version))
    {
        return Ok(cached.clone());
    }
    let version_i32 = i32::try_from(version).map_err(|_| SchemaCheckFailure::QueryFailed)?;
    let mut expected = Connection::open_in_memory().map_err(|_| SchemaCheckFailure::QueryFailed)?;
    runner(kind)
        .set_target(Target::Version(version_i32))
        .run(&mut expected)
        .map_err(|_| SchemaCheckFailure::QueryFailed)?;
    let signature =
        schema_signature(&expected, kind).map_err(|_| SchemaCheckFailure::QueryFailed)?;
    if let Ok(mut guard) = cache.lock() {
        guard.insert((kind, version), signature.clone());
    }
    Ok(signature)
}

fn schema_signature(
    connection: &Connection,
    kind: DatabaseKind,
) -> Result<Vec<SchemaObject>, PlatformError> {
    let mut statement = connection
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master
             WHERE type IN ('table','index','view','trigger')
               AND name NOT LIKE 'sqlite_%'
             ORDER BY type, name",
        )
        .map_err(|_| migration_failed())?;
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|_| migration_failed())?
        .filter_map(|row| match row {
            Ok((object_type, name, table, sql))
                if kind != DatabaseKind::D1
                    || name == HISTORY_TABLE
                    || name.starts_with("__open_compute_")
                    || table.starts_with("__open_compute_") =>
            {
                Some(Ok((
                    object_type,
                    name,
                    table,
                    sql.map(|value| normalize_sql(&value)),
                )))
            }
            Ok(_) => None,
            Err(_) => Some(Err(migration_failed())),
        })
        .collect()
}

fn normalize_sql(sql: &str) -> String {
    let mut normalized = String::with_capacity(sql.len());
    let mut quote = None;
    let mut characters = sql.chars().peekable();
    while let Some(character) = characters.next() {
        if quote.is_none() && character == '/' && characters.peek() == Some(&'*') {
            let _ = characters.next();
            while let Some(comment) = characters.next() {
                if comment == '*' && characters.peek() == Some(&'/') {
                    let _ = characters.next();
                    break;
                }
            }
            continue;
        }
        if matches!(character, '\'' | '"') {
            if quote == Some(character) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(character);
            }
            normalized.push(character);
        } else if quote.is_some() || !character.is_whitespace() {
            normalized.push(character);
        }
    }
    normalized
}

fn verify_history_detailed(
    connection: &Connection,
    runner: &Runner,
    allow_empty: bool,
) -> Result<i64, SchemaCheckFailure> {
    let current =
        current_version_from_runner(runner).map_err(|_| SchemaCheckFailure::QueryFailed)?;
    if !table_exists(connection, HISTORY_TABLE).map_err(|_| SchemaCheckFailure::QueryFailed)? {
        return if allow_empty {
            Ok(0)
        } else {
            Err(SchemaCheckFailure::MissingHistory)
        };
    }
    let mut statement = connection
        .prepare(
            "SELECT version, name, applied_on, checksum
             FROM refinery_schema_history ORDER BY version",
        )
        .map_err(|_| SchemaCheckFailure::QueryFailed)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| SchemaCheckFailure::QueryFailed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| SchemaCheckFailure::QueryFailed)?;
    if rows.is_empty() {
        return if allow_empty {
            Ok(0)
        } else {
            Err(SchemaCheckFailure::EmptyHistory)
        };
    }
    for (index, (version, name, applied_on, checksum)) in rows.iter().enumerate() {
        if *version > current {
            return Err(SchemaCheckFailure::SchemaTooNew {
                on_disk: *version,
                binary_head: current,
            });
        }
        let expected = runner
            .get_migrations()
            .iter()
            .find(|migration| i64::from(migration.version()) == *version)
            .ok_or(SchemaCheckFailure::HistoryMismatch {
                version: Some(*version),
                binary_head: current,
            })?;
        let expected_index =
            i64::try_from(index + 1).map_err(|_| SchemaCheckFailure::QueryFailed)?;
        if *version != expected_index
            || *version != i64::from(expected.version())
            || name != expected.name()
            || checksum.parse::<u64>().ok() != Some(expected.checksum())
            || OffsetDateTime::parse(applied_on, &Rfc3339).is_err()
        {
            return Err(SchemaCheckFailure::HistoryMismatch {
                version: Some(*version),
                binary_head: current,
            });
        }
    }
    rows.last()
        .map(|(version, _, _, _)| *version)
        .ok_or(SchemaCheckFailure::EmptyHistory)
}

fn current_version_from_runner(runner: &Runner) -> Result<i64, PlatformError> {
    runner
        .get_migrations()
        .iter()
        .map(|migration| i64::from(migration.version()))
        .max()
        .ok_or_else(migration_failed)
}

pub(crate) fn table_exists(connection: &Connection, table: &str) -> Result<bool, PlatformError> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(|_| migration_failed())
}

pub(crate) fn has_application_schema_excluding_history(
    connection: &Connection,
) -> Result<bool, PlatformError> {
    connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM sqlite_master
               WHERE type IN ('table','view','trigger')
                 AND name NOT LIKE 'sqlite_%' AND name != ?1
             )",
            [HISTORY_TABLE],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())
}

fn migration_failed() -> PlatformError {
    migration_failed_at("history or schema does not match this binary")
}

fn migration_failed_at(reason: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::MigrationFailed, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use refinery::Migration;

    #[test]
    fn migration_history_is_verified_by_version_not_discovery_order() {
        let v1 = Migration::unapplied("V1__init", "CREATE TABLE item(id INTEGER);").unwrap();
        let v2 =
            Migration::unapplied("V2__extend", "ALTER TABLE item ADD COLUMN name TEXT;").unwrap();
        let runner = Runner::new(&[v2, v1]);
        let mut connection = Connection::open_in_memory().unwrap();

        runner.run(&mut connection).unwrap();

        assert_eq!(current_version_from_runner(&runner).unwrap(), 2);
        assert_eq!(
            verify_history_detailed(&connection, &runner, false).unwrap(),
            2
        );
    }
}
