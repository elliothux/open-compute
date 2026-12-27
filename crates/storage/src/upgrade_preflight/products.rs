//! Product SQLite, scheduler, observability, Durable Objects, and Artifacts preflight checks.

use super::model::{
    PreflightDatabaseKind, PreflightDatabaseSummary, PreflightFinding, PreflightFindingCategory,
    PreflightLimits, PreflightObjectInventory,
};
use crate::schema_migrations::{self, DatabaseKind, SchemaCheckFailure};
use open_compute_core::{InstanceId, ResourceId, SnapshotImmutableReferenceV1};
use rusqlite::backup::StepResult;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
use std::path::Path;
use std::str::FromStr as _;
use std::time::{Duration, Instant};

const BACKUP_PAGES_PER_STEP: i32 = 256;
const BACKUP_RETRY_SLEEP: Duration = Duration::from_millis(5);
const DISK_SPILL_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
const OBSERVABILITY_DATA_FORMAT: &str = "open-compute-observability-v1";

struct SpillDirGuard(std::path::PathBuf);

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Consistent read-only SQLite snapshot backed by memory (`<= 64 MiB`) or a private
/// auto-cleaned temp file on disk (`> 64 MiB`).
///
/// Field declaration order guarantees `conn` closes before `_spill_guard` deletes the directory.
pub(super) struct PreflightSnapshot {
    conn: Connection,
    _spill_guard: Option<SpillDirGuard>,
}

impl std::ops::Deref for PreflightSnapshot {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl std::ops::DerefMut for PreflightSnapshot {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

/// Step a SQLite online backup to completion with a hard wall-clock deadline.
pub(crate) fn run_sqlite_backup_with_deadline(
    source: &Connection,
    destination: &mut Connection,
    timeout: Duration,
    error_msg: &'static str,
) -> Result<(), open_compute_core::PlatformError> {
    let deadline = Instant::now() + timeout;
    let backup = rusqlite::backup::Backup::new(source, destination).map_err(|_| {
        open_compute_core::PlatformError::new(
            open_compute_core::ErrorCode::MigrationFailed,
            error_msg,
        )
    })?;
    loop {
        if Instant::now() >= deadline {
            return Err(open_compute_core::PlatformError::new(
                open_compute_core::ErrorCode::PlatformUnavailable,
                error_msg,
            ));
        }
        match backup.step(BACKUP_PAGES_PER_STEP) {
            Ok(StepResult::Done) => return Ok(()),
            Ok(StepResult::More) => {}
            Ok(StepResult::Busy | StepResult::Locked) => {
                std::thread::sleep(BACKUP_RETRY_SLEEP);
            }
            Ok(_) | Err(_) => {
                return Err(open_compute_core::PlatformError::new(
                    open_compute_core::ErrorCode::MigrationFailed,
                    error_msg,
                ));
            }
        }
    }
}

pub(super) struct PreflightBudget {
    pub(super) limits: PreflightLimits,
    pub(super) started_at: Instant,
    pub(super) copied_bytes: u64,
}

impl PreflightBudget {
    pub(super) fn new(limits: PreflightLimits) -> Self {
        Self {
            limits,
            started_at: Instant::now(),
            copied_bytes: 0,
        }
    }

    pub(super) fn remaining_total(&self) -> Option<Duration> {
        self.limits
            .max_total_duration
            .checked_sub(self.started_at.elapsed())
    }

    pub(super) fn database_deadline(&self) -> Option<Instant> {
        let remaining = self.remaining_total()?;
        let bound = remaining.min(self.limits.max_database_duration);
        Some(Instant::now() + bound)
    }

    pub(super) fn check_free_space(
        &self,
        root: &Path,
        db_kind: PreflightDatabaseKind,
        stage: &str,
    ) -> Result<(), Box<PreflightFinding>> {
        if self.limits.min_free_bytes == 0 {
            return Ok(());
        }
        let Ok((free, _)) = open_compute_host::filesystem_space(root) else {
            return Ok(());
        };
        if free < self.limits.min_free_bytes {
            return Err(Box::new(PreflightFinding::new(
                PreflightFindingCategory::DiskSpaceInsufficient,
                db_kind,
                stage,
                "available disk space is below the required preflight safety floor",
                "free disk space on the data volume before retrying upgrade preflight",
            )));
        }
        Ok(())
    }

