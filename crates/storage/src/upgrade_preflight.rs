//! Shared read-only upgrade preflight and direct-start protection engine.
//!
//! Both CLI preflight (`__upgrade_preflight`, `ocd upgrade plan`) and storage startup
//! (`PlatformStorage::bootstrap*`) call [`preflight_data_root`] so compatibility
//! verdicts, migration simulations, and diagnostics come from one source of truth.

use crate::migrations;
use crate::schema_migrations::{self, DatabaseKind, SchemaCheckFailure};
use crate::worker_repository::LOADER_SCHEMA_VERSION;
use open_compute_core::config::DataConfig;
use open_compute_core::{
    ErrorCode, InstanceId, ObjectStorageKind, PlatformError, SnapshotImmutableReferenceV1,
};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr as _;

mod directories;
mod model;
mod products;

use directories::{check_artifact_repositories, check_durable_objects};
pub use model::{
    DEFAULT_MAX_DATABASE_DURATION, DEFAULT_MAX_PREFLIGHT_SQLITE_BYTES,
    DEFAULT_MAX_PREFLIGHT_TOTAL_BYTES, DEFAULT_MAX_TOTAL_DURATION, MAX_SAMPLE_WORKERS,
    PREFLIGHT_REPORT_SCHEMA_VERSION, PreflightAffectedWorker, PreflightDatabaseKind,
    PreflightDatabaseSummary, PreflightFinding, PreflightFindingCategory, PreflightLimits,
    PreflightObjectInventory, PreflightStatus, UpgradePreflightReport,
};
pub(crate) use products::run_sqlite_backup_with_deadline;
use products::{
    PreflightBudget, check_legacy_scheduler, check_observability, check_product_databases,
    schema_failure_to_finding, snapshot_error_to_finding, snapshot_sqlite_in_memory,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DataRootState {
    FreshEmpty,
    ExistingWithControl,
    ExistingMissingControl,
}

#[derive(Default)]
struct PreMigrationIdentity {
    instance_id: Option<InstanceId>,
    master_key_id: Option<String>,
    master_key_id_present: bool,
    last_started_version: Option<String>,
    object_backend_kind: Option<ObjectStorageKind>,
    object_authority_sha256: Option<String>,
}

/// Evaluate an instance data root read-only on consistent SQLite online-backup snapshots.
///
/// Source files are never created, locked for write, or mutated.
pub fn preflight_data_root(
    config: &DataConfig,
    limits: PreflightLimits,
) -> Result<UpgradePreflightReport, PlatformError> {
    preflight_data_root_with_env(config, limits, |name| {
        std::env::var(name)
            .ok()
            .map(open_compute_core::SecretString::new)
    })
}

/// Evaluate an instance data root read-only using an explicit secret lookup overlay.
///
/// Source files are never created, locked for write, or mutated.
pub fn preflight_data_root_with_env(
    config: &DataConfig,
    limits: PreflightLimits,
    env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
) -> Result<UpgradePreflightReport, PlatformError> {
    crate::fs::require_absolute(&config.path)?;
    let mut budget = PreflightBudget::new(limits);
    let mut report = UpgradePreflightReport {
        schema_version: PREFLIGHT_REPORT_SCHEMA_VERSION,
        binary_version: env!("CARGO_PKG_VERSION").to_owned(),
        instance_id: None,
        source_last_started_version: None,
        status: PreflightStatus::FreshEmpty,
        databases: Vec::new(),
        findings: Vec::new(),
        inventory: None,
        manifest_fingerprint: None,
        deferred_object_verification: false,
    };

    let root_state = classify_data_root(&config.path)?;
    match root_state {
        DataRootState::FreshEmpty => {
            if budget.limits.require_initialized {
                report.findings.push(PreflightFinding::new(
                    PreflightFindingCategory::MissingDatabase,
                    PreflightDatabaseKind::Control,
                    "root_inspect",
                    "control database is missing; data directory is not initialized",
                    "initialize the instance first or verify the configured [data].path",
                ));
                report.recompute_status();
            }
            return Ok(report);
        }
        DataRootState::ExistingMissingControl => {
            report.databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Control,
                logical_id: "control".to_owned(),
                current_version: None,
                target_version: Some(migrations::current_schema_version()),
                status: "missing".to_owned(),
            });
            report.findings.push(PreflightFinding::new(
                PreflightFindingCategory::MissingDatabase,
                PreflightDatabaseKind::Control,
                "root_inspect",
                "existing data directory is missing control.sqlite and must not be initialized as fresh",
                "restore control.sqlite from a verified backup before starting or upgrading",
            ));
            report.recompute_status();
            return Ok(report);
        }
        DataRootState::ExistingWithControl => {
            report.status = PreflightStatus::CompatibleInPlace;
        }
    }

    if let Err(space_finding) =
        budget.check_free_space(&config.path, PreflightDatabaseKind::Control, "root_inspect")
    {
        report.findings.push(*space_finding);
        report.recompute_status();
        return Ok(report);
    }

    let control_path = config.path.join("control.sqlite");
    let control_target = migrations::current_schema_version();
    let mut control_snapshot = match snapshot_sqlite_in_memory(
        &control_path,
        config.sqlite_busy_timeout_ms,
        PreflightDatabaseKind::Control,
        Some("control"),
        &mut budget,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            let (status, finding) =
                snapshot_error_to_finding(err, PreflightDatabaseKind::Control, Some("control"));
            report.databases.push(PreflightDatabaseSummary {
                kind: PreflightDatabaseKind::Control,
                logical_id: "control".to_owned(),
                current_version: None,
                target_version: Some(control_target),
                status,
            });
            report.findings.push(finding);
            report.recompute_status();
            return Ok(report);
        }
    };

    let identity = read_pre_migration_identity(&control_snapshot);
    report.instance_id = identity.instance_id.map(|id| id.to_string());
    report.source_last_started_version = identity.last_started_version.clone();

    check_master_key(
        config,
        &identity,
        budget.limits.require_initialized,
        &env_lookup,
        &mut report.findings,
    );

    let (control_applied, control_status) =
        simulate_control_snapshot(&mut control_snapshot, control_target, &mut report.findings);
    report.databases.push(PreflightDatabaseSummary {
        kind: PreflightDatabaseKind::Control,
        logical_id: "control".to_owned(),
        current_version: control_applied,
        target_version: Some(control_target),
        status: control_status,
    });

    // Refresh instance identity in case a pre-V9 migration or identity row became visible.
    let effective_identity = read_pre_migration_identity(&control_snapshot);
    let effective_instance_id = effective_identity.instance_id.or(identity.instance_id);
    if report.instance_id.is_none() {
        report.instance_id = effective_instance_id.map(|id| id.to_string());
    }

    let mut inventory = build_inventory(
        &control_snapshot,
        &effective_identity,
        budget.limits.system_object_prefix.as_deref(),
    );

    check_legacy_scheduler(
        &config.path,
        &control_snapshot,
        effective_instance_id,
        config.sqlite_busy_timeout_ms,
        &mut budget,
        &mut report.databases,
        &mut report.findings,
    );
    check_observability(
        &config.path,
        effective_instance_id,
        config.sqlite_busy_timeout_ms,
        &mut budget,
        &mut report.databases,
        &mut report.findings,
    );
    check_product_databases(
        &config.path,
        &control_snapshot,
        effective_instance_id,
        config.sqlite_busy_timeout_ms,
        &mut budget,
        &mut report.databases,
        &mut report.findings,
        &mut inventory,
    );
    check_durable_objects(
        &config.path,
        effective_instance_id,
        budget.limits.expected_workerd_version.as_deref(),
        &mut report.findings,
    );
    check_artifact_repositories(&config.path, &control_snapshot, &mut report.findings);

    dedup_references(&mut inventory.immutable_references);
    report.manifest_fingerprint = Some(compute_manifest_fingerprint(
        &config.path,
        &control_snapshot,
        report.instance_id.as_deref(),
        &report.databases,
    ));
    report.inventory = Some(inventory);
    report.recompute_status();
    Ok(report)
}

