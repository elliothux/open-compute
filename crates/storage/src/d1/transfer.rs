//! Verified SQL export and atomically fenced import primitives.

use super::engine::{D1_MAX_EXEC_STATEMENTS, bump_session_version, limit_error};
use super::execution::execute_tail_batch;
use super::hardening::{SqlAuthority, install_guard, remove_guard};
use super::{D1Engine, D1QueryLimits};
use open_compute_core::{ErrorCode, PlatformError};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

/// Validated Cloudflare D1 SQL export selection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct D1ExportOptions {
    /// Omit table, index, trigger, view, and user-version schema statements.
    pub no_schema: bool,
    /// Omit table row inserts.
    pub no_data: bool,
    /// Export only these tables; an empty set selects every user table.
    pub tables: BTreeSet<String>,
}

/// Durable result metadata captured before an import commit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct D1ImportResult {
    /// Statements executed from the SQL tail.
    pub num_queries: u64,
    /// SQLite execution wall time in milliseconds.
    pub duration_ms: f64,
    /// Rows returned and consumed by imported statements.
    pub rows_read: u64,
    /// Rows changed by SQLite statements.
    pub rows_written: u64,
    /// Logical database bytes after the imported transaction.
    pub size_after: u64,
}

impl D1Engine {
    /// Render an arbitrary verified offline SQLite file (e.g. a legacy D1 snapshot or backup)
    /// as bounded SQL compatible with `workerd` D1 Durable Objects (omitting `__open_compute_*`,
    /// `refinery_schema_history`, and `PRAGMA user_version`).
    pub fn export_sqlite_to_sql(
        sqlite_path: &Path,
        options: &D1ExportOptions,
        max_bytes: usize,
    ) -> Result<Vec<u8>, PlatformError> {
        if options.no_schema && options.no_data {
            return Err(sql_error());
        }
        crate::fs::validate_owned_file(sqlite_path).map_err(|_| transfer_error())?;
        let open_path = crate::control_db::canonical_database_path(sqlite_path)
            .map_err(|_| transfer_error())?;
        let connection = Connection::open_with_flags(
            open_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| transfer_error())?;
        connection
            .pragma_update(None, "trusted_schema", "OFF")
            .map_err(|_| transfer_error())?;
        let check: String = connection
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(|_| transfer_error())?;
        if check != "ok" {
            return Err(PlatformError::new(
                ErrorCode::D1DatabaseCorrupt,
                "D1 SQLite file failed integrity validation before SQL export",
            ));
        }
        export_connection_to_sql(&connection, options, max_bytes)
    }

    /// Apply SQL atomically, persisting external ingest evidence before commit.
    pub fn import_sql<F>(
        &self,
        sql: &str,
        limits: D1QueryLimits,
        before_commit: F,
    ) -> Result<D1ImportResult, PlatformError>
    where
        F: FnOnce(D1ImportResult) -> Result<(), PlatformError>,
    {
        if sql.trim().is_empty() || sql.len() > super::D1_MAX_TRANSFER_SQL_BYTES {
            return Err(sql_error());
        }
        self.with_connection(|connection| {
            let started = Instant::now();
            let changes_before = connection.total_changes();
            connection
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(|_| transfer_error())?;
            if connection
                .execute_batch("PRAGMA defer_foreign_keys = ON")
                .is_err()
            {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(transfer_error());
            }
            let control = install_guard(connection, limits, SqlAuthority::Migration);
            let execution = execute_tail_batch(connection, sql, D1_MAX_EXEC_STATEMENTS, &control);
            remove_guard(connection);
            let (count, rows_read) = match execution {
                Ok((count, _, rows_read)) if count != 0 => (count, rows_read),
                Ok(_) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(sql_error());
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            };
            let result = D1ImportResult {
                num_queries: u64::try_from(count).map_err(|_| limit_error())?,
                duration_ms: started.elapsed().as_secs_f64() * 1000.0,
                rows_read,
                rows_written: connection.total_changes().saturating_sub(changes_before),
                size_after: super::execution::logical_size(connection)?,
            };
            if let Err(error) = before_commit(result) {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(error);
            }
            if let Err(error) = bump_session_version(connection) {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(error);
            }
            if connection.execute_batch("COMMIT").is_err() {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(PlatformError::new(
                    ErrorCode::D1ResultUnknown,
                    "D1 import commit result is unknown",
                ));
            }
            Ok(result)
        })
    }
}