    pub(super) fn reserve_sqlite_bytes(
        &mut self,
        path: &Path,
        db_kind: PreflightDatabaseKind,
        logical_id: Option<&str>,
    ) -> Result<(u64, bool), Box<PreflightFinding>> {
        let mut size = std::fs::metadata(path).map_or(0, |m| m.len());
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        if let Ok(wal_meta) = std::fs::metadata(Path::new(&wal)) {
            size = size.saturating_add(wal_meta.len());
        }
        let spill_to_disk = size > DISK_SPILL_THRESHOLD_BYTES;
        if size > self.limits.max_sqlite_bytes {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::DiskSpaceInsufficient,
                db_kind,
                "snapshot",
                "SQLite database size exceeds the bounded preflight single-database limit",
                "ensure adequate disk headroom or migrate large instances offline",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            return Err(Box::new(finding));
        }
        // Only in-memory snapshots accumulate simultaneously against the RAM/total budget;
        // disk-spilled snapshots are dropped sequentially after checking each database.
        if !spill_to_disk {
            let next_total = self.copied_bytes.saturating_add(size);
            if next_total > self.limits.max_total_bytes {
                let mut finding = PreflightFinding::new(
                    PreflightFindingCategory::DiskSpaceInsufficient,
                    db_kind,
                    "snapshot",
                    "SQLite database size exceeds the bounded preflight copy budget",
                    "ensure adequate memory/disk headroom or migrate large instances offline",
                );
                finding.logical_id = logical_id.map(str::to_owned);
                return Err(Box::new(finding));
            }
            self.copied_bytes = next_total;
        }
        Ok((size, spill_to_disk))
    }
}

pub(super) enum SnapshotError {
    Missing,
    Corrupt,
    Timeout,
    Space(Box<PreflightFinding>),
    Unreadable,
}

/// Create a bounded, consistent copy of an existing SQLite file using Online Backup.
///
/// Databases `<= 64 MiB` stay in memory; larger databases spill to a private temp directory
/// checked against free disk space and removed automatically when dropped.
/// The source file is opened read-only and is never modified.
pub(super) fn snapshot_sqlite_in_memory(
    path: &Path,
    busy_timeout_ms: u64,
    db_kind: PreflightDatabaseKind,
    logical_id: Option<&str>,
    budget: &mut PreflightBudget,
) -> Result<PreflightSnapshot, SnapshotError> {
    let Some(deadline) = budget.database_deadline() else {
        return Err(SnapshotError::Timeout);
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(SnapshotError::Unreadable),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(SnapshotError::Missing);
        }
        Err(_) => return Err(SnapshotError::Unreadable),
    }
    if crate::fs::validate_owned_file(path).is_err() {
        return Err(SnapshotError::Unreadable);
    }
    let (size, spill_to_disk) = budget
        .reserve_sqlite_bytes(path, db_kind, logical_id)
        .map_err(SnapshotError::Space)?;
    let open_path =
        crate::control_db::canonical_database_path(path).map_err(|_| SnapshotError::Unreadable)?;
    let source = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(classify_sqlite_error)?;
    let _ = source.busy_timeout(Duration::from_millis(busy_timeout_ms.min(5_000)));

    let (mut snapshot, spill_guard) = if spill_to_disk {
        let spill_parent = std::env::temp_dir();
        if let Ok((free, _)) = open_compute_host::filesystem_space(&spill_parent)
            && free < size.saturating_add(budget.limits.min_free_bytes)
        {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::DiskSpaceInsufficient,
                db_kind,
                "snapshot",
                "available temporary disk space is insufficient to snapshot this large SQLite database",
                "free temporary disk space before retrying upgrade preflight",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            return Err(SnapshotError::Space(Box::new(finding)));
        }
        let spill_dir = spill_parent.join(format!(
            "open-compute-preflight-{}",
            uuid::Uuid::now_v7().hyphenated()
        ));
        crate::fs::ensure_dir_secure(&spill_dir).map_err(|_| SnapshotError::Unreadable)?;
        let guard = SpillDirGuard(spill_dir.clone());
        let spill_db = spill_dir.join("snapshot.sqlite");
        let conn = Connection::open_with_flags(
            spill_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| SnapshotError::Unreadable)?;
        (conn, Some(guard))
    } else {
        let conn = Connection::open_in_memory().map_err(|_| SnapshotError::Unreadable)?;
        (conn, None)
    };
    {
        let backup =
            rusqlite::backup::Backup::new(&source, &mut snapshot).map_err(classify_sqlite_error)?;
        loop {
            if Instant::now() >= deadline {
                return Err(SnapshotError::Timeout);
            }
            match backup.step(BACKUP_PAGES_PER_STEP) {
                Ok(StepResult::Done) => break,
                Ok(StepResult::More) => {}
                Ok(StepResult::Busy | StepResult::Locked) => {
                    std::thread::sleep(BACKUP_RETRY_SLEEP);
                }
                Ok(_) => return Err(SnapshotError::Unreadable),
                Err(err) => return Err(classify_sqlite_error(err)),
            }
        }
    }
    snapshot
        .pragma_update(None, "foreign_keys", "ON")
        .and_then(|()| snapshot.pragma_update(None, "trusted_schema", "OFF"))
        .map_err(|_| SnapshotError::Unreadable)?;
    let quick: String = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(classify_sqlite_error)?;
    if quick != "ok" {
        return Err(SnapshotError::Corrupt);
    }
    Ok(PreflightSnapshot {
        conn: snapshot,
        _spill_guard: spill_guard,
    })
}

fn classify_sqlite_error(err: rusqlite::Error) -> SnapshotError {
    match err {
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            SnapshotError::Corrupt
        }
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            SnapshotError::Timeout
        }
        _ => SnapshotError::Unreadable,
    }
}

