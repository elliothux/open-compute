//! Exact `workerd` Durable Object actor ID derivation and offline D1-to-DO migrator.
//!
//! Converts legacy database-local SQLite D1 files (`d1/<instance>/<resource>/data.sqlite`)
//! into the on-disk layout expected by `workerd`'s bundled `/workerd/d1.js` `D1Database`
//! Durable Object (`d1/workerd-do/open-compute-d1-v1/<actorHex>.sqlite`), while verifying
//! `SQLITE_LIMIT_COMPOUND_SELECT = 5` compatibility, stripping legacy platform-internal tables,
//! and preserving `d1_snapshots` Time Travel metadata and snapshot files intact.

use crate::PlatformStorage;
use crate::control_db::ControlDb;
use crate::d1::{
    D1_LEGACY_COMPOUND_SELECT_LIMIT, D1_TARGET_COMPOUND_SELECT_LIMIT, D1CompoundSelectReport,
    check_d1_compound_select_snapshot,
};
use crate::fs;
pub use crate::kv::workerd_actor_id_hex;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

/// Built-in `workerd` D1 Durable Object namespace `uniqueKey` (`config.capnp`).
pub const D1_DO_UNIQUE_KEY: &str = "open-compute-d1-v1";
/// Relative data-root directory for `workerd` D1 Durable Object SQLite files (`d1-do-storage`).
pub const D1_DO_STORAGE_SUBDIR: &str = "d1/workerd-do";

const LEGACY_D1_FORMAT: &[u8] = b"open-compute-d1";
const LEGACY_INTERNAL_TABLES: [&str; 2] = ["__open_compute_meta", "refinery_schema_history"];
const TARGET_PAGE_SIZE: i64 = 4096;
const DATABASE_FILE_MODE: u32 = 0o600;
const MAX_REPORTED_OFFENDERS: usize = 16;

/// Canonical `DATABASE.idFromName(...)` key for one D1 database.
#[must_use]
pub fn workerd_d1_database_name(instance_id: InstanceId, resource_id: ResourceId) -> String {
    format!("{instance_id}:{resource_id}")
}

/// Path to `<data_root>/d1/workerd-do`.
#[must_use]
pub fn workerd_d1_do_storage_root(data_root: &Path) -> PathBuf {
    data_root.join(D1_DO_STORAGE_SUBDIR)
}

/// Path to `<d1_do_storage_root>/open-compute-d1-v1/<actor_hex>.sqlite`.
#[must_use]
pub fn workerd_d1_actor_sqlite_path(d1_do_storage_root: &Path, actor_hex: &str) -> PathBuf {
    d1_do_storage_root
        .join(D1_DO_UNIQUE_KEY)
        .join(format!("{actor_hex}.sqlite"))
}

/// Inputs for migrating one legacy D1 SQLite database into `workerd` D1 DO storage.
#[derive(Clone, Copy, Debug)]
pub struct D1DoDatabaseMigrationRequest<'a> {
    /// Legacy `d1/<instance>/<resource>/data.sqlite` path (opened read-only via online backup).
    pub legacy_db_path: &'a Path,
    /// Target `d1-do-storage` root directory (`<data_root>/d1/workerd-do`).
    pub d1_do_storage_root: &'a Path,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning D1 database resource identity.
    pub resource_id: ResourceId,
    /// SQLite busy timeout in milliseconds.
    pub busy_timeout_ms: u64,
}

/// Outcome of migrating one legacy D1 SQLite database into `workerd` D1 DO storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct D1DoDatabaseMigrationOutcome {
    /// Logical D1 database resource ID.
    pub resource_id: ResourceId,
    /// Exact `DATABASE.idFromName(...)` key used for this database.
    pub database_name: String,
    /// Derived 64-character lowercase `workerd` actor ID hex.
    pub actor_hex: String,
    /// True when the target DO SQLite already existed and was preserved untouched.
    pub skipped_existing: bool,
    /// Number of user tables verified in the migrated DO database.
    pub migrated_tables: u64,
    /// Total number of user rows verified in the migrated DO database.
    pub migrated_rows: u64,
}