fn classify_data_root(root: &Path) -> Result<DataRootState, PlatformError> {
    match std::fs::symlink_metadata(root) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DataRootState::FreshEmpty);
        }
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "data directory is not accessible",
            ));
        }
        Ok(_) => {}
    }
    crate::fs::validate_root(root)?;
    let control = root.join("control.sqlite");
    if std::fs::symlink_metadata(&control).is_ok() {
        return Ok(DataRootState::ExistingWithControl);
    }
    for file in [
        "control.sqlite-wal",
        "control.sqlite-shm",
        "scheduler.sqlite",
        "scheduler.sqlite.imported",
        "observability.sqlite",
    ] {
        if std::fs::symlink_metadata(root.join(file)).is_ok() {
            return Ok(DataRootState::ExistingMissingControl);
        }
    }
    for dir in [
        "kv",
        "d1",
        "vectorize",
        "ai-search",
        "do",
        "objects",
        "operations",
    ] {
        let path = root.join(dir);
        if path.is_dir() && dir_is_non_empty(&path) {
            return Ok(DataRootState::ExistingMissingControl);
        }
    }
    let artifacts_git = root.join("artifacts").join("git");
    if artifacts_git.is_dir() && dir_is_non_empty(&artifacts_git) {
        return Ok(DataRootState::ExistingMissingControl);
    }
    let lock_path = root.join("platform.lock");
    if lock_path.is_file()
        && let Ok(bytes) = std::fs::read(&lock_path)
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && value
            .get("instance_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.is_empty())
    {
        return Ok(DataRootState::ExistingMissingControl);
    }
    Ok(DataRootState::FreshEmpty)
}

fn dir_is_non_empty(path: &Path) -> bool {
    std::fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some()
}