pub(super) fn snapshot_error_to_finding(
    err: SnapshotError,
    db_kind: PreflightDatabaseKind,
    logical_id: Option<&str>,
) -> (String, PreflightFinding) {
    match err {
        SnapshotError::Missing => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::MissingDatabase,
                db_kind,
                "snapshot",
                "expected existing database file is missing",
                "restore the missing database from a verified backup; do not reinitialize an existing instance",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            ("missing".to_owned(), finding)
        }
        SnapshotError::Corrupt => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::Corruption,
                db_kind,
                "snapshot",
                "database integrity check failed; file is corrupt or unreadable",
                "keep the original installation untouched and restore from a verified backup",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            ("corrupt".to_owned(), finding)
        }
        SnapshotError::Timeout => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::PreflightTimeout,
                db_kind,
                "snapshot",
                "database preflight exceeded the bounded snapshot deadline",
                "stop heavy writes or quiesce the instance before retrying upgrade preflight",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            ("timeout".to_owned(), finding)
        }
        SnapshotError::Space(finding) => ("blocked".to_owned(), *finding),
        SnapshotError::Unreadable => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::Corruption,
                db_kind,
                "snapshot",
                "database file could not be opened safely for read-only preflight",
                "verify file ownership, permissions, and storage health before retrying",
            );
            finding.logical_id = logical_id.map(str::to_owned);
            ("corrupt".to_owned(), finding)
        }
    }
}

pub(super) fn schema_failure_to_finding(
    failure: SchemaCheckFailure,
    db_kind: PreflightDatabaseKind,
    logical_id: Option<&str>,
    stage: &str,
    target_version: i64,
) -> PreflightFinding {
    let mut finding = match failure {
        SchemaCheckFailure::SchemaTooNew {
            on_disk,
            binary_head,
        } => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::SchemaTooNew,
                db_kind,
                stage,
                "database schema version is newer than this binary",
                "upgrade to a newer ocd release; downgrading persisted databases is not supported",
            );
            finding.current_version = Some(on_disk);
            finding.target_version = Some(binary_head);
            finding
        }
        SchemaCheckFailure::MissingHistory | SchemaCheckFailure::EmptyHistory => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::SchemaHistoryMismatch,
                db_kind,
                stage,
                "non-empty database is missing valid Refinery migration history",
                "retain the original installation and verify backups with the source version; never edit published SQL or history",
            );
            finding.target_version = Some(target_version);
            finding
        }
        SchemaCheckFailure::HistoryMismatch {
            version,
            binary_head,
        } => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::SchemaHistoryMismatch,
                db_kind,
                stage,
                "recorded migration history does not match published migrations",
                "retain the original installation and verify backups with the source version; never edit published SQL or history",
            );
            finding.current_version = version;
            finding.target_version = Some(binary_head);
            finding
        }
        SchemaCheckFailure::SchemaDrift { version } => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::SchemaHistoryMismatch,
                db_kind,
                stage,
                "database schema DDL does not match its recorded migration version",
                "retain the original installation and verify backups with the source version; never edit published SQL or history",
            );
            finding.current_version = Some(version);
            finding.target_version = Some(target_version);
            finding
        }
        SchemaCheckFailure::QueryFailed => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::Corruption,
                db_kind,
                stage,
                "database schema metadata could not be queried",
                "retain the original installation and restore from a verified backup",
            );
            finding.target_version = Some(target_version);
            finding
        }
    };
    finding.logical_id = logical_id.map(str::to_owned);
    finding
}

/// Simulate Refinery history check, pending migrations, and post-migration `quick_check` on one copy.
pub(super) fn simulate_non_control_sqlite(
    snapshot: &mut Connection,
    db_kind: PreflightDatabaseKind,
    refinery_kind: DatabaseKind,
    logical_id: &str,
) -> Result<(i64, i64), (Option<i64>, Box<PreflightFinding>)> {
    let target = schema_migrations::current_version(refinery_kind);
    let applied = match schema_migrations::inspect_history_detailed(snapshot, refinery_kind, false)
    {
        Ok(version) => version,
        Err(err) => {
            let current = match err {
                SchemaCheckFailure::SchemaTooNew { on_disk, .. } => Some(on_disk),
                SchemaCheckFailure::HistoryMismatch { version, .. } => version,
                _ => None,
            };
            return Err((
                current,
                Box::new(schema_failure_to_finding(
                    err,
                    db_kind,
                    Some(logical_id),
                    "history_verify",
                    target,
                )),
            ));
        }
    };
    if let Err(err) =
        schema_migrations::verify_schema_matches_version_detailed(snapshot, refinery_kind, applied)
    {
        return Err((
            Some(applied),
            Box::new(schema_failure_to_finding(
                err,
                db_kind,
                Some(logical_id),
                "prefix_schema_verify",
                target,
            )),
        ));
    }
    for next in schema_migrations::pending_versions(refinery_kind, applied) {
        if schema_migrations::apply_to_version(snapshot, refinery_kind, next).is_err() {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::SchemaHistoryMismatch,
                db_kind,
                "migration_apply",
                "pending database migration failed during snapshot simulation",
                "retain the original installation and inspect the reported database before upgrading",
            );
            finding.logical_id = Some(logical_id.to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            finding.rejecting_migration = Some(next);
            return Err((Some(applied), Box::new(finding)));
        }
    }
    if applied < target
        && let Err(err) = schema_migrations::verify_schema_matches_version_detailed(
            snapshot,
            refinery_kind,
            target,
        )
    {
        return Err((
            Some(applied),
            Box::new(schema_failure_to_finding(
                err,
                db_kind,
                Some(logical_id),
                "head_schema_verify",
                target,
            )),
        ));
    }
    let quick = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))
        .unwrap_or_default();
    if quick != "ok" {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::Corruption,
            db_kind,
            "post_migration_check",
            "database quick_check failed after simulated migration",
            "retain the original installation and restore from a verified backup",
        );
        finding.logical_id = Some(logical_id.to_owned());
        finding.current_version = Some(applied);
        finding.target_version = Some(target);
        return Err((Some(applied), Box::new(finding)));
    }
    Ok((applied, target))
}

