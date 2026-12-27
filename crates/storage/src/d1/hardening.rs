//! Per-connection SQLite hardening and scoped tenant execution guards.

use super::engine::{
    D1_MAX_BOUND_PARAMS, D1_MAX_COLUMNS, D1_MAX_SQL_BYTES, D1_MAX_VALUE_OR_ROW_BYTES,
    D1QueryLimits, corrupt_error, limit_error, map_open_error,
};
use open_compute_core::{ErrorCode, PlatformError};
use rusqlite::backup::StepResult;
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Legacy runtime `SQLITE_LIMIT_COMPOUND_SELECT` kept until D1 cuts over to `workerd`.
pub const D1_LEGACY_COMPOUND_SELECT_LIMIT: i32 = 100;
/// Target `workerd` `D1Database` Durable Object `SQLITE_LIMIT_COMPOUND_SELECT`.
pub const D1_TARGET_COMPOUND_SELECT_LIMIT: i32 = 5;

const PREFLIGHT_BACKUP_PAGES_PER_STEP: i32 = 256;
const PREFLIGHT_BACKUP_RETRY_SLEEP: Duration = Duration::from_millis(5);
const PREFLIGHT_BACKUP_TIMEOUT: Duration = Duration::from_secs(30);

const INTERRUPT_NONE: u8 = 0;
const INTERRUPT_TIMEOUT: u8 = 1;
const INTERRUPT_VM_LIMIT: u8 = 2;
const INTERRUPT_AUTHORIZER: u8 = 3;

/// One schema object (`view` or `trigger`) exceeding `D1_TARGET_COMPOUND_SELECT_LIMIT`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct D1CompoundSelectOffender {
    /// SQLite schema object type (`"view"` or `"trigger"`).
    pub object_type: String,
    /// Unquoted schema object name from `sqlite_schema`.
    pub name: String,
}

/// Read-only compatibility report for `workerd`'s `SQLITE_LIMIT_COMPOUND_SELECT = 5` ceiling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct D1CompoundSelectReport {
    /// Views and triggers that fail to compile at `SQLITE_LIMIT_COMPOUND_SELECT = 5`.
    pub offenders: Vec<D1CompoundSelectOffender>,
}

impl D1CompoundSelectReport {
    /// True when every `view` and `trigger` compiles within `D1_TARGET_COMPOUND_SELECT_LIMIT`.
    #[must_use]
    pub fn is_compatible(&self) -> bool {
        self.offenders.is_empty()
    }
}

/// SQL authority mode installed only around untrusted compilation/execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SqlAuthority {
    Tenant,
    Migration,
}

/// Shared reason state used to map SQLite's generic interrupt code.
#[derive(Debug)]
pub(crate) struct ExecutionControl {
    // SQLite reports the temp catalog accesses separately from the ALTER that authorized them.
    altering_table: AtomicBool,
    reason: AtomicU8,
    vm_steps: AtomicU64,
    deadline: Instant,
    max_vm_steps: u64,
}

impl ExecutionControl {
    fn new(limits: D1QueryLimits) -> Self {
        Self {
            altering_table: AtomicBool::new(false),
            reason: AtomicU8::new(INTERRUPT_NONE),
            vm_steps: AtomicU64::new(0),
            deadline: Instant::now()
                .checked_add(limits.timeout)
                .unwrap_or_else(Instant::now),
            max_vm_steps: limits.max_vm_steps,
        }
    }

    /// Reset statement-local ALTER authorization while preserving the operation budget.
    pub(super) fn prepare<T>(
        &self,
        compile: impl FnOnce() -> rusqlite::Result<T>,
    ) -> Result<T, PlatformError> {
        self.altering_table.store(false, Ordering::Relaxed);
        compile().map_err(|error| map_sqlite_error(&error, self))
    }