/// Aggregate summary of migrating all ready legacy D1 databases in an instance.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct D1DoMigrationSummary {
    /// Databases newly migrated from legacy `d1/<inst>/<res>/data.sqlite`.
    pub migrated_databases: u64,
    /// Databases skipped because target DO `.sqlite` already existed (idempotent).
    pub skipped_existing_databases: u64,
    /// Databases skipped because no legacy `data.sqlite` existed on disk (new Hybrid database).
    pub skipped_missing_legacy_databases: u64,
    /// Total user tables verified across newly migrated databases.
    pub migrated_tables: u64,
    /// Total user rows verified across newly migrated databases.
    pub migrated_rows: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct D1ParitySnapshot {
    table_counts: BTreeMap<String, u64>,
    schema_objects: BTreeSet<(String, String)>,
    user_version: i64,
    application_id: i64,
}

impl D1ParitySnapshot {
    fn table_count(&self) -> u64 {
        u64::try_from(self.table_counts.len()).unwrap_or(0)
    }

    fn row_count(&self) -> u64 {
        self.table_counts.values().copied().sum()
    }
}

/// Migrate a single legacy D1 SQLite database into `workerd` `D1Database` DO storage.
///
/// The source database is read strictly read-only via SQLite Online Backup (merging any
/// uncheckpointed WAL without mutating source). If any `view` or `trigger` exceeds
/// `SQLITE_LIMIT_COMPOUND_SELECT = 5`, migration fails cleanly with
/// [`ErrorCode::SchemaUnsupported`] without mutating the source or marking it corrupt.
/// Legacy platform-internal metadata tables (`__open_compute_meta`, `refinery_schema_history`)
/// are stripped from the target copy while preserving `__open_compute_migrations` (for the D1
/// migration API ledger) and all user tables, views, triggers, indexes, `_cf_KV`, and `d1_migrations`.
pub fn migrate_legacy_d1_database_to_workerd_do(
    request: &D1DoDatabaseMigrationRequest<'_>,
) -> Result<D1DoDatabaseMigrationOutcome, PlatformError> {
    fs::require_absolute(request.legacy_db_path)?;
    fs::require_absolute(request.d1_do_storage_root)?;

    let database_name = workerd_d1_database_name(request.instance_id, request.resource_id);
    let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &database_name);

    let do_ns_dir = request.d1_do_storage_root.join(D1_DO_UNIQUE_KEY);
    ensure_dir_tree_secure(request.d1_do_storage_root)?;
    ensure_dir_tree_secure(&do_ns_dir)?;

    let target_db_path = workerd_d1_actor_sqlite_path(request.d1_do_storage_root, &actor_hex);
    fs::validate_contained(request.d1_do_storage_root, &target_db_path)?;

    if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
        fs::validate_owned_file(&target_db_path)?;
        return Ok(D1DoDatabaseMigrationOutcome {
            resource_id: request.resource_id,
            database_name,
            actor_hex,
            skipped_existing: true,
            migrated_tables: 0,
            migrated_rows: 0,
        });
    }

    let snapshot = snapshot_d1_readonly_in_memory(
        request.legacy_db_path,
        request.busy_timeout_ms,
        "failed to open legacy D1 SQLite database for offline migration",
    )?;
    verify_legacy_d1_snapshot(&snapshot, request.instance_id, request.resource_id)?;

    let compat_report = check_d1_compound_select_snapshot(&snapshot)?;
    if !compat_report.is_compatible() {
        return Err(compound_select_unsupported_error(
            request.resource_id,
            &compat_report,
        ));
    }

    let expected_parity = capture_d1_parity(&snapshot)?;

    let token = uuid::Uuid::now_v7().hyphenated().to_string();
    let staged_db_path = do_ns_dir.join(format!(".migrate-{actor_hex}-{token}.sqlite"));
    fs::validate_contained(&do_ns_dir, &staged_db_path)?;

    let stage_result = materialize_and_verify_d1_do(
        &snapshot,
        &staged_db_path,
        &expected_parity,
        true,
        request.resource_id,
        request.busy_timeout_ms,
    );
    drop(snapshot);
    if let Err(err) = stage_result {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(err);
    }

    if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "target workerd D1 Durable Object database appeared concurrently during migration",
        ));
    }
    if std::fs::rename(&staged_db_path, &target_db_path).is_err() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "failed to publish migrated workerd D1 Durable Object database",
        ));
    }
    fs::fsync_dir(&do_ns_dir)?;

    Ok(D1DoDatabaseMigrationOutcome {
        resource_id: request.resource_id,
        database_name,
        actor_hex,
        skipped_existing: false,
        migrated_tables: expected_parity.table_count(),
        migrated_rows: expected_parity.row_count(),
    })
}