/// Check legacy `scheduler.sqlite` if present and not yet imported into `control.sqlite`.
pub(super) fn check_legacy_scheduler(
    root: &Path,
    control_snapshot: &Connection,
    instance_id: Option<InstanceId>,
    busy_timeout_ms: u64,
    budget: &mut PreflightBudget,
    databases: &mut Vec<PreflightDatabaseSummary>,
    findings: &mut Vec<PreflightFinding>,
) {
    let path = root.join("scheduler.sqlite");
    if std::fs::symlink_metadata(&path).is_err() {
        return;
    }
    let already_imported = control_snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM platform_meta WHERE key='scheduler_import_v3')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false);
    if already_imported {
        return;
    }
    let target = schema_migrations::current_version(DatabaseKind::Scheduler);
    let mut snapshot = match snapshot_sqlite_in_memory(
        &path,
        busy_timeout_ms,
        PreflightDatabaseKind::Scheduler,
        Some("scheduler"),
        budget,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            let (status, finding) =
                snapshot_error_to_finding(err, PreflightDatabaseKind::Scheduler, Some("scheduler"));
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Scheduler,
                logical_id: "scheduler".to_owned(),
                current_version: None,
                target_version: Some(target),
                status,
            });
            findings.push(finding);
            return;
        }
    };
    match simulate_non_control_sqlite(
        &mut snapshot,
        PreflightDatabaseKind::Scheduler,
        DatabaseKind::Scheduler,
        "scheduler",
    ) {
        Ok((applied, target)) => {
            if let Some(expected) = instance_id {
                let owner: Option<String> = snapshot
                    .query_row(
                        "SELECT instance_id FROM scheduler_identity WHERE singleton=1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .unwrap_or(None);
                if owner
                    .as_deref()
                    .is_some_and(|stored| stored != expected.as_str())
                {
                    let mut finding = PreflightFinding::new(
                        PreflightFindingCategory::ProductIdentityMismatch,
                        PreflightDatabaseKind::Scheduler,
                        "identity_verify",
                        "legacy scheduler database belongs to a different instance",
                        "verify the data directory layout before retrying upgrade",
                    );
                    finding.logical_id = Some("scheduler".to_owned());
                    finding.current_version = Some(applied);
                    finding.target_version = Some(target);
                    findings.push(finding);
                    databases.push(PreflightDatabaseSummary {
                        kind: PreflightDatabaseKind::Scheduler,
                        logical_id: "scheduler".to_owned(),
                        current_version: Some(applied),
                        target_version: Some(target),
                        status: "rejected".to_owned(),
                    });
                    return;
                }
            }
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Scheduler,
                logical_id: "scheduler".to_owned(),
                current_version: Some(applied),
                target_version: Some(target),
                status: if applied < target {
                    "pending_migration".to_owned()
                } else {
                    "ok".to_owned()
                },
            });
        }
        Err((current, finding)) => {
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Scheduler,
                logical_id: "scheduler".to_owned(),
                current_version: current,
                target_version: Some(target),
                status: "rejected".to_owned(),
            });
            findings.push(*finding);
        }
    }
}