fn read_pre_migration_identity(connection: &Connection) -> PreMigrationIdentity {
    let mut out = PreMigrationIdentity::default();
    if schema_migrations::table_exists(connection, "instance_identity").unwrap_or(false)
        && let Ok(Some(raw)) = connection
            .query_row(
                "SELECT instance_id FROM instance_identity LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
    {
        out.instance_id = InstanceId::from_str(&raw).ok();
    }
    if schema_migrations::table_exists(connection, "platform_meta").unwrap_or(false) {
        out.master_key_id_present = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM platform_meta WHERE key = 'master_key_id')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false);
        out.master_key_id = read_meta_utf8(connection, "master_key_id");
        out.last_started_version = read_meta_utf8(connection, "last_started_version");
        if let Some(kind) = read_meta_utf8(connection, "object_backend_kind") {
            out.object_backend_kind = match kind.as_str() {
                "local" => Some(ObjectStorageKind::Local),
                "s3" => Some(ObjectStorageKind::S3),
                _ => None,
            };
        }
        if let Some(auth) = read_meta_utf8(connection, "object_authority_sha256")
            && auth != "unbound"
        {
            out.object_authority_sha256 = Some(auth);
        }
        if out.instance_id.is_none()
            && let Some(raw) = read_meta_utf8(connection, "instance_id")
        {
            out.instance_id = InstanceId::from_str(&raw).ok();
        }
    }
    out
}

fn read_meta_utf8(connection: &Connection, key: &str) -> Option<String> {
    let bytes: Vec<u8> = connection
        .query_row(
            "SELECT value FROM platform_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    String::from_utf8(bytes).ok()
}

fn check_master_key(
    config: &DataConfig,
    identity: &PreMigrationIdentity,
    _require_initialized: bool,
    env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
    findings: &mut Vec<PreflightFinding>,
) {
    let Some(expected_fingerprint) = identity.master_key_id.as_deref() else {
        if identity.instance_id.is_some() || identity.master_key_id_present {
            findings.push(PreflightFinding::new(
                PreflightFindingCategory::MasterKeyMissing,
                PreflightDatabaseKind::MasterKey,
                "master_key_verify",
                "stored instance identity is missing or has unreadable master_key_id metadata",
                "verify control database metadata or restore from a verified backup",
            ));
        }
        return;
    };
    match crate::master_key::inspect_existing_with_env(config, env_lookup) {
        Ok(key) => {
            if key.fingerprint() != expected_fingerprint {
                findings.push(PreflightFinding::new(
                    PreflightFindingCategory::MasterKeyMismatch,
                    PreflightDatabaseKind::MasterKey,
                    "master_key_verify",
                    "configured master key does not match the stored instance master key fingerprint",
                    "restore the original master key file or environment variable before upgrading",
                ));
            }
        }
        Err(err) => {
            let category = if err.code() == ErrorCode::MasterKeyMismatch {
                PreflightFindingCategory::MasterKeyMismatch
            } else {
                PreflightFindingCategory::MasterKeyMissing
            };
            findings.push(PreflightFinding::new(
                category,
                PreflightDatabaseKind::MasterKey,
                "master_key_verify",
                "configured master key is missing or unreadable for this instance",
                "provide the instance master key file or environment variable before upgrading",
            ));
        }
    }
}

fn simulate_control_snapshot(
    snapshot: &mut Connection,
    target: i64,
    findings: &mut Vec<PreflightFinding>,
) -> (Option<i64>, String) {
    let history_exists =
        schema_migrations::table_exists(snapshot, schema_migrations::HISTORY_TABLE)
            .unwrap_or(false);
    let allow_empty =
        !schema_migrations::has_application_schema_excluding_history(snapshot).unwrap_or(true);
    let applied = match schema_migrations::inspect_history_detailed(
        snapshot,
        DatabaseKind::Control,
        allow_empty,
    ) {
        Ok(version) => version,
        Err(err) => {
            let current = match err {
                SchemaCheckFailure::SchemaTooNew { on_disk, .. } => Some(on_disk),
                SchemaCheckFailure::HistoryMismatch { version, .. } => version,
                _ => None,
            };
            findings.push(schema_failure_to_finding(
                err,
                PreflightDatabaseKind::Control,
                Some("control"),
                "history_verify",
                target,
            ));
            return (current, "rejected".to_owned());
        }
    };
    if applied > 0 {
        if let Err(err) = schema_migrations::verify_schema_matches_version_detailed(
            snapshot,
            DatabaseKind::Control,
            applied,
        ) {
            findings.push(schema_failure_to_finding(
                err,
                PreflightDatabaseKind::Control,
                Some("control"),
                "prefix_schema_verify",
                target,
            ));
            return (Some(applied), "rejected".to_owned());
        }
    } else if history_exists
        && let Err(err) = schema_migrations::verify_schema_matches_version_detailed(
            snapshot,
            DatabaseKind::Control,
            0,
        )
    {
        findings.push(schema_failure_to_finding(
            err,
            PreflightDatabaseKind::Control,
            Some("control"),
            "prefix_schema_verify",
            target,
        ));
        return (Some(0), "rejected".to_owned());
    }

    let pending = schema_migrations::pending_versions(DatabaseKind::Control, applied);
    for next in pending {
        if schema_migrations::apply_to_version(snapshot, DatabaseKind::Control, next).is_err() {
            findings.push(classify_control_migration_rejection(
                snapshot, applied, target, next,
            ));
            return (Some(applied), "rejected".to_owned());
        }
    }

    if applied < target
        && let Err(err) = schema_migrations::verify_schema_matches_version_detailed(
            snapshot,
            DatabaseKind::Control,
            target,
        )
    {
        findings.push(schema_failure_to_finding(
            err,
            PreflightDatabaseKind::Control,
            Some("control"),
            "head_schema_verify",
            target,
        ));
        return (Some(applied), "rejected".to_owned());
    }

    let before_invariants = findings.len();
    check_control_post_migration_invariants(snapshot, applied, target, findings);
    let quick = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))
        .unwrap_or_default();
    if quick != "ok" {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::Corruption,
            PreflightDatabaseKind::Control,
            "post_migration_check",
            "control database quick_check failed after simulated migration",
            "retain the original installation and restore from a verified backup",
        );
        finding.current_version = Some(applied);
        finding.target_version = Some(target);
        findings.push(finding);
    }

    let status = if findings.len() > before_invariants {
        "rejected".to_owned()
    } else if applied < target {
        "pending_migration".to_owned()
    } else {
        "ok".to_owned()
    };
    (Some(applied), status)
}