/// Idempotently migrate all `ready` legacy D1 databases in an instance before starting `workerd`.
pub fn migrate_instance_legacy_d1_to_workerd_do(
    data_root: &Path,
    db: &ControlDb,
    instance_id: InstanceId,
    busy_timeout_ms: u64,
) -> Result<D1DoMigrationSummary, PlatformError> {
    fs::validate_root(data_root)?;

    let d1_do_storage_root = workerd_d1_do_storage_root(data_root);
    ensure_dir_tree_secure(&d1_do_storage_root)?;
    ensure_dir_tree_secure(&d1_do_storage_root.join(D1_DO_UNIQUE_KEY))?;

    let resource_ids = db.with_read(list_ready_d1_resource_ids)?;
    let mut summary = D1DoMigrationSummary::default();

    for resource_id in resource_ids {
        let database_name = workerd_d1_database_name(instance_id, resource_id);
        let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &database_name);
        let target_db_path = workerd_d1_actor_sqlite_path(&d1_do_storage_root, &actor_hex);
        fs::validate_contained(&d1_do_storage_root, &target_db_path)?;

        if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
            fs::validate_owned_file(&target_db_path)?;
            summary.skipped_existing_databases += 1;
            continue;
        }

        let legacy_db_path = data_root
            .join("d1")
            .join(instance_id.to_string())
            .join(resource_id.to_string())
            .join("data.sqlite");
        fs::validate_contained(data_root, &legacy_db_path)?;
        if std::fs::symlink_metadata(&legacy_db_path).is_err() {
            summary.skipped_missing_legacy_databases += 1;
            continue;
        }

        let outcome = migrate_legacy_d1_database_to_workerd_do(&D1DoDatabaseMigrationRequest {
            legacy_db_path: &legacy_db_path,
            d1_do_storage_root: &d1_do_storage_root,
            instance_id,
            resource_id,
            busy_timeout_ms,
        })?;
        if outcome.skipped_existing {
            summary.skipped_existing_databases += 1;
        } else {
            summary.migrated_databases += 1;
            summary.migrated_tables += outcome.migrated_tables;
            summary.migrated_rows += outcome.migrated_rows;
        }
    }

    Ok(summary)
}

/// Convenience wrapper over [`migrate_instance_legacy_d1_to_workerd_do`] using [`PlatformStorage`].
pub fn migrate_storage_legacy_d1_to_workerd_do(
    storage: &PlatformStorage,
) -> Result<D1DoMigrationSummary, PlatformError> {
    migrate_instance_legacy_d1_to_workerd_do(
        storage.data_dir().root(),
        storage.db(),
        storage.identity().instance_id,
        storage.sqlite_busy_timeout_ms(),
    )
}