fn export_connection_to_sql(
    connection: &Connection,
    options: &D1ExportOptions,
    max_bytes: usize,
) -> Result<Vec<u8>, PlatformError> {
    let shadow_tables = shadow_tables(connection)?;
    let mut schema = connection
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema
             WHERE sql IS NOT NULL
               AND substr(name, 1, 7) != 'sqlite_'
               AND substr(name, 1, 4) != '_cf_'
               AND name != '__open_compute_meta'
               AND name != 'refinery_schema_history'
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'view' THEN 1
                      WHEN 'index' THEN 2 ELSE 3 END, name",
        )
        .map_err(|_| transfer_error())?;
    let objects = schema
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| transfer_error())?
        .map(|row| row.map_err(|_| transfer_error()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(_, name, table, _)| {
            !shadow_tables.contains(name)
                && (options.tables.is_empty() || options.tables.contains(table))
        })
        .collect::<Vec<_>>();
    drop(schema);

    if !options.tables.is_empty() {
        let selected = objects
            .iter()
            .filter(|(kind, _, _, _)| kind == "table")
            .map(|(_, name, _, _)| name)
            .collect::<BTreeSet<_>>();
        if options.tables.iter().any(|table| !selected.contains(table)) {
            return Err(sql_error());
        }
    }

    let mut output = String::new();
    if !options.no_schema {
        for (_, name, _, sql) in objects.iter().filter(|(kind, _, _, _)| kind == "table") {
            let emitted = if name == "__open_compute_migrations" {
                ensure_create_table_if_not_exists(sql)
            } else {
                sql.clone()
            };
            append_sql(&mut output, &emitted, max_bytes)?;
        }
    }
    if !options.no_data {
        let exported_tables: Vec<&str> = objects
            .iter()
            .filter(|(kind, _, _, _)| kind == "table")
            .map(|(_, table, _, _)| table.as_str())
            .collect();
        for table in &exported_tables {
            append_table_rows(connection, table, &mut output, max_bytes)?;
        }
        append_sqlite_sequence(
            connection,
            &exported_tables,
            options,
            &mut output,
            max_bytes,
        )?;
    }
    if !options.no_schema {
        for (_, _, _, sql) in objects.iter().filter(|(kind, _, _, _)| kind != "table") {
            append_sql(&mut output, sql, max_bytes)?;
        }
    }
    if output.is_empty() {
        output.push_str("SELECT 1;\n");
    }
    Ok(output.into_bytes())
}

fn shadow_tables(connection: &Connection) -> Result<BTreeSet<String>, PlatformError> {
    let mut statement = connection
        .prepare("PRAGMA table_list")
        .map_err(|_| transfer_error())?;
    statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })
        .map_err(|_| transfer_error())?
        .filter_map(|row| match row {
            Ok((name, kind)) if kind == "shadow" => Some(Ok(name)),
            Ok(_) => None,
            Err(_) => Some(Err(transfer_error())),
        })
        .collect()
}

fn append_table_rows(
    connection: &Connection,
    table: &str,
    output: &mut String,
    max_bytes: usize,
) -> Result<(), PlatformError> {
    let identifier = quote_identifier(table);
    let mut columns_stmt = connection
        .prepare(&format!("PRAGMA table_xinfo({identifier})"))
        .map_err(|_| transfer_error())?;
    let columns = columns_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(|_| transfer_error())?
        .filter_map(|row| match row {
            Ok((name, col_type, pk, 0)) => Some(Ok((name, col_type, pk))),
            Ok(_) => None,
            Err(_) => Some(Err(transfer_error())),
        })
        .collect::<Result<Vec<_>, _>>()?;
    drop(columns_stmt);
    if columns.is_empty() {
        return Ok(());
    }
    let rowid_alias = select_implicit_rowid_alias(connection, table, &identifier, &columns);
    let mut quoted_columns = Vec::with_capacity(columns.len() + usize::from(rowid_alias.is_some()));
    if let Some(alias) = rowid_alias {
        quoted_columns.push(alias.to_owned());
    }
    quoted_columns.extend(columns.iter().map(|(name, _, _)| quote_identifier(name)));
    let mut rows = connection
        .prepare(&format!(
            "SELECT {} FROM {identifier}",
            quoted_columns.join(",")
        ))
        .map_err(|_| transfer_error())?;
    let mut rows = rows.query([]).map_err(|_| transfer_error())?;
    let total_cols = quoted_columns.len();
    while let Some(row) = rows.next().map_err(|_| transfer_error())? {
        let mut values = Vec::with_capacity(total_cols);
        for index in 0..total_cols {
            values.push(sql_literal(
                row.get_ref(index).map_err(|_| transfer_error())?,
            ));
        }
        append_sql(
            output,
            &format!(
                "INSERT INTO {identifier} ({}) VALUES ({})",
                quoted_columns.join(","),
                values.join(",")
            ),
            max_bytes,
        )?;
    }
    Ok(())
}