fn classify_control_migration_rejection(
    snapshot: &Connection,
    applied: i64,
    target: i64,
    rejecting_version: i64,
) -> PreflightFinding {
    if matches!(rejecting_version, 14 | 15) {
        let (system_versions, tenant_versions, workers) =
            count_retained_versions_by_ownership(snapshot);
        if system_versions > 0 || tenant_versions > 0 {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::MigrationRejectedRetainedVersions,
                PreflightDatabaseKind::Control,
                "migration_apply",
                format!(
                    "control migration V{rejecting_version} rejects retained non-deleted Worker versions (system={system_versions}, tenant={tenant_versions})"
                ),
                "in-place migration is not possible across V14/V15 with retained versions; run `ocd upgrade plan` and `ocd upgrade prepare` for verified copy-based migration",
            );
            finding.logical_id = Some("control".to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            finding.rejecting_migration = Some(rejecting_version);
            finding.affected_system_versions = system_versions;
            finding.affected_tenant_versions = tenant_versions;
            finding.affected_workers = workers;
            return finding;
        }
    }
    let mut finding = PreflightFinding::new(
        PreflightFindingCategory::SchemaHistoryMismatch,
        PreflightDatabaseKind::Control,
        "migration_apply",
        format!("control migration V{rejecting_version} failed during snapshot simulation"),
        "retain the original installation and inspect the control database before retrying",
    );
    finding.logical_id = Some("control".to_owned());
    finding.current_version = Some(applied);
    finding.target_version = Some(target);
    finding.rejecting_migration = Some(rejecting_version);
    finding
}

fn count_retained_versions_by_ownership(snapshot: &Connection) -> (u64, u64, u64) {
    let has_ownership: bool = snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('workers') WHERE name = 'ownership')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_ownership {
        let total = query_u64(
            snapshot,
            "SELECT COUNT(*) FROM worker_versions WHERE deleted_at_ms IS NULL",
        );
        let workers = query_u64(
            snapshot,
            "SELECT COUNT(DISTINCT worker_id) FROM worker_versions WHERE deleted_at_ms IS NULL",
        );
        return (0, total, workers);
    }
    let system_versions = query_u64(
        snapshot,
        "SELECT COUNT(*) FROM worker_versions v
         JOIN workers w ON w.id = v.worker_id
         WHERE v.deleted_at_ms IS NULL AND w.ownership = 'system'",
    );
    let tenant_versions = query_u64(
        snapshot,
        "SELECT COUNT(*) FROM worker_versions v
         JOIN workers w ON w.id = v.worker_id
         WHERE v.deleted_at_ms IS NULL AND w.ownership != 'system'",
    );
    let workers = query_u64(
        snapshot,
        "SELECT COUNT(DISTINCT worker_id) FROM worker_versions WHERE deleted_at_ms IS NULL",
    );
    (system_versions, tenant_versions, workers)
}