/// Check `observability.sqlite` when present on disk.
pub(super) fn check_observability(
    root: &Path,
    instance_id: Option<InstanceId>,
    busy_timeout_ms: u64,
    budget: &mut PreflightBudget,
    databases: &mut Vec<PreflightDatabaseSummary>,
    findings: &mut Vec<PreflightFinding>,
) {
    let path = root.join("observability.sqlite");
    if std::fs::symlink_metadata(&path).is_err() {
        return;
    }
    let target = schema_migrations::current_version(DatabaseKind::Observability);
    let mut snapshot = match snapshot_sqlite_in_memory(
        &path,
        busy_timeout_ms,
        PreflightDatabaseKind::Observability,
        Some("observability"),
        budget,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            let (status, finding) = snapshot_error_to_finding(
                err,
                PreflightDatabaseKind::Observability,
                Some("observability"),
            );
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Observability,
                logical_id: "observability".to_owned(),
                current_version: None,
                target_version: Some(target),
                status,
            });
            findings.push(finding);
            return;
        }
    };
    match simulate_non_control_sqlite(
        &mut snapshot,
        PreflightDatabaseKind::Observability,
        DatabaseKind::Observability,
        "observability",
    ) {
        Ok((applied, target)) => {
            let format: Option<String> = snapshot
                .query_row(
                    "SELECT value FROM observability_meta WHERE key='data_format'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None);
            let owner: Option<String> = snapshot
                .query_row(
                    "SELECT instance_id FROM observability_identity WHERE singleton=1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None);
            let format_ok = format.as_deref() == Some(OBSERVABILITY_DATA_FORMAT);
            let owner_ok = match (owner.as_deref(), instance_id) {
                (Some(stored), Some(expected)) => stored == expected.as_str(),
                _ => true,
            };
            if !format_ok || !owner_ok {
                let mut finding = PreflightFinding::new(
                    PreflightFindingCategory::ProductIdentityMismatch,
                    PreflightDatabaseKind::Observability,
                    "identity_verify",
                    "observability database format or instance identity is invalid",
                    "retain the original installation and restore or inspect observability storage",
                );
                finding.logical_id = Some("observability".to_owned());
                finding.current_version = Some(applied);
                finding.target_version = Some(target);
                findings.push(finding);
                databases.push(PreflightDatabaseSummary {
                    kind: PreflightDatabaseKind::Observability,
                    logical_id: "observability".to_owned(),
                    current_version: Some(applied),
                    target_version: Some(target),
                    status: "rejected".to_owned(),
                });
                return;
            }
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Observability,
                logical_id: "observability".to_owned(),
                current_version: Some(applied),
                target_version: Some(target),
                status: if applied < target {
                    "pending_migration".to_owned()
                } else {
                    "ok".to_owned()
                },
            });
        }
        Err((current, finding)) => {
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Observability,
                logical_id: "observability".to_owned(),
                current_version: current,
                target_version: Some(target),
                status: "rejected".to_owned(),
            });
            findings.push(*finding);
        }
    }
}

/// Enumerate and verify every ready KV, D1, Vectorize, and AI Search SQLite file cataloged in control.
pub(super) fn check_product_databases(
    root: &Path,
    control_snapshot: &Connection,
    instance_id: Option<InstanceId>,
    busy_timeout_ms: u64,
    budget: &mut PreflightBudget,
    databases: &mut Vec<PreflightDatabaseSummary>,
    findings: &mut Vec<PreflightFinding>,
    inventory: &mut PreflightObjectInventory,
) {
    let Some(instance) = instance_id else {
        return;
    };
    if !schema_migrations::table_exists(control_snapshot, "resources").unwrap_or(false) {
        return;
    }
    let rows = query_ready_product_resources(control_snapshot);
    for (kind, resource_id) in rows {
        if kind == "kv_namespace"
            && check_workerd_kv_namespace_if_present(
                root,
                instance,
                resource_id,
                busy_timeout_ms,
                budget,
                databases,
                findings,
            )
        {
            continue;
        }
        if kind == "d1_database"
            && check_workerd_d1_database_if_present(
                root,
                instance,
                resource_id,
                busy_timeout_ms,
                budget,
                databases,
                findings,
            )
        {
            continue;
        }
        let (product_dir, db_kind, refinery_kind) = match kind.as_str() {
            "kv_namespace" => ("kv", PreflightDatabaseKind::Kv, DatabaseKind::Kv),
            "d1_database" => ("d1", PreflightDatabaseKind::D1, DatabaseKind::D1),
            "vectorize_index" => (
                "vectorize",
                PreflightDatabaseKind::Vectorize,
                DatabaseKind::Vectorize,
            ),
            "ai_search_instance" => (
                "ai-search",
                PreflightDatabaseKind::AiSearch,
                DatabaseKind::AiSearch,
            ),
            _ => continue,
        };
        let target = schema_migrations::current_version(refinery_kind);
        let db_path = root
            .join(product_dir)
            .join(instance.to_string())
            .join(resource_id.to_string())
            .join("data.sqlite");
        if crate::fs::validate_contained(root, &db_path).is_err() {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::MissingDatabase,
                db_kind,
                "product_verify",
                "cataloged product database path escaped the data root",
                "verify data directory layout before retrying upgrade",
            );
            finding.logical_id = Some(resource_id.to_string());
            finding.affected_resources = 1;
            findings.push(finding);
            continue;
        }
        let mut snapshot = match snapshot_sqlite_in_memory(
            &db_path,
            busy_timeout_ms,
            db_kind,
            Some(&resource_id.to_string()),
            budget,
        ) {
            Ok(conn) => conn,
            Err(err) => {
                let (status, mut finding) =
                    snapshot_error_to_finding(err, db_kind, Some(&resource_id.to_string()));
                finding.affected_resources = 1;
                databases.push(PreflightDatabaseSummary {
                    kind: db_kind,
                    logical_id: resource_id.to_string(),
                    current_version: None,
                    target_version: Some(target),
                    status,
                });
                findings.push(finding);
                continue;
            }
        };
        if let Err(finding) = verify_product_identity(&snapshot, db_kind, instance, resource_id) {
            databases.push(PreflightDatabaseSummary {
                kind: db_kind,
                logical_id: resource_id.to_string(),
                current_version: None,
                target_version: Some(target),
                status: "rejected".to_owned(),
            });
            findings.push(*finding);
            continue;
        }
        match simulate_non_control_sqlite(
            &mut snapshot,
            db_kind,
            refinery_kind,
            &resource_id.to_string(),
        ) {
            Ok((applied, target)) => {
                if db_kind == PreflightDatabaseKind::D1 {
                    match check_d1_compound_select_for_preflight(
                        &snapshot,
                        &resource_id.to_string(),
                        applied,
                        target,
                    ) {
                        Ok(()) => {}
                        Err((status, finding)) => {
                            databases.push(PreflightDatabaseSummary {
                                kind: db_kind,
                                logical_id: resource_id.to_string(),
                                current_version: Some(applied),
                                target_version: Some(target),
                                status,
                            });
                            findings.push(*finding);
                            continue;
                        }
                    }
                }
                if db_kind == PreflightDatabaseKind::AiSearch
                    && let Err(finding) = collect_ai_search_refs(
                        &snapshot,
                        &resource_id.to_string(),
                        &mut inventory.immutable_references,
                    )
                {
                    databases.push(PreflightDatabaseSummary {
                        kind: db_kind,
                        logical_id: resource_id.to_string(),
                        current_version: Some(applied),
                        target_version: Some(target),
                        status: "corrupt".to_owned(),
                    });
                    findings.push(*finding);
                    continue;
                }
                databases.push(PreflightDatabaseSummary {
                    kind: db_kind,
                    logical_id: resource_id.to_string(),
                    current_version: Some(applied),
                    target_version: Some(target),
                    status: if applied < target {
                        "pending_migration".to_owned()
                    } else {
                        "ok".to_owned()
                    },
                });
            }
            Err((current, mut finding)) => {
                finding.affected_resources = 1;
                databases.push(PreflightDatabaseSummary {
                    kind: db_kind,
                    logical_id: resource_id.to_string(),
                    current_version: current,
                    target_version: Some(target),
                    status: "rejected".to_owned(),
                });
                findings.push(*finding);
            }
        }
    }
}

