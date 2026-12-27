//! Tail-parser SQL execution helpers retained for offline D1 backup staging and legacy fixtures.

use super::engine::{
    D1_MAX_EXEC_STATEMENTS, D1_MAX_SQL_BYTES, D1Engine, D1ExecResult, D1QueryLimits,
    bump_session_version, limit_error,
};
use super::hardening::{
    ExecutionControl, SqlAuthority, install_guard, map_sqlite_error, reinstall_guard, remove_guard,
};
use fallible_iterator::FallibleIterator as _;
use open_compute_core::{ErrorCode, PlatformError};
use rusqlite::{Batch, Connection};
use std::sync::Arc;
use std::time::Instant;

impl D1Engine {
    /// Execute all statements in one bounded SQL input using SQLite's parser tail pointer.
    pub fn exec(&self, sql: &str, limits: D1QueryLimits) -> Result<D1ExecResult, PlatformError> {
        if sql.trim().is_empty() || sql.len() > D1_MAX_SQL_BYTES {
            return Err(sql_invalid());
        }
        self.with_connection(|connection| {
            let started = Instant::now();
            let control = install_guard(connection, limits, SqlAuthority::Tenant);
            let result =
                execute_tail_batch_versioned(connection, sql, D1_MAX_EXEC_STATEMENTS, &control);
            remove_guard(connection);
            let count = result?;
            if count == 0 {
                return Err(sql_invalid());
            }
            Ok(D1ExecResult {
                count: u32::try_from(count).map_err(|_| limit_error())?,
                duration: started.elapsed().as_secs_f64() * 1000.0,
            })
        })
    }
}

pub(super) fn execute_tail_batch(
    connection: &Connection,
    sql: &str,
    maximum: usize,
    control: &ExecutionControl,
) -> Result<(usize, bool, u64), PlatformError> {
    let mut batch = Batch::new(connection, sql);
    let mut count = 0_usize;
    let mut any_write = false;
    let mut rows_read = 0_u64;
    while let Some(mut statement) = control.prepare(|| batch.next())? {
        count = count.checked_add(1).ok_or_else(limit_error)?;
        if count > maximum {
            return Err(limit_error());
        }
        if statement.parameter_count() != 0 {
            return Err(parameter_mismatch());
        }
        let write = !statement.readonly();
        any_write |= write;
        let mut rows = statement.raw_query();
        while rows
            .next()
            .map_err(|error| map_sqlite_error(&error, control))?
            .is_some()
        {
            rows_read = rows_read.checked_add(1).ok_or_else(limit_error)?;
        }
    }
    Ok((count, any_write, rows_read))
}

fn execute_tail_batch_versioned(
    connection: &Connection,
    sql: &str,
    maximum: usize,
    control: &Arc<ExecutionControl>,
) -> Result<usize, PlatformError> {
    let mut batch = Batch::new(connection, sql);
    let mut count = 0_usize;
    let mut version_persisted = false;
    while let Some(mut statement) = control.prepare(|| batch.next())? {
        count = count.checked_add(1).ok_or_else(limit_error)?;
        if count > maximum {
            return Err(limit_error());
        }
        if statement.parameter_count() != 0 {
            return Err(parameter_mismatch());
        }
        if !statement.readonly() && !version_persisted {
            remove_guard(connection);
            if let Err(error) = connection.execute_batch("BEGIN IMMEDIATE") {
                return Err(map_sqlite_error(&error, control));
            }
            if let Err(error) = bump_session_version(connection) {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(error);
            }
            if connection.execute_batch("COMMIT").is_err() {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(result_unknown());
            }
            version_persisted = true;
            reinstall_guard(connection, SqlAuthority::Tenant, control);
        }
        let mut rows = statement.raw_query();
        while rows
            .next()
            .map_err(|error| map_sqlite_error(&error, control))?
            .is_some()
        {}
    }
    Ok(count)
}

fn result_unknown() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1ResultUnknown,
        "D1 exec history version durability is unknown",
    )
}

pub(super) fn logical_size(connection: &Connection) -> Result<u64, PlatformError> {
    let pages: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(|_| internal_corrupt())?;
    let page_size: i64 = connection
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(|_| internal_corrupt())?;
    u64::try_from(pages)
        .ok()
        .and_then(|pages| {
            u64::try_from(page_size)
                .ok()
                .and_then(|size| pages.checked_mul(size))
        })
        .ok_or_else(limit_error)
}

fn sql_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1SqlInvalid,
        "D1 SQL must contain one or more bounded statements",
    )
}

fn parameter_mismatch() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1ParameterMismatch,
        "D1 bound parameter count does not match the statement",
    )
}

fn internal_corrupt() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1DatabaseCorrupt,
        "D1 internal database state is unavailable",
    )
}