fn check_control_post_migration_invariants(
    snapshot: &mut Connection,
    applied: i64,
    target: i64,
    findings: &mut Vec<PreflightFinding>,
) {
    let loader_finding = inspect_loader_schema_mismatches(snapshot, applied, target);
    let has_loader_mismatch = loader_finding.is_some();
    if let Some(finding) = loader_finding {
        findings.push(finding);
    }

    let missing_python = query_u64(
        snapshot,
        "SELECT COUNT(*) FROM worker_versions v
         WHERE v.state = 'ready' AND v.content_kind = 'worker'
           AND substr(v.main_module, -3) = '.py'
           AND NOT EXISTS (SELECT 1 FROM version_python_prepared p WHERE p.version_id = v.id)",
    );
    if missing_python > 0 {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::PythonPreparedArtifactMissing,
            PreflightDatabaseKind::Control,
            "post_invariants",
            "ready Python Worker versions are missing prepared artifacts",
            "rebuild Python prepared artifacts via copy-based migration before switching over",
        );
        finding.logical_id = Some("control".to_owned());
        finding.current_version = Some(applied);
        finding.target_version = Some(target);
        finding.affected_tenant_versions = missing_python;
        findings.push(finding);
    }

    if !has_loader_mismatch && missing_python == 0 {
        let invariant_result = snapshot
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::MigrationFailed,
                    "failed to begin preflight invariant transaction",
                )
            })
            .and_then(|tx| {
                crate::resources::backfill_public_ids(&tx)?;
                crate::workflows::reclaim_abandoned_upload_state(
                    &tx,
                    open_compute_core::wall_time_ms(),
                )?;
                migrations::run_invariants(&tx)?;
                tx.commit().map_err(|_| {
                    PlatformError::new(
                        ErrorCode::MigrationFailed,
                        "failed to commit preflight invariant transaction",
                    )
                })
            });
        if invariant_result.is_err() {
            let mut finding = PreflightFinding::new(
                PreflightFindingCategory::InvariantViolation,
                PreflightDatabaseKind::Control,
                "post_invariants",
                "control database failed post-migration structural or origin invariants",
                "retain the original installation and inspect the control database before retrying",
            );
            finding.logical_id = Some("control".to_owned());
            finding.current_version = Some(applied);
            finding.target_version = Some(target);
            findings.push(finding);
        }
    }
}

fn inspect_loader_schema_mismatches(
    snapshot: &Connection,
    applied: i64,
    target: i64,
) -> Option<PreflightFinding> {
    let mut stmt = snapshot
        .prepare(
            "SELECT w.name, v.id, v.state, v.loader_schema_version,
                    EXISTS(
                        SELECT 1 FROM worker_deployments d
                        WHERE d.id = w.active_deployment_id AND d.version_id = v.id
                    ) AS is_active
             FROM worker_versions v
             JOIN workers w ON w.id = v.worker_id
             WHERE v.state IN ('staging', 'validating', 'ready')
               AND v.loader_schema_version != ?1
             ORDER BY w.name, v.version_number, v.id",
        )
        .ok()?;
    let rows = stmt
        .query_map([LOADER_SCHEMA_VERSION], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })
        .ok()?;

    let mut found_versions = BTreeSet::new();
    let mut worker_names = BTreeSet::new();
    let mut active_count = 0_u64;
    let mut inactive_count = 0_u64;
    let mut samples = Vec::new();

    for row in rows.flatten() {
        let (worker_name, version_id, state, loader_schema_version, active) = row;
        found_versions.insert(loader_schema_version);
        worker_names.insert(worker_name.clone());
        if active {
            active_count += 1;
        } else {
            inactive_count += 1;
        }
        if samples.len() < MAX_SAMPLE_WORKERS {
            samples.push(PreflightAffectedWorker {
                worker_name,
                version_id,
                state,
                active,
                loader_schema_version,
            });
        }
    }
    let total = active_count + inactive_count;
    if total == 0 {
        return None;
    }
    let mut finding = PreflightFinding::new(
        PreflightFindingCategory::LoaderSchemaMismatch,
        PreflightDatabaseKind::Control,
        "post_invariants",
        "stored Worker loader schema is not supported by this release",
        "run `ocd upgrade plan` and `ocd upgrade prepare` to verify bundles and convert Worker metadata into the target loader schema",
    );
    finding.logical_id = Some("control".to_owned());
    finding.current_version = Some(applied);
    finding.target_version = Some(target);
    finding.found_loader_versions = found_versions.into_iter().collect();
    finding.required_loader_version = Some(LOADER_SCHEMA_VERSION);
    finding.affected_tenant_versions = total;
    finding.affected_active_versions = active_count;
    finding.affected_inactive_versions = inactive_count;
    finding.affected_workers = u64::try_from(worker_names.len()).unwrap_or(u64::MAX);
    finding.sample_workers = samples;
    Some(finding)
}