    fn mark(&self, reason: u8) {
        let _ = self.reason.compare_exchange(
            INTERRUPT_NONE,
            reason,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn reason(&self) -> u8 {
        self.reason.load(Ordering::Acquire)
    }
}

/// Apply connection-persistent P0.6 hardening before any tenant statement.
pub(crate) fn configure_connection(
    connection: &Connection,
    quota_bytes: u64,
) -> Result<(), PlatformError> {
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA trusted_schema = OFF;
             PRAGMA recursive_triggers = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;
             PRAGMA wal_autocheckpoint = 1000;
             PRAGMA mmap_size = 0;",
        )
        .map_err(|error| map_open_error(&error))?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| unavailable())?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .map_err(|_| unavailable())?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)
        .map_err(|_| unavailable())?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
        .map_err(|_| unavailable())?;
    set_runtime_limits(connection)?;
    let page_size: i64 = connection
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(|error| map_open_error(&error))?;
    let page_size = u64::try_from(page_size).map_err(|_| unavailable())?;
    if page_size == 0 {
        return Err(unavailable());
    }
    let pages = quota_bytes
        .checked_add(page_size - 1)
        .and_then(|value| value.checked_div(page_size))
        .ok_or_else(limit_error)?;
    let pages = i64::try_from(pages).map_err(|_| limit_error())?;
    connection
        .pragma_update(None, "max_page_count", pages)
        .map_err(|error| map_open_error(&error))?;
    Ok(())
}

fn set_runtime_limits(connection: &Connection) -> Result<(), PlatformError> {
    for (limit, value) in [
        (Limit::SQLITE_LIMIT_LENGTH, D1_MAX_VALUE_OR_ROW_BYTES),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, D1_MAX_SQL_BYTES),
        (Limit::SQLITE_LIMIT_COLUMN, D1_MAX_COLUMNS),
        (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, D1_MAX_BOUND_PARAMS),
        (Limit::SQLITE_LIMIT_FUNCTION_ARG, 127),
        (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 50),
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (
            Limit::SQLITE_LIMIT_COMPOUND_SELECT,
            usize::try_from(D1_LEGACY_COMPOUND_SELECT_LIMIT).map_err(|_| limit_error())?,
        ),
        (Limit::SQLITE_LIMIT_TRIGGER_DEPTH, 32),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 1000),
        (Limit::SQLITE_LIMIT_WORKER_THREADS, 0),
    ] {
        connection
            .set_limit(limit, i32::try_from(value).map_err(|_| limit_error())?)
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

/// Install authorizer and progress callback for one scoped operation.
pub(crate) fn install_guard(
    connection: &Connection,
    limits: D1QueryLimits,
    authority: SqlAuthority,
) -> Arc<ExecutionControl> {
    let control = Arc::new(ExecutionControl::new(limits));
    reinstall_guard(connection, authority, &control);
    control
}

/// Reinstall transient callbacks without resetting one operation's deadline or VM budget.
pub(crate) fn reinstall_guard(
    connection: &Connection,
    authority: SqlAuthority,
    control: &Arc<ExecutionControl>,
) {
    let auth_control = control.clone();
    connection.authorizer(Some(move |context: AuthContext<'_>| {
        let decision = authorize(context, authority, &auth_control);
        if decision == Authorization::Deny {
            auth_control.mark(INTERRUPT_AUTHORIZER);
        }
        decision
    }));
    let progress_control = control.clone();
    connection.progress_handler(
        1000,
        Some(move || {
            if Instant::now() >= progress_control.deadline {
                progress_control.mark(INTERRUPT_TIMEOUT);
                return true;
            }
            let steps = progress_control
                .vm_steps
                .fetch_add(1000, Ordering::AcqRel)
                .saturating_add(1000);
            if steps > progress_control.max_vm_steps {
                progress_control.mark(INTERRUPT_VM_LIMIT);
                return true;
            }
            false
        }),
    );
}

/// Remove every transient callback before host transaction control or reuse.
pub(crate) fn remove_guard(connection: &Connection) {
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    connection.progress_handler(0, None::<fn() -> bool>);
}