/// Validate a Hybrid `workerd` KV DO database when present (or lazy-empty under `kv/workerd-do`).
/// Returns `true` if handled as Hybrid KV, or `false` to fall back to legacy KV SQLite preflight.
fn check_workerd_kv_namespace_if_present(
    root: &Path,
    instance: InstanceId,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
    budget: &mut PreflightBudget,
    databases: &mut Vec<PreflightDatabaseSummary>,
    findings: &mut Vec<PreflightFinding>,
) -> bool {
    let namespace_name = crate::kv::workerd_kv_namespace_name(instance, resource_id);
    let actor_hex = crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &namespace_name);
    let do_root = crate::kv::workerd_kv_do_storage_root(root);
    let do_db_path = crate::kv::workerd_kv_actor_sqlite_path(&do_root, &actor_hex);
    let legacy_db_path = root
        .join("kv")
        .join(instance.to_string())
        .join(resource_id.to_string())
        .join("data.sqlite");

    if std::fs::symlink_metadata(&do_db_path).is_err() {
        if std::fs::symlink_metadata(&legacy_db_path).is_ok() {
            return false;
        }
        if do_root.is_dir() {
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Kv,
                logical_id: resource_id.to_string(),
                current_version: Some(1),
                target_version: Some(1),
                status: "ok".to_owned(),
            });
            return true;
        }
        return false;
    }

    if crate::fs::validate_contained(root, &do_db_path).is_err() {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::MissingDatabase,
            PreflightDatabaseKind::Kv,
            "product_verify",
            "cataloged workerd KV Durable Object path escaped the data root",
            "verify data directory layout before retrying upgrade",
        );
        finding.logical_id = Some(resource_id.to_string());
        finding.affected_resources = 1;
        findings.push(finding);
        return true;
    }

    let snapshot = match snapshot_sqlite_in_memory(
        &do_db_path,
        busy_timeout_ms,
        PreflightDatabaseKind::Kv,
        Some(&resource_id.to_string()),
        budget,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            let (status, mut finding) = snapshot_error_to_finding(
                err,
                PreflightDatabaseKind::Kv,
                Some(&resource_id.to_string()),
            );
            finding.affected_resources = 1;
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Kv,
                logical_id: resource_id.to_string(),
                current_version: None,
                target_version: Some(1),
                status,
            });
            findings.push(finding);
            return true;
        }
    };

    let blobs_root = crate::kv::workerd_kv_blobs_root(root);
    if crate::kv::verify_workerd_kv_do_preflight_snapshot(&snapshot, &blobs_root, &actor_hex)
        .is_err()
    {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::Corruption,
            PreflightDatabaseKind::Kv,
            "workerd_kv_verify",
            "workerd KV Durable Object schema or referenced external blob is missing or corrupt",
            "retain the original installation and restore from a verified backup",
        );
        finding.logical_id = Some(resource_id.to_string());
        finding.affected_resources = 1;
        databases.push(PreflightDatabaseSummary {
            kind: PreflightDatabaseKind::Kv,
            logical_id: resource_id.to_string(),
            current_version: None,
            target_version: Some(1),
            status: "corrupt".to_owned(),
        });
        findings.push(finding);
        return true;
    }

    databases.push(PreflightDatabaseSummary {
        kind: PreflightDatabaseKind::Kv,
        logical_id: resource_id.to_string(),
        current_version: Some(1),
        target_version: Some(1),
        status: "ok".to_owned(),
    });
    true
}