/// Copy an already-Hybrid `workerd` D1 DO database into a clean R5 staging root via SQLite
/// Online Backup API with compound-SELECT verification, table/row parity check, and clean WAL
/// truncate.
pub(crate) fn copy_workerd_d1_database_to_staging(
    source_root: &Path,
    staged_root: &Path,
    instance_id: InstanceId,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
) -> Result<(u64, u64), PlatformError> {
    let database_name = workerd_d1_database_name(instance_id, resource_id);
    let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &database_name);
    let src_do_root = workerd_d1_do_storage_root(source_root);
    let src_db_path = workerd_d1_actor_sqlite_path(&src_do_root, &actor_hex);
    fs::validate_contained(source_root, &src_db_path)?;

    let dst_do_root = workerd_d1_do_storage_root(staged_root);
    let dst_do_ns_dir = dst_do_root.join(D1_DO_UNIQUE_KEY);
    ensure_dir_tree_secure(&dst_do_root)?;
    ensure_dir_tree_secure(&dst_do_ns_dir)?;

    let dst_db_path = workerd_d1_actor_sqlite_path(&dst_do_root, &actor_hex);
    fs::validate_contained(staged_root, &dst_db_path)?;
    if dst_db_path.exists() || std::fs::symlink_metadata(&dst_db_path).is_ok() {
        return Err(migration_err(
            "staged workerd D1 Durable Object database already exists",
        ));
    }

    let src_snapshot = snapshot_d1_readonly_in_memory(
        &src_db_path,
        busy_timeout_ms,
        "failed to snapshot source workerd D1 Durable Object database",
    )?;
    let compat_report = check_d1_compound_select_snapshot(&src_snapshot)?;
    if !compat_report.is_compatible() {
        return Err(compound_select_unsupported_error(
            resource_id,
            &compat_report,
        ));
    }
    let expected_parity = capture_d1_parity(&src_snapshot)?;

    let token = uuid::Uuid::now_v7().hyphenated().to_string();
    let staged_db_path = dst_do_ns_dir.join(format!(".copy-{actor_hex}-{token}.sqlite"));
    fs::validate_contained(&dst_do_ns_dir, &staged_db_path)?;

    let copy_result = materialize_and_verify_d1_do(
        &src_snapshot,
        &staged_db_path,
        &expected_parity,
        false,
        resource_id,
        busy_timeout_ms,
    );
    drop(src_snapshot);
    if let Err(err) = copy_result {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(err);
    }

    if std::fs::rename(&staged_db_path, &dst_db_path).is_err() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "failed to publish copied workerd D1 Durable Object database",
        ));
    }
    fs::fsync_dir(&dst_do_ns_dir)?;
    Ok((expected_parity.table_count(), expected_parity.row_count()))
}

/// Remove empty `-wal`/`-shm` sidecars created when post-staging read-only preflight opens
/// WAL-mode `workerd` D1 DO SQLite files inside an exclusively owned staging root.
pub(crate) fn cleanup_staged_workerd_d1_wal_sidecars(
    staged_root: &Path,
) -> Result<(), PlatformError> {
    let ns_dir = workerd_d1_do_storage_root(staged_root).join(D1_DO_UNIQUE_KEY);
    if !ns_dir.is_dir() {
        return Ok(());
    }
    fs::validate_contained(staged_root, &ns_dir)?;
    for entry in std::fs::read_dir(&ns_dir)
        .map_err(|_| migration_err("failed to scan staged workerd D1 DO directory"))?
    {
        let entry =
            entry.map_err(|_| migration_err("failed to read staged workerd D1 DO entry"))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("sqlite") {
            ensure_no_wal_sidecars(&path)?;
        }
    }
    fs::fsync_dir(&ns_dir)
}