/// Map a secret-bearing SQLite error into a stable D1 category.
pub(crate) fn map_sqlite_error(
    error: &rusqlite::Error,
    control: &ExecutionControl,
) -> PlatformError {
    use rusqlite::ffi::ErrorCode as SqliteCode;
    if is_sqlite_limit_failure(error) {
        return limit_error();
    }
    match error.sqlite_error_code() {
        Some(SqliteCode::OperationInterrupted) if control.reason() == INTERRUPT_TIMEOUT => {
            PlatformError::new(
                ErrorCode::D1Timeout,
                "D1 operation exceeded its wall deadline",
            )
        }
        Some(SqliteCode::OperationInterrupted) => limit_error(),
        Some(SqliteCode::AuthorizationForStatementDenied) => PlatformError::new(
            ErrorCode::D1AuthorizerDenied,
            "D1 SQL was denied by the SQLite authorizer",
        ),
        Some(SqliteCode::TooBig | SqliteCode::OutOfMemory) => limit_error(),
        Some(SqliteCode::ParameterOutOfRange | SqliteCode::TypeMismatch) => PlatformError::new(
            ErrorCode::D1ParameterMismatch,
            "D1 bound parameter count or type does not match",
        ),
        Some(SqliteCode::DiskFull) => PlatformError::new(
            ErrorCode::D1DatabaseFull,
            "D1 database quota or disk capacity was reached",
        ),
        Some(SqliteCode::DatabaseBusy | SqliteCode::DatabaseLocked) => {
            PlatformError::new(ErrorCode::D1Overloaded, "D1 database is temporarily busy")
        }
        Some(SqliteCode::DatabaseCorrupt | SqliteCode::NotADatabase) => corrupt_error(),
        Some(SqliteCode::SystemIoFailure | SqliteCode::CannotOpen) => {
            PlatformError::new(ErrorCode::ResourceUnavailable, "D1 database is unavailable")
        }
        _ if control.reason() == INTERRUPT_AUTHORIZER => PlatformError::new(
            ErrorCode::D1AuthorizerDenied,
            "D1 SQL was denied by the SQLite authorizer",
        ),
        _ => PlatformError::new(ErrorCode::D1SqlInvalid, "D1 SQL could not be executed"),
    }
}