/// Validate a Hybrid `workerd` D1 DO database when present (or lazy-empty under `d1/workerd-do`).
/// Returns `true` if handled as Hybrid D1, or `false` to fall back to legacy D1 SQLite preflight.
fn check_workerd_d1_database_if_present(
    root: &Path,
    instance: InstanceId,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
    budget: &mut PreflightBudget,
    databases: &mut Vec<PreflightDatabaseSummary>,
    findings: &mut Vec<PreflightFinding>,
) -> bool {
    let database_name = crate::d1::workerd_d1_database_name(instance, resource_id);
    let actor_hex = crate::d1::workerd_actor_id_hex(crate::d1::D1_DO_UNIQUE_KEY, &database_name);
    let do_root = crate::d1::workerd_d1_do_storage_root(root);
    let do_db_path = crate::d1::workerd_d1_actor_sqlite_path(&do_root, &actor_hex);
    let legacy_db_path = root
        .join("d1")
        .join(instance.to_string())
        .join(resource_id.to_string())
        .join("data.sqlite");

    if std::fs::symlink_metadata(&do_db_path).is_err() {
        if std::fs::symlink_metadata(&legacy_db_path).is_ok() {
            return false;
        }
        if do_root.is_dir() {
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::D1,
                logical_id: resource_id.to_string(),
                current_version: Some(1),
                target_version: Some(1),
                status: "ok".to_owned(),
            });
            return true;
        }
        return false;
    }

    if crate::fs::validate_contained(root, &do_db_path).is_err() {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::MissingDatabase,
            PreflightDatabaseKind::D1,
            "product_verify",
            "cataloged workerd D1 Durable Object path escaped the data root",
            "verify data directory layout before retrying upgrade",
        );
        finding.logical_id = Some(resource_id.to_string());
        finding.affected_resources = 1;
        findings.push(finding);
        return true;
    }

    let snapshot = match snapshot_sqlite_in_memory(
        &do_db_path,
        busy_timeout_ms,
        PreflightDatabaseKind::D1,
        Some(&resource_id.to_string()),
        budget,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            let (status, mut finding) = snapshot_error_to_finding(
                err,
                PreflightDatabaseKind::D1,
                Some(&resource_id.to_string()),
            );
            finding.affected_resources = 1;
            databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::D1,
                logical_id: resource_id.to_string(),
                current_version: None,
                target_version: Some(1),
                status,
            });
            findings.push(finding);
            return true;
        }
    };

    if let Err((status, finding)) =
        check_d1_compound_select_for_preflight(&snapshot, &resource_id.to_string(), 1, 1)
    {
        databases.push(PreflightDatabaseSummary {
            kind: PreflightDatabaseKind::D1,
            logical_id: resource_id.to_string(),
            current_version: Some(1),
            target_version: Some(1),
            status,
        });
        findings.push(*finding);
        return true;
    }

    databases.push(PreflightDatabaseSummary {
        kind: PreflightDatabaseKind::D1,
        logical_id: resource_id.to_string(),
        current_version: Some(1),
        target_version: Some(1),
        status: "ok".to_owned(),
    });
    true
}

fn check_d1_compound_select_for_preflight(
    snapshot: &Connection,
    logical_id: &str,
    applied: i64,
    target: i64,
) -> Result<(), (String, Box<PreflightFinding>)> {
    match crate::d1::check_d1_compound_select_snapshot(snapshot) {
        Ok(report) if report.is_compatible() => Ok(()),
        Ok(report) => {
            let total = report.offenders.len();
            let offending_objects: Vec<String> = report
                .offenders
                .iter()
                .take(super::model::MAX_OFFENDING_OBJECTS)
                .map(|offender| {
                    format!(
                        "{}:{}",
                        offender.object_type,
                        sanitize_schema_object_name(&offender.name)
                    )
                })
                .collect();
            let preview = offending_objects.join(", ");
            let suffix = if total > offending_objects.len() {
                format!(", ... ({total} total)")
            } else {
                String::new()
            };
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::D1CompoundSelectLimitExceeded,
                PreflightDatabaseKind::D1,
                "d1_compound_select_verify",
                format!(
                    "D1 database schema has {total} view/trigger object(s) exceeding SQLITE_LIMIT_COMPOUND_SELECT = {} ({preview}{suffix})",
                    crate::d1::D1_TARGET_COMPOUND_SELECT_LIMIT
                ),
                "refactor the listed D1 views or triggers to use at most 5 compound SELECT terms before upgrading; the existing D1 database remains healthy and readable",
            );
            finding.logical_id = Some(logical_id.to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            finding.affected_resources = 1;
            finding.offending_objects = offending_objects;
            Err(("blocked".to_owned(), Box::new(finding)))
        }
        Err(error) if error.code() == open_compute_core::ErrorCode::D1DatabaseCorrupt => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::Corruption,
                PreflightDatabaseKind::D1,
                "d1_compound_select_verify",
                "D1 database integrity check failed at legacy compound SELECT limit",
                "retain the original installation and restore from a verified backup",
            );
            finding.logical_id = Some(logical_id.to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            finding.affected_resources = 1;
            Err(("corrupt".to_owned(), Box::new(finding)))
        }
        Err(_) => {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::PreflightTimeout,
                PreflightDatabaseKind::D1,
                "d1_compound_select_verify",
                "D1 compound SELECT compatibility check could not complete",
                "retry upgrade preflight after quiescing writes; the existing D1 database was not modified",
            );
            finding.logical_id = Some(logical_id.to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            finding.affected_resources = 1;
            Err(("blocked".to_owned(), Box::new(finding)))
        }
    }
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