fn list_ready_d1_resource_ids(conn: &Connection) -> Result<Vec<ResourceId>, PlatformError> {
    let mut stmt = conn
        .prepare(
            "SELECT id FROM resources
             WHERE state = 'ready' AND kind = 'd1_database'
             ORDER BY id",
        )
        .map_err(|_| migration_err("failed to enumerate ready D1 databases"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to query ready D1 databases"))?;
    let mut ids = Vec::new();
    for row in rows {
        let raw = row.map_err(|_| migration_err("failed to decode D1 database resource ID"))?;
        let id = ResourceId::from_str(&raw)
            .map_err(|_| migration_err("cataloged D1 database resource ID is invalid"))?;
        ids.push(id);
    }
    Ok(ids)
}

fn snapshot_d1_readonly_in_memory(
    source_path: &Path,
    busy_timeout_ms: u64,
    open_error_msg: &'static str,
) -> Result<Connection, PlatformError> {
    fs::validate_owned_file(source_path)?;
    let open_path = crate::control_db::canonical_database_path(source_path)?;
    let source_conn = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| map_snapshot_open_error(&error, open_error_msg))?;
    source_conn
        .busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure SQLite busy timeout for D1 migration"))?;

    let mut snapshot = Connection::open_in_memory()
        .map_err(|_| migration_err("failed to open in-memory SQLite snapshot for D1 migration"))?;
    crate::upgrade_preflight::run_sqlite_backup_with_deadline(
        &source_conn,
        &mut snapshot,
        Duration::from_secs(120),
        "SQLite online backup failed during D1 migration",
    )
    .map_err(|error| {
        map_snapshot_open_error_platform(error, "SQLite online backup failed during D1 migration")
    })?;
    drop(source_conn);

    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| migration_err("failed to harden D1 migration snapshot connection"))?;
    snapshot
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .map_err(|_| migration_err("failed to harden D1 migration snapshot connection"))?;
    snapshot
        .set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
        .map_err(|_| migration_err("failed to harden D1 migration snapshot connection"))?;
    snapshot
        .set_limit(Limit::SQLITE_LIMIT_WORKER_THREADS, 0)
        .map_err(|_| migration_err("failed to harden D1 migration snapshot connection"))?;
    snapshot
        .set_limit(
            Limit::SQLITE_LIMIT_COMPOUND_SELECT,
            D1_LEGACY_COMPOUND_SELECT_LIMIT,
        )
        .map_err(|_| migration_err("failed to harden D1 migration snapshot connection"))?;

    let quick: String = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|error| {
            map_snapshot_open_error(&error, "D1 migration source quick_check failed")
        })?;
    if quick != "ok" {
        return Err(PlatformError::new(
            ErrorCode::D1DatabaseCorrupt,
            "source D1 database failed SQLite quick_check during migration",
        ));
    }
    Ok(snapshot)
}

fn map_snapshot_open_error_platform(
    error: PlatformError,
    fallback_msg: &'static str,
) -> PlatformError {
    if error.code() == ErrorCode::D1DatabaseCorrupt {
        error
    } else if error.code() == ErrorCode::PlatformUnavailable {
        PlatformError::new(ErrorCode::PlatformUnavailable, fallback_msg)
    } else {
        migration_err(fallback_msg)
    }
}

fn map_snapshot_open_error(error: &rusqlite::Error, fallback_msg: &'static str) -> PlatformError {
    if matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ffi::ErrorCode::DatabaseCorrupt | rusqlite::ffi::ErrorCode::NotADatabase)
    ) {
        PlatformError::new(
            ErrorCode::D1DatabaseCorrupt,
            "source D1 database is corrupt or unreadable",
        )
    } else {
        migration_err(fallback_msg)
    }
}