fn is_sqlite_limit_failure(error: &rusqlite::Error) -> bool {
    let (rusqlite::Error::SqliteFailure(_, Some(message))
    | rusqlite::Error::SqlInputError { msg: message, .. }) = error
    else {
        return false;
    };
    [
        "too many columns",
        "too many arguments on function",
        "LIKE or GLOB pattern too complex",
        "too many terms in compound SELECT",
        "Expression tree is too large",
        "too many levels of trigger recursion",
        "too many SQL variables",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

fn authorize(
    context: AuthContext<'_>,
    authority: SqlAuthority,
    control: &ExecutionControl,
) -> Authorization {
    use AuthAction::{
        AlterTable, Attach, CreateTempIndex, CreateTempTable, CreateTempTrigger, CreateTempView,
        CreateVtable, Delete, Detach, DropTempIndex, DropTempTable, DropTempTrigger, DropTempView,
        DropVtable, Function, Insert, Pragma, Read, Savepoint, Transaction, Unknown, Update,
    };
    // SQLite supplies the target database in the ALTER action. For DROP COLUMN the
    // generic database field can contain the column name.
    if let AlterTable {
        database_name,
        table_name,
    } = context.action
    {
        if database_name != "main" || protected_table(table_name) {
            return Authorization::Deny;
        }
        control.altering_table.store(true, Ordering::Relaxed);
        return Authorization::Allow;
    }
    if context
        .database_name
        .is_some_and(|database| database != "main")
    {
        // SQLite recompiles temporary triggers and views while editing the main schema.
        return if context.database_name == Some("temp")
            && control.altering_table.load(Ordering::Relaxed)
            && matches!(
                context.action,
                Read {
                    table_name: "sqlite_temp_master" | "sqlite_temp_schema",
                    ..
                } | Update {
                    table_name: "sqlite_temp_master" | "sqlite_temp_schema",
                    column_name: "sql" | "tbl_name"
                }
            ) {
            Authorization::Allow
        } else {
            Authorization::Deny
        };
    }
    if matches!(context.action, Read { table_name, .. } | Insert { table_name }
        | Delete { table_name } | Update { table_name, .. } if protected_table(table_name))
    {
        // Backup materialization replays preserved `__open_compute_migrations` rows (3B-F5)
        // under `SqlAuthority::Migration`; tenant SQL remains unconditionally denied.
        if !(authority == SqlAuthority::Migration
            && matches!(
                context.action,
                Insert { table_name } if table_name.eq_ignore_ascii_case("__open_compute_migrations")
            ))
        {
            return Authorization::Deny;
        }
    }
    match context.action {
        Attach { .. }
        | Detach { .. }
        | Transaction { .. }
        | Savepoint { .. }
        | CreateTempIndex { .. }
        | CreateTempTable { .. }
        | CreateTempTrigger { .. }
        | CreateTempView { .. }
        | DropTempIndex { .. }
        | DropTempTable { .. }
        | DropTempTrigger { .. }
        | DropTempView { .. }
        | Unknown { .. } => Authorization::Deny,
        CreateVtable { module_name, .. } | DropVtable { module_name, .. }
            if !module_name.eq_ignore_ascii_case("fts5") =>
        {
            Authorization::Deny
        }
        Function { function_name } if function_name.eq_ignore_ascii_case("load_extension") => {
            Authorization::Deny
        }
        Pragma {
            pragma_name,
            pragma_value,
        } => authorize_pragma(pragma_name, pragma_value, authority),
        _ => Authorization::Allow,
    }
}

fn protected_table(name: &str) -> bool {
    name.starts_with("__open_compute_") || name == crate::schema_migrations::HISTORY_TABLE
}

fn authorize_pragma(name: &str, value: Option<&str>, authority: SqlAuthority) -> Authorization {
    let name = name.to_ascii_lowercase();
    let introspection = [
        "table_info",
        "table_xinfo",
        "index_list",
        "index_info",
        "index_xinfo",
        "foreign_key_list",
        "foreign_key_check",
        "database_list",
    ];
    if introspection.contains(&name.as_str()) {
        return Authorization::Allow;
    }
    // FTS5 reads `data_version` on every write and MATCH to detect a stale index cache.
    if value.is_none()
        && matches!(
            name.as_str(),
            "user_version"
                | "application_id"
                | "data_version"
                | "foreign_keys"
                | "defer_foreign_keys"
        )
    {
        return Authorization::Allow;
    }
    // Deferral ends at COMMIT. Clearing it mid-transaction can discard SQLite's violation counter.
    if name == "defer_foreign_keys"
        && value.is_some_and(|value| {
            value == "1"
                || value.eq_ignore_ascii_case("on")
                || value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("yes")
        })
    {
        return Authorization::Allow;
    }
    if authority == SqlAuthority::Migration
        && value.is_some()
        && matches!(name.as_str(), "user_version" | "application_id")
    {
        return Authorization::Allow;
    }
    Authorization::Deny
}

fn unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceUnavailable,
        "D1 database hardening failed",
    )
}

const DISK_SPILL_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;