fn query_ready_product_resources(control_snapshot: &Connection) -> Vec<(String, ResourceId)> {
    let Ok(mut stmt) = control_snapshot.prepare(
        "SELECT kind, id FROM resources
         WHERE state = 'ready'
           AND kind IN ('kv_namespace', 'd1_database', 'vectorize_index', 'ai_search_instance')
         ORDER BY kind, id",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows.flatten() {
        if let Ok(id) = ResourceId::from_str(&row.1) {
            out.push((row.0, id));
        }
    }
    out
}

fn verify_product_identity(
    connection: &Connection,
    kind: PreflightDatabaseKind,
    instance: InstanceId,
    resource: ResourceId,
) -> Result<(), Box<PreflightFinding>> {
    let ok = match kind {
        PreflightDatabaseKind::Kv | PreflightDatabaseKind::D1 => {
            let table = if kind == PreflightDatabaseKind::Kv {
                "kv_meta"
            } else {
                "__open_compute_meta"
            };
            let inst_ok = connection
                .query_row(
                    &format!("SELECT value FROM {table} WHERE key='instance_id'"),
                    [],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .is_ok_and(|value| value == instance.to_string().as_bytes());
            let res_ok = connection
                .query_row(
                    &format!("SELECT value FROM {table} WHERE key='resource_id'"),
                    [],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .is_ok_and(|value| value == resource.to_string().as_bytes());
            inst_ok && res_ok
        }
        PreflightDatabaseKind::Vectorize | PreflightDatabaseKind::AiSearch => {
            let table = if kind == PreflightDatabaseKind::Vectorize {
                "index_meta"
            } else {
                "instance_meta"
            };
            connection
                .query_row(
                    &format!("SELECT resource_id FROM {table} WHERE singleton=1"),
                    [],
                    |row| row.get::<_, String>(0),
                )
                .is_ok_and(|value| value == resource.to_string())
        }
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::ProductIdentityMismatch,
            kind,
            "identity_verify",
            "product database internal identity does not match the control catalog",
            "retain the original installation and restore from a verified backup",
        );
        finding.logical_id = Some(resource.to_string());
        finding.affected_resources = 1;
        Err(Box::new(finding))
    }
}

fn collect_ai_search_refs(
    snapshot: &Connection,
    logical_id: &str,
    references: &mut Vec<SnapshotImmutableReferenceV1>,
) -> Result<(), Box<PreflightFinding>> {
    let fail = |summary: &'static str| {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::Corruption,
            PreflightDatabaseKind::AiSearch,
            "ai_search_object_refs",
            summary,
            "retain the original installation and restore the AI Search database from a verified backup",
        );
        finding.logical_id = Some(logical_id.to_owned());
        finding.affected_resources = 1;
        Box::new(finding)
    };
    let mut stmt = snapshot
        .prepare(
            "SELECT DISTINCT g.object_key, g.object_sha256, g.object_size
             FROM items i JOIN item_generations g ON g.item_id = i.id
             WHERE g.generation IN (i.active_generation, i.desired_generation)
               AND g.object_key IS NOT NULL
             ORDER BY g.object_key, g.object_sha256, g.object_size",
        )
        .map_err(|_| fail("failed to query AI Search immutable object references"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|_| fail("failed to enumerate AI Search immutable object references"))?;
    for row in rows {
        let (object_key, sha, size) =
            row.map_err(|_| fail("failed to decode AI Search immutable object reference"))?;
        if sha.len() != 32 {
            return Err(fail(
                "AI Search object reference has an invalid SHA-256 digest",
            ));
        }
        let size = u64::try_from(size)
            .map_err(|_| fail("AI Search object reference has a negative size"))?;
        references.push(SnapshotImmutableReferenceV1 {
            role: "ai_search_object".to_owned(),
            object_key,
            sha256: hex::encode(sha),
            size,
        });
    }
    Ok(())
}