fn build_inventory(
    snapshot: &Connection,
    identity: &PreMigrationIdentity,
    system_prefix: Option<&str>,
) -> PreflightObjectInventory {
    let mut inventory = PreflightObjectInventory {
        object_backend_kind: identity.object_backend_kind,
        object_authority_sha256: identity.object_authority_sha256.clone(),
        immutable_references: Vec::new(),
        workers: query_u64_if_table(
            snapshot,
            "workers",
            "SELECT COUNT(*) FROM workers WHERE deleted_at_ms IS NULL",
        ),
        versions: query_u64_if_table(
            snapshot,
            "worker_versions",
            "SELECT COUNT(*) FROM worker_versions WHERE state != 'tombstoned'",
        ),
        kv_namespaces: query_resource_kind_count(snapshot, "kv_namespace"),
        d1_databases: query_resource_kind_count(snapshot, "d1_database"),
        r2_buckets: query_resource_kind_count(snapshot, "r2_bucket"),
        do_namespaces: query_resource_kind_count(snapshot, "do_namespace"),
        vectorize_indexes: query_resource_kind_count(snapshot, "vectorize_index"),
        ai_search_instances: query_resource_kind_count(snapshot, "ai_search_instance"),
        artifact_repositories: query_u64_if_table(
            snapshot,
            "artifact_repositories",
            "SELECT COUNT(*) FROM artifact_repositories WHERE state != 'tombstoned'",
        ),
        queues: query_u64_if_table(
            snapshot,
            "queues",
            "SELECT COUNT(*) FROM queues WHERE state != 'tombstoned'",
        ),
        workflows: query_u64_if_table(
            snapshot,
            "workflow_definitions",
            "SELECT COUNT(*) FROM workflow_definitions WHERE deleted_at_ms IS NULL",
        ),
    };
    if let Some(prefix) = system_prefix {
        collect_control_object_refs(snapshot, prefix, &mut inventory.immutable_references);
    }
    collect_backup_object_refs(snapshot, &mut inventory.immutable_references);
    inventory
}