fn verify_legacy_d1_snapshot(
    snapshot: &Connection,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<(), PlatformError> {
    let instance_actual: Vec<u8> = snapshot
        .query_row(
            "SELECT value FROM __open_compute_meta WHERE key = 'instance_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("legacy D1 database is missing instance_id identity"))?;
    if instance_actual != instance_id.to_string().as_bytes() {
        return Err(migration_err(
            "legacy D1 database instance_id does not match catalog",
        ));
    }

    let resource_actual: Vec<u8> = snapshot
        .query_row(
            "SELECT value FROM __open_compute_meta WHERE key = 'resource_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("legacy D1 database is missing resource_id identity"))?;
    if resource_actual != resource_id.to_string().as_bytes() {
        return Err(migration_err(
            "legacy D1 database resource_id does not match catalog",
        ));
    }

    let format_actual: Option<Vec<u8>> = snapshot
        .query_row(
            "SELECT value FROM __open_compute_meta WHERE key = 'format'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| migration_err("failed to inspect legacy D1 database format metadata"))?;
    if let Some(format_bytes) = format_actual
        && format_bytes != LEGACY_D1_FORMAT
    {
        return Err(migration_err("legacy D1 database format marker is invalid"));
    }
    Ok(())
}

fn materialize_and_verify_d1_do(
    source_snapshot: &Connection,
    staged_db_path: &Path,
    expected_parity: &D1ParitySnapshot,
    strip_legacy_internal_tables: bool,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    let dst_open = crate::control_db::canonical_database_path(staged_db_path)?;
    let mut dst_conn = Connection::open_with_flags(
        dst_open,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to create staged workerd D1 DO SQLite database"))?;

    crate::upgrade_preflight::run_sqlite_backup_with_deadline(
        source_snapshot,
        &mut dst_conn,
        Duration::from_secs(120),
        "failed to copy D1 snapshot into workerd DO database",
    )?;

    dst_conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| migration_err("failed to harden staged workerd D1 DO connection"))?;
    dst_conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .map_err(|_| migration_err("failed to harden staged workerd D1 DO connection"))?;
    dst_conn
        .pragma_update(None, "foreign_keys", "OFF")
        .map_err(|_| migration_err("failed to harden staged workerd D1 DO connection"))?;

    if strip_legacy_internal_tables {
        let tx = dst_conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| migration_err("failed to begin D1 internal table cleanup transaction"))?;
        for table in LEGACY_INTERNAL_TABLES {
            let drop_sql = format!("DROP TABLE IF EXISTS {}", escape_sqlite_ident(table));
            tx.execute(&drop_sql, [])
                .map_err(|_| migration_err("failed to strip legacy platform table from D1 DO"))?;
        }
        tx.commit()
            .map_err(|_| migration_err("failed to commit D1 internal table cleanup"))?;
    }

    let current_page_size: i64 = dst_conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|_| migration_err("failed to inspect staged workerd D1 DO page_size"))?;
    if current_page_size != TARGET_PAGE_SIZE {
        // SQLite requires VACUUM outside WAL mode to rewrite an existing database's page_size.
        dst_conn
            .pragma_update(None, "journal_mode", "DELETE")
            .and_then(|()| dst_conn.pragma_update(None, "page_size", TARGET_PAGE_SIZE))
            .and_then(|()| dst_conn.execute_batch("VACUUM;"))
            .map_err(|_| migration_err("failed to normalize staged workerd D1 DO page_size"))?;
    } else {
        dst_conn
            .pragma_update(None, "page_size", TARGET_PAGE_SIZE)
            .map_err(|_| migration_err("failed to set staged workerd D1 DO page_size"))?;
    }

    let journal_mode: String = dst_conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(|_| migration_err("failed to query staged workerd D1 DO journal_mode"))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        dst_conn
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|_| migration_err("failed to enable WAL mode on staged workerd D1 DO"))?;
    }
    dst_conn
        .pragma_update(None, "synchronous", "FULL")
        .map_err(|_| migration_err("failed to set synchronous=FULL on staged workerd D1 DO"))?;

    let verified_page_size: i64 = dst_conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|_| migration_err("failed to verify staged workerd D1 DO page_size"))?;
    let verified_journal: String = dst_conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(|_| migration_err("failed to verify staged workerd D1 DO journal_mode"))?;
    if verified_page_size != TARGET_PAGE_SIZE || !verified_journal.eq_ignore_ascii_case("wal") {
        return Err(migration_err(
            "staged workerd D1 DO database did not apply page_size=4096 and journal_mode=WAL",
        ));
    }

    let quick: String = dst_conn
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|_| migration_err("staged workerd D1 DO quick_check failed"))?;
    if quick != "ok" {
        return Err(migration_err(
            "staged workerd D1 DO database failed quick_check",
        ));
    }

    checkpoint_wal_truncate(&dst_conn)?;
    drop(dst_conn);
    ensure_no_wal_sidecars(staged_db_path)?;
    fs::chmod(staged_db_path, DATABASE_FILE_MODE)?;
    fs::sync_file(staged_db_path)
        .map_err(|_| migration_err("failed to fsync staged workerd D1 DO database"))?;

    // Full read-back verification of stripped internal tables, compound SELECT <= 5, and parity.
    let verify_snapshot = snapshot_d1_readonly_in_memory(
        staged_db_path,
        busy_timeout_ms,
        "failed to reopen staged workerd D1 DO database for parity verification",
    )?;
    if strip_legacy_internal_tables {
        verify_no_legacy_internal_tables(&verify_snapshot)?;
    }
    let verify_compat = check_d1_compound_select_snapshot(&verify_snapshot)?;
    if !verify_compat.is_compatible() {
        return Err(compound_select_unsupported_error(
            resource_id,
            &verify_compat,
        ));
    }
    let actual_parity = capture_d1_parity(&verify_snapshot)?;
    drop(verify_snapshot);
    ensure_no_wal_sidecars(staged_db_path)?;

    if actual_parity != *expected_parity {
        return Err(migration_err(
            "staged workerd D1 DO database table, schema, or row parity check failed",
        ));
    }
    Ok(())
}