struct SpillDirGuard(std::path::PathBuf);

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Validate a D1 SQLite file read-only on an isolated snapshot for `workerd` `COMPOUND_SELECT = 5`.
///
/// Databases `<= 64 MiB` stay in memory; larger databases spill to a private temp file checked
/// against available free disk space and cleaned up on drop. Opens the source file read-only,
/// copies it via SQLite's online backup API, verifies integrity at
/// `SQLITE_LIMIT_COMPOUND_SELECT = 100` so a healthy database is never misclassified as corrupt,
/// then lowers `SQLITE_LIMIT_COMPOUND_SELECT` to `5` and validates every `view` and `trigger`.
pub fn check_d1_compound_select_compatibility(
    path: &Path,
) -> Result<D1CompoundSelectReport, PlatformError> {
    crate::fs::validate_owned_file(path)?;
    let mut total_size = std::fs::metadata(path).map_or(0, |meta| meta.len());
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    if let Ok(wal_meta) = std::fs::metadata(Path::new(&wal_path)) {
        total_size = total_size.saturating_add(wal_meta.len());
    }
    let open_path = crate::control_db::canonical_database_path(path)?;
    let source = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| map_open_error(&error))?;
    let _ = source.busy_timeout(Duration::from_millis(5_000));
    let (mut snapshot, spill_guard) = if total_size > DISK_SPILL_THRESHOLD_BYTES {
        let spill_parent = std::env::temp_dir();
        if let Ok((free, _)) = open_compute_host::filesystem_space(&spill_parent)
            && free < total_size
        {
            return Err(PlatformError::new(
                ErrorCode::D1DatabaseFull,
                "available temporary disk space is insufficient to inspect this large D1 database",
            ));
        }
        let spill_dir = spill_parent.join(format!(
            "open-compute-d1-compat-{}",
            uuid::Uuid::now_v7().hyphenated()
        ));
        crate::fs::ensure_dir_secure(&spill_dir)?;
        let guard = SpillDirGuard(spill_dir.clone());
        let spill_db = spill_dir.join("snapshot.sqlite");
        let conn = Connection::open_with_flags(
            spill_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| map_open_error(&error))?;
        (conn, Some(guard))
    } else {
        let conn = Connection::open_in_memory().map_err(|_| unavailable())?;
        (conn, None)
    };
    let deadline = Instant::now()
        .checked_add(PREFLIGHT_BACKUP_TIMEOUT)
        .unwrap_or_else(Instant::now);
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut snapshot)
            .map_err(|error| map_open_error(&error))?;
        loop {
            if Instant::now() >= deadline {
                return Err(PlatformError::new(
                    ErrorCode::D1Timeout,
                    "D1 compatibility preflight snapshot timed out",
                ));
            }
            match backup.step(PREFLIGHT_BACKUP_PAGES_PER_STEP) {
                Ok(StepResult::Done) => break,
                Ok(StepResult::More) => {}
                Ok(StepResult::Busy | StepResult::Locked) => {
                    std::thread::sleep(PREFLIGHT_BACKUP_RETRY_SLEEP);
                }
                Ok(_) => return Err(unavailable()),
                Err(error) => return Err(map_open_error(&error)),
            }
        }
    }
    let result = check_d1_compound_select_snapshot(&snapshot);
    drop(snapshot);
    drop(spill_guard);
    result
}

/// Validate an already-snapshotted in-memory D1 connection without mutating its committed state.
pub(crate) fn check_d1_compound_select_snapshot(
    snapshot: &Connection,
) -> Result<D1CompoundSelectReport, PlatformError> {
    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| unavailable())?;
    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .map_err(|_| unavailable())?;
    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)
        .map_err(|_| unavailable())?;
    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
        .map_err(|_| unavailable())?;
    snapshot
        .set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
        .map_err(|_| unavailable())?;
    snapshot
        .set_limit(Limit::SQLITE_LIMIT_WORKER_THREADS, 0)
        .map_err(|_| unavailable())?;
    snapshot
        .set_limit(
            Limit::SQLITE_LIMIT_COMPOUND_SELECT,
            D1_LEGACY_COMPOUND_SELECT_LIMIT,
        )
        .map_err(|_| unavailable())?;

    // Confirm the database is healthy at the legacy limit before probing the stricter ceiling.
    let quick: String = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|error| map_open_error(&error))?;
    if quick != "ok" {
        return Err(corrupt_error());
    }

    let objects = read_views_and_triggers(snapshot)?;
    if objects.is_empty() {
        return Ok(D1CompoundSelectReport {
            offenders: Vec::new(),
        });
    }

    let mut view_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (object_type, name, _) in &objects {
        if object_type == "view" {
            view_columns.insert(name.clone(), read_view_columns(snapshot, name));
        }
    }

    snapshot
        .execute_batch("SAVEPOINT __open_compute_d1_compound_check")
        .map_err(|error| map_open_error(&error))?;
    let outcome = validate_objects_at_target_limit(snapshot, &objects, &view_columns);
    let _ = snapshot.set_limit(
        Limit::SQLITE_LIMIT_COMPOUND_SELECT,
        D1_LEGACY_COMPOUND_SELECT_LIMIT,
    );
    let _ = snapshot.execute_batch(
        "ROLLBACK TO SAVEPOINT __open_compute_d1_compound_check;
         RELEASE SAVEPOINT __open_compute_d1_compound_check;",
    );
    let offenders = outcome?;
    Ok(D1CompoundSelectReport { offenders })
}