fn collect_control_object_refs(
    snapshot: &Connection,
    system_prefix: &str,
    out: &mut Vec<SnapshotImmutableReferenceV1>,
) {
    if !system_prefix.ends_with('/') || system_prefix.contains("..") {
        return;
    }
    if schema_migrations::table_exists(snapshot, "version_object_refs").unwrap_or(false)
        && let Ok(mut stmt) = snapshot.prepare(
            "SELECT r.sha256, r.size FROM version_object_refs r
             JOIN worker_versions d ON d.id = r.version_id
             WHERE d.state != 'tombstoned'
             ORDER BY r.sha256, r.size",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })
    {
        for (digest, size) in rows.flatten() {
            push_artifact_ref(out, "version_artifact", system_prefix, &digest, size);
        }
    }
    if schema_migrations::table_exists(snapshot, "version_python_prepared").unwrap_or(false)
        && let Ok(mut stmt) = snapshot.prepare(
            "SELECT p.artifact_sha256, p.artifact_size FROM version_python_prepared p
             JOIN worker_versions d ON d.id = p.version_id
             WHERE d.state != 'tombstoned'
             ORDER BY p.artifact_sha256, p.artifact_size",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })
    {
        for (digest, size) in rows.flatten() {
            push_artifact_ref(out, "python_prepared", system_prefix, &digest, size);
        }
    }
}

fn collect_backup_object_refs(snapshot: &Connection, out: &mut Vec<SnapshotImmutableReferenceV1>) {
    for (table, role) in [("kv_backups", "kv_backup"), ("d1_backups", "d1_backup")] {
        if !schema_migrations::table_exists(snapshot, table).unwrap_or(false) {
            continue;
        }
        let sql = format!(
            "SELECT object_key, sha256, size_bytes FROM {table} WHERE state = 'ready' ORDER BY object_key"
        );
        if let Ok(mut stmt) = snapshot.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
        {
            for (object_key, digest, size) in rows.flatten() {
                if digest.len() == 32
                    && let Ok(size) = u64::try_from(size)
                {
                    if let Some(prefix) = object_key.strip_suffix("/data.sqlite") {
                        out.push(SnapshotImmutableReferenceV1 {
                            role: format!("{role}_manifest"),
                            object_key: format!("{prefix}/manifest.json"),
                            sha256: String::new(),
                            size: 0,
                        });
                    }
                    out.push(SnapshotImmutableReferenceV1 {
                        role: role.to_owned(),
                        object_key,
                        sha256: hex::encode(digest),
                        size,
                    });
                }
            }
        }
    }
}

fn push_artifact_ref(
    out: &mut Vec<SnapshotImmutableReferenceV1>,
    role: &str,
    system_prefix: &str,
    digest: &[u8],
    size: i64,
) {
    if digest.len() != 32 {
        return;
    }
    let Ok(size) = u64::try_from(size) else {
        return;
    };
    let sha256 = hex::encode(digest);
    out.push(SnapshotImmutableReferenceV1 {
        role: role.to_owned(),
        object_key: format!(
            "{system_prefix}artifacts/v1/sha256/{}/{}",
            &sha256[..2],
            &sha256[2..]
        ),
        sha256,
        size,
    });
}

fn dedup_references(references: &mut Vec<SnapshotImmutableReferenceV1>) {
    references.sort_by(|left, right| {
        left.object_key
            .cmp(&right.object_key)
            .then(left.role.cmp(&right.role))
            .then(left.sha256.cmp(&right.sha256))
    });
    references.dedup();
}

fn compute_manifest_fingerprint(
    root: &Path,
    snapshot: &Connection,
    instance_id: Option<&str>,
    databases: &[PreflightDatabaseSummary],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"open-compute/upgrade-preflight-manifest/v3\0");
    hasher.update(instance_id.unwrap_or("unknown").as_bytes());
    hasher.update(b"\0");
    for db in databases {
        hasher.update(db.kind.as_str().as_bytes());
        hasher.update(b":");
        hasher.update(db.logical_id.as_bytes());
        hasher.update(b":");
        if let Some(version) = db.current_version {
            hasher.update(version.to_le_bytes());
        }
        hasher.update(b"\0");
        if let Some(path) = database_file_path(root, instance_id, db.kind, &db.logical_id) {
            hash_sqlite_file_state(&mut hasher, &path);
        }
        hash_hybrid_sidecar_state(&mut hasher, root, instance_id, db.kind, &db.logical_id);
    }
    // Include native Durable Object storage state and KV alarm metadata.
    hash_dir_metadata(&mut hasher, b"do:", &root.join("do"));
    hash_sqlite_file_state(
        &mut hasher,
        &crate::kv::workerd_kv_alarm_metadata_path(&crate::kv::workerd_kv_do_storage_root(root)),
    );
    if schema_migrations::table_exists(snapshot, "workers").unwrap_or(false)
        && let Ok(mut stmt) = snapshot.prepare(
            "SELECT id, name, COALESCE(active_deployment_id, ''), route_generation, updated_at_ms, COALESCE(deleted_at_ms, -1)
             FROM workers ORDER BY id",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
    {
        for (id, name, active, route_generation, updated, deleted) in rows.flatten() {
            hasher.update(id.as_bytes());
            hasher.update(b":");
            hasher.update(name.as_bytes());
            hasher.update(b":");
            hasher.update(active.as_bytes());
            hasher.update(b":");
            hasher.update(route_generation.to_le_bytes());
            hasher.update(updated.to_le_bytes());
            hasher.update(deleted.to_le_bytes());
            hasher.update(b"\0");
        }
    }
    if schema_migrations::table_exists(snapshot, "worker_versions").unwrap_or(false)
        && let Ok(mut stmt) = snapshot.prepare(
            "SELECT id, state, loader_schema_version, hex(worker_code_sha256)
             FROM worker_versions WHERE state != 'tombstoned' ORDER BY id",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
    {
        for (id, state, loader, digest) in rows.flatten() {
            hasher.update(id.as_bytes());
            hasher.update(b":");
            hasher.update(state.as_bytes());
            hasher.update(b":");
            hasher.update(loader.to_le_bytes());
            hasher.update(b":");
            hasher.update(digest.as_bytes());
            hasher.update(b"\0");
        }
    }
    if schema_migrations::table_exists(snapshot, "worker_deployments").unwrap_or(false)
        && let Ok(mut stmt) =
            snapshot.prepare("SELECT id, worker_id, version_id FROM worker_deployments ORDER BY id")
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
    {
        for (id, worker_id, version_id) in rows.flatten() {
            hasher.update(id.as_bytes());
            hasher.update(b":");
            hasher.update(worker_id.as_bytes());
            hasher.update(b":");
            hasher.update(version_id.as_bytes());
            hasher.update(b"\0");
        }
    }
    if schema_migrations::table_exists(snapshot, "resources").unwrap_or(false)
        && let Ok(mut stmt) = snapshot.prepare(
            "SELECT kind, id, state, updated_at_ms FROM resources WHERE state != 'tombstoned' ORDER BY kind, id",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
    {
        for (kind, id, state, updated) in rows.flatten() {
            hasher.update(kind.as_bytes());
            hasher.update(b":");
            hasher.update(id.as_bytes());
            hasher.update(b":");
            hasher.update(state.as_bytes());
            hasher.update(updated.to_le_bytes());
            hasher.update(b"\0");
        }
    }
    hex::encode(hasher.finalize())
}

fn database_file_path(
    root: &Path,
    instance_id: Option<&str>,
    kind: PreflightDatabaseKind,
    logical_id: &str,
) -> Option<std::path::PathBuf> {
    match kind {
        PreflightDatabaseKind::Control => Some(root.join("control.sqlite")),
        PreflightDatabaseKind::Scheduler => Some(root.join("scheduler.sqlite")),
        PreflightDatabaseKind::Observability => Some(root.join("observability.sqlite")),
        PreflightDatabaseKind::Kv => {
            let instance = InstanceId::from_str(instance_id?).ok()?;
            let resource = open_compute_core::ResourceId::from_str(logical_id).ok()?;
            let ns_name = crate::kv::workerd_kv_namespace_name(instance, resource);
            let actor_hex = crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &ns_name);
            let do_db = crate::kv::workerd_kv_actor_sqlite_path(
                &crate::kv::workerd_kv_do_storage_root(root),
                &actor_hex,
            );
            if std::fs::symlink_metadata(&do_db).is_ok() {
                Some(do_db)
            } else {
                Some(root.join(format!("kv/{instance}/{resource}/data.sqlite")))
            }
        }
        PreflightDatabaseKind::D1 => {
            let instance = InstanceId::from_str(instance_id?).ok()?;
            let resource = open_compute_core::ResourceId::from_str(logical_id).ok()?;
            let db_name = crate::d1::workerd_d1_database_name(instance, resource);
            let actor_hex = crate::d1::workerd_actor_id_hex(crate::d1::D1_DO_UNIQUE_KEY, &db_name);
            let do_db = crate::d1::workerd_d1_actor_sqlite_path(
                &crate::d1::workerd_d1_do_storage_root(root),
                &actor_hex,
            );
            if std::fs::symlink_metadata(&do_db).is_ok() {
                Some(do_db)
            } else {
                Some(root.join(format!("d1/{instance}/{resource}/data.sqlite")))
            }
        }
        PreflightDatabaseKind::Vectorize => Some(root.join(format!(
            "vectorize/{}/{logical_id}/data.sqlite",
            instance_id?
        ))),
        PreflightDatabaseKind::AiSearch => Some(root.join(format!(
            "ai-search/{}/{logical_id}/data.sqlite",
            instance_id?
        ))),
        _ => None,
    }
}

fn hash_hybrid_sidecar_state(
    hasher: &mut Sha256,
    root: &Path,
    instance_id: Option<&str>,
    kind: PreflightDatabaseKind,
    logical_id: &str,
) {
    let (Some(raw_inst), Ok(resource)) = (
        instance_id,
        open_compute_core::ResourceId::from_str(logical_id),
    ) else {
        return;
    };
    let Ok(instance) = InstanceId::from_str(raw_inst) else {
        return;
    };
    match kind {
        PreflightDatabaseKind::Kv => {
            let ns_name = crate::kv::workerd_kv_namespace_name(instance, resource);
            let actor_hex = crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &ns_name);
            let blobs_dir = crate::kv::workerd_kv_blobs_root(root)
                .join(actor_hex)
                .join("b");
            hash_dir_metadata(hasher, b"kv-blobs:", &blobs_dir);
        }
        PreflightDatabaseKind::D1 => {
            let history_dir = root.join(format!("d1/{instance}/{resource}/history"));
            hash_dir_metadata(hasher, b"d1-history:", &history_dir);
        }
        _ => {}
    }
}

fn hash_dir_metadata(hasher: &mut Sha256, label: &[u8], root: &Path) {
    if !root.is_dir() {
        return;
    }
    hasher.update(label);
    let mut paths = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_or_default(|p| p.to_string_lossy().replace('\\', "/"));
                paths.push((rel, meta));
            }
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, meta) in paths {
        hasher.update(rel.as_bytes());
        hasher.update(b":");
        hasher.update(meta.len().to_le_bytes());
        if let Ok(modified) = meta.modified()
            && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            hasher.update(duration.as_nanos().to_le_bytes());
        }
        hasher.update(b"\0");
    }
}