fn verify_no_legacy_internal_tables(conn: &Connection) -> Result<(), PlatformError> {
    for table in LEGACY_INTERNAL_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|_| migration_err("failed to verify removal of legacy D1 internal tables"))?;
        if exists {
            return Err(migration_err(
                "legacy platform-internal table remained in staged workerd D1 DO database",
            ));
        }
    }
    Ok(())
}

fn capture_d1_parity(conn: &Connection) -> Result<D1ParitySnapshot, PlatformError> {
    let table_counts = d1_tenant_table_counts(conn)?;
    let mut obj_stmt = conn
        .prepare(
            "SELECT type, name FROM sqlite_master
             WHERE type IN ('table', 'view', 'trigger', 'index')
               AND sql IS NOT NULL
               AND substr(name, 1, 7) != 'sqlite_'
               AND substr(name, 1, 4) != '_cf_'
               AND name != '__open_compute_meta'
               AND name != 'refinery_schema_history'
               AND tbl_name != '__open_compute_meta'
               AND tbl_name != 'refinery_schema_history'
             ORDER BY type, name",
        )
        .map_err(|_| migration_err("failed to inspect D1 schema objects for parity"))?;
    let schema_objects = obj_stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| migration_err("failed to read D1 schema objects for parity"))?
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| migration_err("failed to collect D1 schema objects for parity"))?;

    let user_version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| migration_err("failed to read D1 user_version for parity"))?;
    let application_id: i64 = conn
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|_| migration_err("failed to read D1 application_id for parity"))?;

    Ok(D1ParitySnapshot {
        table_counts,
        schema_objects,
        user_version,
        application_id,
    })
}

fn d1_tenant_table_counts(conn: &Connection) -> Result<BTreeMap<String, u64>, PlatformError> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table'
               AND substr(name, 1, 7) != 'sqlite_'
               AND substr(name, 1, 4) != '_cf_'
               AND name != '__open_compute_meta'
               AND name != 'refinery_schema_history'
             ORDER BY name",
        )
        .map_err(|_| migration_err("failed to list D1 tenant tables"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to read D1 tenant table names"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect D1 tenant table names"))?;
    let mut counts = BTreeMap::new();
    for name in names {
        let sql = format!("SELECT COUNT(*) FROM {}", escape_sqlite_ident(&name));
        let rows: i64 = conn
            .query_row(&sql, [], |row| row.get(0))
            .map_err(|_| migration_err("failed to count D1 tenant rows"))?;
        counts.insert(
            name,
            u64::try_from(rows).map_err(|_| migration_err("invalid D1 row count"))?,
        );
    }
    Ok(counts)
}