fn read_views_and_triggers(
    connection: &Connection,
) -> Result<Vec<(String, String, String)>, PlatformError> {
    let mut stmt = connection
        .prepare(
            "SELECT type, name, sql FROM sqlite_schema
             WHERE type IN ('view', 'trigger') AND sql IS NOT NULL
             ORDER BY type, name",
        )
        .map_err(|error| map_open_error(&error))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| map_open_error(&error))?;
    let mut objects = Vec::new();
    for row in rows {
        objects.push(row.map_err(|error| map_open_error(&error))?);
    }
    Ok(objects)
}

fn read_view_columns(connection: &Connection, view_name: &str) -> Vec<String> {
    let pragma = format!("PRAGMA table_info({})", escape_sqlite_ident(view_name));
    let Ok(mut stmt) = connection.prepare(&pragma) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn validate_objects_at_target_limit(
    snapshot: &Connection,
    objects: &[(String, String, String)],
    view_columns: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<D1CompoundSelectOffender>, PlatformError> {
    // Drop cached views and triggers while the legacy limit is still active so SQLite cannot
    // reuse parsed ASTs cached at limit 100 or abort on the first offending object.
    for target_type in ["trigger", "view"] {
        let keyword = if target_type == "trigger" {
            "TRIGGER"
        } else {
            "VIEW"
        };
        for (object_type, name, _) in objects {
            if object_type == target_type {
                let drop_sql = format!("DROP {keyword} IF EXISTS {}", escape_sqlite_ident(name));
                snapshot
                    .execute(&drop_sql, [])
                    .map_err(|error| map_open_error(&error))?;
            }
        }
    }

    snapshot
        .set_limit(
            Limit::SQLITE_LIMIT_COMPOUND_SELECT,
            D1_TARGET_COMPOUND_SELECT_LIMIT,
        )
        .map_err(|_| unavailable())?;

    let mut offenders = Vec::new();
    for (object_type, name, sql) in objects {
        if object_type != "view" {
            continue;
        }
        match snapshot.execute(sql, []) {
            Ok(_) => {}
            Err(error) => {
                if is_compound_select_limit_failure(&error) {
                    offenders.push(D1CompoundSelectOffender {
                        object_type: "view".to_owned(),
                        name: name.clone(),
                    });
                }
                create_placeholder_view(snapshot, name, view_columns.get(name));
            }
        }
    }

    for (object_type, name, sql) in objects {
        if object_type != "trigger" {
            continue;
        }
        if let Err(error) = snapshot.prepare(sql)
            && is_compound_select_limit_failure(&error)
        {
            offenders.push(D1CompoundSelectOffender {
                object_type: "trigger".to_owned(),
                name: name.clone(),
            });
        }
    }

    offenders.sort();
    Ok(offenders)
}

fn create_placeholder_view(connection: &Connection, name: &str, columns: Option<&Vec<String>>) {
    let select_list = match columns {
        Some(cols) if !cols.is_empty() => cols
            .iter()
            .map(|col| format!("NULL AS {}", escape_sqlite_ident(col)))
            .collect::<Vec<_>>()
            .join(", "),
        _ => "1".to_owned(),
    };
    let placeholder = format!(
        "CREATE VIEW IF NOT EXISTS {} AS SELECT {select_list}",
        escape_sqlite_ident(name)
    );
    let _ = connection.execute(&placeholder, []);
}

fn is_compound_select_limit_failure(error: &rusqlite::Error) -> bool {
    let (rusqlite::Error::SqliteFailure(_, Some(message))
    | rusqlite::Error::SqlInputError { msg: message, .. }) = error
    else {
        return false;
    };
    message.contains("too many terms in compound SELECT")
}

fn escape_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