fn hash_sqlite_file_state(hasher: &mut Sha256, path: &Path) {
    use std::io::Read as _;
    if let Ok(mut file) = std::fs::File::open(path) {
        if let Ok(meta) = file.metadata() {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified()
                && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                hasher.update(duration.as_nanos().to_le_bytes());
            }
        }
        let mut header = [0_u8; 100];
        if let Ok(read) = file.read(&mut header) {
            hasher.update(&header[..read]);
        }
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar_path = Path::new(&sidecar);
        if let Ok(meta) = std::fs::metadata(sidecar_path) {
            hasher.update(suffix.as_bytes());
            hasher.update(b":");
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified()
                && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                hasher.update(duration.as_nanos().to_le_bytes());
            }
        }
    }
}

fn query_u64(connection: &Connection, sql: &str) -> u64 {
    connection
        .query_row(sql, [], |row| row.get::<_, i64>(0))
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0)
}

fn query_u64_if_table(connection: &Connection, table: &str, sql: &str) -> u64 {
    if schema_migrations::table_exists(connection, table).unwrap_or(false) {
        query_u64(connection, sql)
    } else {
        0
    }
}

fn query_resource_kind_count(connection: &Connection, kind: &str) -> u64 {
    if !schema_migrations::table_exists(connection, "resources").unwrap_or(false) {
        return 0;
    }
    connection
        .query_row(
            "SELECT COUNT(*) FROM resources WHERE kind = ?1 AND state != 'tombstoned'",
            [kind],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0)
}