fn compound_select_unsupported_error(
    resource_id: ResourceId,
    report: &D1CompoundSelectReport,
) -> PlatformError {
    let total = report.offenders.len();
    let preview: Vec<String> = report
        .offenders
        .iter()
        .take(MAX_REPORTED_OFFENDERS)
        .map(|offender| {
            format!(
                "{}:{}",
                offender.object_type,
                sanitize_schema_object_name(&offender.name)
            )
        })
        .collect();
    tracing::warn!(
        resource_id = %resource_id,
        target_limit = D1_TARGET_COMPOUND_SELECT_LIMIT,
        offender_count = total,
        offending_objects = %preview.join(", "),
        "D1 offline migration blocked by SQLITE_LIMIT_COMPOUND_SELECT compatibility check"
    );
    PlatformError::new(
        ErrorCode::SchemaUnsupported,
        "D1 database contains views or triggers exceeding SQLITE_LIMIT_COMPOUND_SELECT = 5",
    )
}

fn sanitize_schema_object_name(name: &str) -> String {
    const MAX_LEN: usize = 64;
    let mut sanitized = String::with_capacity(name.len().min(MAX_LEN));
    for ch in name.chars() {
        if sanitized.len() >= MAX_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    if sanitized.is_empty() {
        "<unnamed>".to_owned()
    } else {
        sanitized
    }
}

fn escape_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn checkpoint_wal_truncate(conn: &Connection) -> Result<(), PlatformError> {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|_| migration_err("failed to run PRAGMA wal_checkpoint(TRUNCATE)"))?;
    if busy != 0 {
        return Err(migration_err(
            "WAL checkpoint was blocked by another connection during offline D1 migration",
        ));
    }
    Ok(())
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn ensure_no_wal_sidecars(db_path: &Path) -> Result<(), PlatformError> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(db_path, suffix);
        if let Ok(meta) = std::fs::symlink_metadata(&sidecar) {
            if suffix == "-wal" && meta.len() > 0 {
                return Err(migration_err(
                    "non-empty SQLite -wal sidecar remained after TRUNCATE checkpoint",
                ));
            }
            let _ = std::fs::remove_file(&sidecar);
        }
    }
    Ok(())
}

fn cleanup_sqlite_and_sidecars(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(sqlite_sidecar_path(db_path, suffix));
    }
}

fn ensure_dir_tree_secure(path: &Path) -> Result<(), PlatformError> {
    if path.is_dir() {
        return fs::validate_owned_dir(path);
    }
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    while !current.exists() {
        missing.push(current.clone());
        let Some(parent) = current.parent() else {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "D1 migration parent directory has no existing ancestor",
            ));
        };
        current = parent.to_path_buf();
    }
    for dir in missing.into_iter().rev() {
        fs::ensure_dir_secure(&dir)?;
    }
    Ok(())
}

/// Check read-only whether a Hybrid `workerd` D1 Durable Object SQLite file still contains
/// any non-`sqlite_`, non-`_cf_` schema objects (including `__open_compute_d1_import_sessions`).
pub fn workerd_d1_actor_has_objects(
    data_root: &Path,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<bool, PlatformError> {
    let db_name = workerd_d1_database_name(instance_id, resource_id);
    let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &db_name);
    let do_root = workerd_d1_do_storage_root(data_root);
    let actor_db = workerd_d1_actor_sqlite_path(&do_root, &actor_hex);
    if !actor_db.exists() {
        return Ok(false);
    }
    fs::validate_contained(data_root, &actor_db)?;
    fs::validate_owned_file(&actor_db)?;
    let open_path = crate::control_db::canonical_database_path(&actor_db)?;
    let conn = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceNotReady,
            "D1 Durable Object actor database could not be inspected for wipe completion",
        )
    })?;
    let _ = conn.busy_timeout(Duration::from_millis(1_000));
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_schema
            WHERE type IN ('table', 'view', 'index', 'trigger')
              AND substr(name, 1, 7) != 'sqlite_'
              AND substr(name, 1, 4) != '_cf_'
        )",
        [],
        |row| row.get::<_, bool>(0),
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceNotReady,
            "D1 Durable Object actor database could not be inspected for wipe completion",
        )
    })
}

fn migration_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::MigrationFailed, message)
}