fn select_implicit_rowid_alias(
    connection: &Connection,
    table: &str,
    quoted_table: &str,
    columns: &[(String, String, i64)],
) -> Option<&'static str> {
    let pk_cols: Vec<&(String, String, i64)> =
        columns.iter().filter(|(_, _, pk)| *pk > 0).collect();
    if pk_cols.len() == 1 && pk_cols[0].1.eq_ignore_ascii_case("INTEGER") {
        let ddl: Option<String> = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        let is_desc_pk = ddl.as_deref().is_some_and(|sql| {
            let upper = sql.to_ascii_uppercase();
            upper.contains("PRIMARY KEY DESC")
        });
        if !is_desc_pk {
            return None;
        }
    }
    for candidate in ["_rowid_", "rowid", "oid"] {
        if columns
            .iter()
            .any(|(name, _, _)| name.eq_ignore_ascii_case(candidate))
        {
            continue;
        }
        if connection
            .prepare(&format!("SELECT {candidate} FROM {quoted_table} LIMIT 0"))
            .is_ok()
        {
            return Some(candidate);
        }
    }
    None
}

fn append_sqlite_sequence(
    connection: &Connection,
    exported_tables: &[&str],
    options: &D1ExportOptions,
    output: &mut String,
    max_bytes: usize,
) -> Result<(), PlatformError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'sqlite_sequence')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| transfer_error())?;
    if !exists {
        return Ok(());
    }
    let selected: BTreeSet<&str> = exported_tables.iter().copied().collect();
    let mut stmt = connection
        .prepare("SELECT name, seq FROM sqlite_sequence ORDER BY rowid")
        .map_err(|_| transfer_error())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|_| transfer_error())?;
    for row in rows {
        let (name, seq) = row.map_err(|_| transfer_error())?;
        if name.starts_with("__open_compute_")
            || name == "refinery_schema_history"
            || (!options.tables.is_empty() && !selected.contains(name.as_str()))
        {
            continue;
        }
        let name_lit = format!("CAST(X'{}' AS TEXT)", hex::encode(name.as_bytes()));
        append_sql(
            output,
            &format!("DELETE FROM sqlite_sequence WHERE name = {name_lit}"),
            max_bytes,
        )?;
        append_sql(
            output,
            &format!("INSERT INTO sqlite_sequence (name, seq) VALUES ({name_lit}, {seq})"),
            max_bytes,
        )?;
    }
    Ok(())
}

fn sql_literal(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_owned(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) if value.is_infinite() && value.is_sign_positive() => {
            "9.0e999".to_owned()
        }
        ValueRef::Real(value) if value.is_infinite() => "-9.0e999".to_owned(),
        ValueRef::Real(value) if value.is_nan() => "NULL".to_owned(),
        ValueRef::Real(value) => format!("{value:.17e}"),
        ValueRef::Text(value) => format!("CAST(X'{}' AS TEXT)", hex::encode(value)),
        ValueRef::Blob(value) => format!("X'{}'", hex::encode(value)),
    }
}

fn ensure_create_table_if_not_exists(sql: &str) -> String {
    let trimmed = sql.trim_start();
    let prefix = "CREATE TABLE ";
    let if_not_exists = "CREATE TABLE IF NOT EXISTS ";
    if trimmed.len() >= if_not_exists.len()
        && trimmed[..if_not_exists.len()].eq_ignore_ascii_case(if_not_exists)
    {
        return sql.to_owned();
    }
    if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
        let leading = &sql[..sql.len() - trimmed.len()];
        return format!("{leading}{if_not_exists}{}", &trimmed[prefix.len()..]);
    }
    sql.to_owned()
}

fn append_sql(output: &mut String, sql: &str, max_bytes: usize) -> Result<(), PlatformError> {
    let additional = sql.len().checked_add(2).ok_or_else(limit_error)?;
    if output
        .len()
        .checked_add(additional)
        .is_none_or(|size| size > max_bytes)
    {
        return Err(limit_error());
    }
    writeln!(output, "{};", sql.trim_end_matches(';')).map_err(|_| transfer_error())
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn sql_error() -> PlatformError {
    PlatformError::new(ErrorCode::D1SqlInvalid, "D1 import SQL is invalid")
}

fn transfer_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1DatabaseCorrupt,
        "D1 SQL transfer could not be verified",
    )
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
