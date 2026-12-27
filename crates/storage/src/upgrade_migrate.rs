//! Verified offline copy-based migration from historical data roots into a clean staging root.

use crate::control_db::ControlDb;
use crate::migrations;
use crate::schema_migrations::{self, DatabaseKind};
use crate::upgrade_preflight::{PreflightLimits, PreflightStatus, preflight_data_root_with_env};
use crate::worker_repository::{LOADER_SCHEMA_VERSION, PythonPreparedArtifactRecord};
use open_compute_core::config::DataConfig;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, VersionId, WorkerId};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

mod products;

use products::{
    ProductMigrationTotals, copy_and_verify_artifacts, copy_and_verify_durable_objects,
    copy_and_verify_local_objects, copy_and_verify_observability,
    copy_and_verify_product_databases, copy_local_keys, estimate_directory_bytes, migration_err,
    sqlite_online_backup_to_file, sync_tree,
};

/// Verified conversion plan for one legacy Worker version (loader schema 1..=3 -> 4).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionConversionOverride {
    /// Preserved immutable Version identifier.
    pub version_id: VersionId,
    /// Verified source Loader schema version (`1`, `2`, or `3`).
    pub source_loader_schema_version: u32,
    /// Verified original `worker_code_sha256` from the source control DB.
    pub source_worker_code_sha256: [u8; 32],
    /// Newly computed decoupled `worker_code_sha256` for schema 4.
    pub target_worker_code_sha256: [u8; 32],
    /// Timestamp when conversion is recorded in `version_legacy_digests`.
    pub converted_at_ms: i64,
    /// Optional rebuilt Python prepared artifact for converted Python Workers.
    pub updated_python_prepared: Option<PythonPreparedArtifactRecord>,
}

/// Summary of one retained legacy Worker version discovered in a source control database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyVersionRow {
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning Worker identity.
    pub worker_id: WorkerId,
    /// Worker display slug.
    pub worker_name: String,
    /// Immutable Version identifier.
    pub version_id: VersionId,
    /// Lifecycle state (`staging`, `validating`, or `ready`).
    pub state: String,
    /// Stored Loader schema version on the source row.
    pub loader_schema_version: u32,
    /// Stored `worker_code_sha256` bytes on the source row.
    pub worker_code_sha256: [u8; 32],
}

/// Inputs for [`migrate_data_root_to_staging`].
#[derive(Clone, Debug)]
pub struct CopyMigrationRequest {
    /// Existing source instance data directory (opened strictly read-only).
    pub source_data_dir: PathBuf,
    /// Nonexistent or empty staging directory for the target root.
    pub staged_target_dir: PathBuf,
    /// Configured master key path for verification (never logged).
    pub master_key_file: PathBuf,
    /// Optional master key environment variable name.
    pub master_key_env: Option<String>,
    /// SQLite busy timeout in milliseconds.
    pub busy_timeout_ms: u64,
    /// Minimum required free space floor in bytes on the staging filesystem.
    pub min_free_bytes: u64,
    /// Optional expected workerd version for Durable Object format verification.
    pub expected_workerd_version: Option<String>,
    /// Verified conversions keyed by `VersionId` for every retained legacy tenant version.
    pub version_conversions: HashMap<VersionId, VersionConversionOverride>,
    /// Unix millisecond timestamp for audit/conversion metadata.
    pub now_ms: i64,
}

/// Secret-free parity verification summary emitted after staging completes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyMigrationVerification {
    /// Preserved instance identity.
    pub instance_id: String,
    /// Source control DB Refinery version before migration.
    pub source_control_version: i64,
    /// Target control DB Refinery version after migration.
    pub target_control_version: i64,
    /// Legacy system Dashboard versions removed during takeover.
    pub dropped_system_dashboard_versions: u64,
    /// Tenant versions converted to the target Loader schema and recorded in `version_legacy_digests`.
    pub converted_tenant_versions: u64,
    /// Preserved live tenant Workers.
    pub preserved_workers: u64,
    /// Preserved non-tombstoned tenant versions.
    pub preserved_versions: u64,
    /// Preserved deployment history rows.
    pub preserved_deployments: u64,
    /// Preserved KV namespaces.
    pub preserved_kv_namespaces: u64,
    /// Preserved KV keys verified by digest parity.
    pub preserved_kv_keys: u64,
    /// Preserved D1 databases.
    pub preserved_d1_databases: u64,
    /// Preserved D1 tenant tables verified by name and row count.
    pub preserved_d1_tables: u64,
    /// Preserved D1 tenant rows.
    pub preserved_d1_rows: u64,
    /// Preserved Vectorize indexes.
    pub preserved_vectorize_indexes: u64,
    /// Preserved AI Search instances.
    pub preserved_ai_search_instances: u64,
    /// Preserved Cloudflare Artifacts bare Git repositories.
    pub preserved_artifact_repos: u64,
    /// Preserved Durable Object files verified by SHA-256.
    pub preserved_do_files: u64,
    /// Preserved local object files verified by SHA-256.
    pub preserved_local_objects: u64,
    /// Source manifest fingerprint recorded at migration start.
    pub source_manifest_fingerprint: String,
    /// Target manifest fingerprint verified on the staged root.
    pub target_manifest_fingerprint: String,
}

/// Read-only discovery of all retained non-system Worker versions whose Loader schema != current head.
pub fn list_legacy_versions(
    source_data_dir: &Path,
    busy_timeout_ms: u64,
) -> Result<Vec<LegacyVersionRow>, PlatformError> {
    let control_path = source_data_dir.join("control.sqlite");
    crate::fs::validate_owned_file(&control_path)?;
    let open_path = crate::control_db::canonical_database_path(&control_path)?;
    let source = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to open source control database"))?;
    source
        .busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure source control timeout"))?;

    let mut snapshot = Connection::open_in_memory()
        .map_err(|_| migration_err("failed to create in-memory source control snapshot"))?;
    crate::upgrade_preflight::run_sqlite_backup_with_deadline(
        &source,
        &mut snapshot,
        Duration::from_secs(120),
        "failed to copy source control snapshot",
    )?;
    let instance_id = read_instance_id(&snapshot)?;
    let has_ownership: bool = snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('workers') WHERE name = 'ownership')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let sql = if has_ownership {
        "SELECT w.id, w.name, v.id, v.state, v.loader_schema_version, v.worker_code_sha256
         FROM worker_versions v
         JOIN workers w ON w.id = v.worker_id
         WHERE NOT (w.ownership = 'system' AND w.name = 'open-compute-dashboard')
           AND v.state IN ('staging', 'validating', 'ready')
           AND v.loader_schema_version != ?1
         ORDER BY w.name, v.version_number, v.id"
    } else {
        "SELECT w.id, w.name, v.id, v.state, v.loader_schema_version, v.worker_code_sha256
         FROM worker_versions v
         JOIN workers w ON w.id = v.worker_id
         WHERE v.state IN ('staging', 'validating', 'ready')
           AND v.loader_schema_version != ?1
         ORDER BY w.name, v.version_number, v.id"
    };
    let mut stmt = snapshot
        .prepare(sql)
        .map_err(|_| migration_err("failed to query legacy Worker versions"))?;
    let rows = stmt
        .query_map([LOADER_SCHEMA_VERSION], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })
        .map_err(|_| migration_err("failed to read legacy Worker versions"))?;
    let mut out = Vec::new();
    for row in rows {
        let (worker_id, worker_name, version_id, state, loader, digest) =
            row.map_err(|_| migration_err("failed to decode legacy Worker version"))?;
        out.push(LegacyVersionRow {
            instance_id,
            worker_id: WorkerId::from_str(&worker_id)
                .map_err(|_| migration_err("invalid worker_id in source control database"))?,
            worker_name,
            version_id: VersionId::from_str(&version_id)
                .map_err(|_| migration_err("invalid version_id in source control database"))?,
            state,
            loader_schema_version: u32::try_from(loader)
                .map_err(|_| migration_err("invalid loader_schema_version in source DB"))?,
            worker_code_sha256: digest
                .try_into()
                .map_err(|_| migration_err("invalid worker_code_sha256 in source DB"))?,
        });
    }
    Ok(out)
}

/// Complete read-only source version snapshot and optional product declarations for R6 §1 conversion.
pub struct SourceVersionForConversion {
    /// Historical version snapshot loaded from a consistent SQLite online-backup snapshot.
    pub snapshot: crate::worker_repository::VersionSnapshot,
    /// Immutable Cloudflare Artifacts bindings (empty for pre-V18 schemas).
    pub artifact_bindings: Vec<crate::cloudflare_artifacts::VersionArtifactBindingRecord>,
    /// Immutable Container declarations (empty for pre-V16 schemas).
    pub container_declarations: Vec<crate::containers::VersionContainerDeclaration>,
    /// Optional immutable Cron configuration for Worker versions.
    pub cron_config: Option<crate::cron::CronVersionConfig>,
}

/// Snapshot `<source_data_dir>/control.sqlite` read-only via SQLite online backup into
/// `snapshot_dir` and load one retained legacy version safely across V13..V28 schemas
/// (tolerating missing V14/V16/V18 tables).
pub fn load_source_version_for_conversion(
    source_data_dir: &Path,
    snapshot_dir: &Path,
    busy_timeout_ms: u64,
    instance_id: InstanceId,
    worker_id: WorkerId,
    version_id: VersionId,
) -> Result<SourceVersionForConversion, PlatformError> {
    crate::fs::require_absolute(snapshot_dir)?;
    crate::fs::ensure_dir_secure(snapshot_dir)?;
    let token = uuid::Uuid::now_v7().hyphenated().to_string();
    let snapshot_path = snapshot_dir.join(format!(".conversion-snapshot-{token}.sqlite"));
    sqlite_online_backup_to_file(
        &source_data_dir.join("control.sqlite"),
        &snapshot_path,
        busy_timeout_ms,
    )?;
    let result = (|| -> Result<SourceVersionForConversion, PlatformError> {
        let db = ControlDb::open_readonly(&snapshot_path, busy_timeout_ms)?;
        let (snapshot, has_artifacts, has_containers, has_cron) = db.with_read(|conn| {
            let snapshot = crate::worker_repository::version_snapshot_historical_conn(
                conn,
                instance_id,
                worker_id,
                version_id,
            )?;
            let has_artifacts = schema_migrations::table_exists(conn, "version_artifact_bindings")?;
            let has_containers = schema_migrations::table_exists(conn, "version_containers")?;
            let has_cron = schema_migrations::table_exists(conn, "version_cron_configs")?;
            Ok((snapshot, has_artifacts, has_containers, has_cron))
        })?;
        let artifact_bindings = if has_artifacts {
            crate::cloudflare_artifacts::CloudflareArtifactsRepository::new(&db)
                .version_bindings(version_id)?
        } else {
            Vec::new()
        };
        let container_declarations = if has_containers {
            crate::containers::ContainerAuthority::new(&db)
                .version_declarations(instance_id, version_id)?
        } else {
            Vec::new()
        };
        let cron_config = if has_cron
            && snapshot.version.content_kind == crate::worker_repository::VersionContentKind::Worker
        {
            Some(crate::cron::CronRepository::new(&db).version_config(version_id)?)
        } else {
            None
        };
        Ok(SourceVersionForConversion {
            snapshot,
            artifact_bindings,
            container_declarations,
            cron_config,
        })
    })();
    let _ = std::fs::remove_file(&snapshot_path);
    let _ =
        std::fs::remove_file(snapshot_dir.join(format!(".conversion-snapshot-{token}.sqlite-wal")));
    let _ =
        std::fs::remove_file(snapshot_dir.join(format!(".conversion-snapshot-{token}.sqlite-shm")));
    result
}

/// Perform a verified copy-based migration from `source_data_dir` into an isolated staging root.
///
/// The source root is never modified. If any check fails, the caller retains the untouched source.
pub fn migrate_data_root_to_staging(
    request: &CopyMigrationRequest,
) -> Result<CopyMigrationVerification, PlatformError> {
    migrate_data_root_to_staging_with_env(request, |name| {
        std::env::var(name)
            .ok()
            .map(open_compute_core::SecretString::new)
    })
}

/// Perform a verified copy-based migration using an explicit secret lookup overlay.
///
/// The source root is never modified. If any check fails, the caller retains the untouched source.
pub fn migrate_data_root_to_staging_with_env(
    request: &CopyMigrationRequest,
    env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
) -> Result<CopyMigrationVerification, PlatformError> {
    crate::fs::require_absolute(&request.source_data_dir)?;
    crate::fs::require_absolute(&request.staged_target_dir)?;
    crate::fs::validate_root(&request.source_data_dir)?;
    prepare_empty_staging_root(&request.staged_target_dir)?;

    let estimated_bytes = estimate_directory_bytes(&request.source_data_dir)?;
    check_staging_disk_space(
        &request.staged_target_dir,
        estimated_bytes,
        request.min_free_bytes,
    )?;

    // Capture source preflight fingerprint (read-only) before copying.
    let source_data_cfg = DataConfig {
        path: request.source_data_dir.clone(),
        master_key_file: request.master_key_file.clone(),
        master_key_env: request.master_key_env.clone(),
        free_space_soft_bytes: 0,
        free_space_hard_bytes: 0,
        sqlite_busy_timeout_ms: request.busy_timeout_ms,
    };
    let source_preflight = preflight_data_root_with_env(
        &source_data_cfg,
        PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            expected_workerd_version: request.expected_workerd_version.clone(),
            ..PreflightLimits::default()
        },
        &env_lookup,
    )?;
    if matches!(
        source_preflight.status,
        PreflightStatus::Corrupt | PreflightStatus::Blocked
    ) {
        return Err(source_preflight.to_platform_error().unwrap_or_else(|| {
            migration_err("source data root failed preflight before migration")
        }));
    }
    let source_manifest_fingerprint = source_preflight
        .manifest_fingerprint
        .clone()
        .unwrap_or_default();

    // 1. Copy source control.sqlite to a temporary consistent snapshot inside staging.
    let source_control_snapshot = request
        .staged_target_dir
        .join(".source-control-snapshot.sqlite");
    sqlite_online_backup_to_file(
        &request.source_data_dir.join("control.sqlite"),
        &source_control_snapshot,
        request.busy_timeout_ms,
    )?;

    let result = migrate_control_and_products_with_env(
        request,
        &source_control_snapshot,
        &source_manifest_fingerprint,
        &env_lookup,
    );
    let _ = std::fs::remove_file(&source_control_snapshot);
    let _ = std::fs::remove_file(
        request
            .staged_target_dir
            .join(".source-control-snapshot.sqlite-wal"),
    );
    let _ = std::fs::remove_file(
        request
            .staged_target_dir
            .join(".source-control-snapshot.sqlite-shm"),
    );
    result
}

fn migrate_control_and_products_with_env(
    request: &CopyMigrationRequest,
    source_control_snapshot: &Path,
    source_manifest_fingerprint: &str,
    env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
) -> Result<CopyMigrationVerification, PlatformError> {
    let src_conn = Connection::open_with_flags(
        crate::control_db::canonical_database_path(source_control_snapshot)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to inspect source control snapshot"))?;
    let source_control_version =
        schema_migrations::inspect_history_detailed(&src_conn, DatabaseKind::Control, false)
            .map_err(schema_migrations::SchemaCheckFailure::into_platform_error)?;
    let instance_id = read_instance_id(&src_conn)?;
    let source_parity = capture_control_parity(&src_conn)?;
    drop(src_conn);

    // 2. Initialize brand-new target control.sqlite at current embedded head (V28).
    let target_control_path = request.staged_target_dir.join("control.sqlite");
    let target_control_db = ControlDb::open(&target_control_path, request.busy_timeout_ms)?;
    let target_control_version = migrations::current_schema_version();
    target_control_db
        .with_connection_mut(|conn| schema_migrations::migrate(conn, DatabaseKind::Control))?;

    // 3. Copy authoritative control tables into target control.sqlite, dropping system Dashboard,
    //    applying V20/V22 data transforms, and applying verified Worker version conversions.
    let (dropped_system_dashboard_versions, converted_tenant_versions) =
        copy_control_tables_verified(
            &target_control_db,
            source_control_snapshot,
            source_control_version,
            &request.version_conversions,
        )?;

    // 4. Import legacy scheduler.sqlite if present in source and not yet imported.
    let legacy_scheduler_src = request.source_data_dir.join("scheduler.sqlite");
    if legacy_scheduler_src.exists() {
        let already_imported = target_control_db.with_read(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM platform_meta WHERE key='scheduler_import_v3')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| migration_err("failed to inspect scheduler import marker"))
        })?;
        if !already_imported {
            let staged_scheduler = request.staged_target_dir.join("scheduler.sqlite");
            sqlite_online_backup_to_file(
                &legacy_scheduler_src,
                &staged_scheduler,
                request.busy_timeout_ms,
            )?;
            crate::scheduler_import::import_with_version_conversions(
                &target_control_db,
                &request.staged_target_dir,
                request.busy_timeout_ms,
                instance_id,
                &request.version_conversions,
            )?;
        }
    }

    // 5. Verify control parity between source (minus system Dashboard) and target.
    let target_parity = target_control_db.with_read(capture_control_parity)?;
    verify_control_parity(&source_parity, &target_parity, &request.version_conversions)?;

    // 6. Migrate & verify observability, product SQLite DBs, DO, Artifacts, local objects, keys.
    let mut totals = ProductMigrationTotals::default();
    copy_and_verify_observability(
        &request.source_data_dir,
        &request.staged_target_dir,
        instance_id,
        request.busy_timeout_ms,
    )?;
    target_control_db.with_read(|conn| {
        copy_and_verify_product_databases(
            &request.source_data_dir,
            &request.staged_target_dir,
            conn,
            instance_id,
            request.now_ms,
            request.busy_timeout_ms,
            &mut totals,
        )?;
        copy_and_verify_artifacts(
            &request.source_data_dir,
            &request.staged_target_dir,
            conn,
            &mut totals,
        )
    })?;
    copy_and_verify_durable_objects(
        &request.source_data_dir,
        &request.staged_target_dir,
        instance_id,
        request.expected_workerd_version.as_deref(),
        &mut totals,
    )?;
    copy_and_verify_local_objects(
        &request.source_data_dir,
        &request.staged_target_dir,
        &mut totals,
    )?;
    copy_local_keys(&request.source_data_dir, &request.staged_target_dir)?;

    drop(target_control_db);

    // 7. Recreate non-authoritative local layout and fsync the staged tree.
    crate::data_dir::initialize_restored_layout(&request.staged_target_dir)?;
    sync_tree(&request.staged_target_dir)?;

    // 8. Run shared read-only preflight on the staged root and require CompatibleInPlace.
    let staged_master_key = remap_master_key_for_staging(
        &request.source_data_dir,
        &request.staged_target_dir,
        &request.master_key_file,
    );
    let staged_cfg = DataConfig {
        path: request.staged_target_dir.clone(),
        master_key_file: staged_master_key,
        master_key_env: request.master_key_env.clone(),
        free_space_soft_bytes: 0,
        free_space_hard_bytes: 0,
        sqlite_busy_timeout_ms: request.busy_timeout_ms,
    };
    let target_preflight = preflight_data_root_with_env(
        &staged_cfg,
        PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            expected_workerd_version: request.expected_workerd_version.clone(),
            ..PreflightLimits::default()
        },
        env_lookup,
    )?;
    if target_preflight.status != PreflightStatus::CompatibleInPlace {
        return Err(target_preflight.to_platform_error().unwrap_or_else(|| {
            migration_err("staged target root failed post-migration preflight")
        }));
    }
    crate::kv::cleanup_staged_workerd_kv_wal_sidecars(&request.staged_target_dir)?;
    crate::d1::cleanup_staged_workerd_d1_wal_sidecars(&request.staged_target_dir)?;

    Ok(CopyMigrationVerification {
        instance_id: instance_id.to_string(),
        source_control_version,
        target_control_version,
        dropped_system_dashboard_versions,
        converted_tenant_versions,
        preserved_workers: u64::try_from(target_parity.worker_ids.len()).unwrap_or(0),
        preserved_versions: u64::try_from(target_parity.version_ids.len()).unwrap_or(0),
        preserved_deployments: u64::try_from(target_parity.deployments.len()).unwrap_or(0),
        preserved_kv_namespaces: totals.kv_namespaces,
        preserved_kv_keys: totals.kv_keys,
        preserved_d1_databases: totals.d1_databases,
        preserved_d1_tables: totals.d1_tables,
        preserved_d1_rows: totals.d1_rows,
        preserved_vectorize_indexes: totals.vectorize_indexes,
        preserved_ai_search_instances: totals.ai_search_instances,
        preserved_artifact_repos: totals.artifact_repos,
        preserved_do_files: totals.do_files,
        preserved_local_objects: totals.local_objects,
        source_manifest_fingerprint: source_manifest_fingerprint.to_owned(),
        target_manifest_fingerprint: target_preflight.manifest_fingerprint.unwrap_or_default(),
    })
}

fn copy_control_tables_verified(
    target_db: &ControlDb,
    source_snapshot: &Path,
    source_control_version: i64,
    conversions: &HashMap<VersionId, VersionConversionOverride>,
) -> Result<(u64, u64), PlatformError> {
    let source_str = source_snapshot
        .to_str()
        .ok_or_else(|| migration_err("source snapshot path is not valid UTF-8"))?;
    target_db
        .with_connection_mut(|conn| {
            // Disable FK enforcement only during bulk ordered copy; verified before commit via
            // PRAGMA foreign_key_check + full head schema signature + run_invariants + quick_check.
            conn.pragma_update(None, "foreign_keys", "OFF")
                .map_err(|_| migration_err("failed to suspend foreign keys for control copy"))?;
            conn.execute("ATTACH DATABASE ?1 AS src_ctrl", [source_str])
                .map_err(|_| migration_err("failed to attach source control snapshot"))?;

            let copy_result = (|| -> Result<(u64, u64), PlatformError> {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Exclusive)
                    .map_err(|_| migration_err("failed to begin control copy transaction"))?;

                let triggers = read_all_triggers(&tx)?;
                for (name, _) in &triggers {
                    tx.execute_batch(&format!("DROP TRIGGER main.\"{name}\";"))
                        .map_err(|_| {
                            migration_err("failed to suspend control triggers for copy")
                        })?;
                }

                let src_tables = list_user_tables(&tx, "src_ctrl")?;
                let dst_tables = list_user_tables(&tx, "main")?;
                let has_ownership = table_has_column(&tx, "src_ctrl", "workers", "ownership")?;
                let dropped_dashboard_versions: u64 = if has_ownership {
                    tx.query_row(
                        "SELECT COUNT(*) FROM src_ctrl.worker_versions
                     WHERE worker_id IN (
                       SELECT id FROM src_ctrl.workers
                       WHERE ownership = 'system' AND name = 'open-compute-dashboard'
                     )",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .ok()
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0)
                } else {
                    0
                };

                for table in &dst_tables {
                    if !src_tables.contains(table) {
                        continue;
                    }
                    // Pre-V22 queue_consumers / cron_activations / scheduler projection tables
                    // require V22 reconciliation against workers.active_deployment_id after base tables copy.
                    if source_control_version < 22
                        && matches!(
                            table.as_str(),
                            "queue_consumers"
                                | "queue_consumer_state"
                                | "cron_activations"
                                | "cron_schedules"
                                | "cron_runs"
                        )
                    {
                        continue;
                    }
                    copy_single_control_table(&tx, table, has_ownership, source_control_version)?;
                }

                if source_control_version < 22 {
                    apply_pre_v22_queue_cron_transforms(&tx, &src_tables)?;
                }

                let converted = apply_verified_version_conversions(&tx, conversions)?;

                for (_, sql) in &triggers {
                    tx.execute_batch(sql).map_err(|_| {
                        migration_err("failed to restore control triggers after copy")
                    })?;
                }

                let fk_violation = tx
                    .query_row("PRAGMA main.foreign_key_check", [], |_| Ok(()))
                    .optional()
                    .map_err(|_| migration_err("failed to run post-copy foreign_key_check"))?;
                if fk_violation.is_some() {
                    return Err(migration_err(
                        "copied control database failed foreign key verification",
                    ));
                }
                schema_migrations::verify_schema_matches_version_detailed(
                    &tx,
                    DatabaseKind::Control,
                    migrations::current_schema_version(),
                )
                .map_err(schema_migrations::SchemaCheckFailure::into_platform_error)?;
                crate::resources::backfill_public_ids(&tx)?;
                crate::workflows::reclaim_abandoned_upload_state(
                    &tx,
                    open_compute_core::wall_time_ms(),
                )?;
                migrations::run_invariants(&tx)?;
                tx.commit()
                    .map_err(|_| migration_err("failed to commit migrated control database"))?;
                Ok((dropped_dashboard_versions, converted))
            })();

            let _ = conn.execute_batch("DETACH DATABASE src_ctrl;");
            conn.pragma_update(None, "foreign_keys", "ON")
                .map_err(|_| migration_err("failed to restore foreign keys after control copy"))?;
            copy_result
        })
        .and_then(|counts| {
            target_db.quick_check()?;
            Ok(counts)
        })
}

fn read_all_triggers(
    tx: &rusqlite::Transaction<'_>,
) -> Result<Vec<(String, String)>, PlatformError> {
    let mut stmt = tx
        .prepare("SELECT name, sql FROM main.sqlite_master WHERE type='trigger' AND sql IS NOT NULL ORDER BY name")
        .map_err(|_| migration_err("failed to inspect target control triggers"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| migration_err("failed to read target control triggers"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect target control triggers"))
}

fn list_user_tables(
    tx: &rusqlite::Transaction<'_>,
    schema: &str,
) -> Result<BTreeSet<String>, PlatformError> {
    let sql = format!(
        "SELECT name FROM {schema}.sqlite_master
         WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name != 'refinery_schema_history'
         ORDER BY name"
    );
    let mut stmt = tx
        .prepare(&sql)
        .map_err(|_| migration_err("failed to inspect control database tables"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to read control database table names"))?;
    rows.collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| migration_err("failed to collect control database table names"))
}

fn table_columns(
    tx: &rusqlite::Transaction<'_>,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, PlatformError> {
    let sql = format!("PRAGMA {schema}.table_info(\"{table}\")");
    let mut stmt = tx
        .prepare(&sql)
        .map_err(|_| migration_err("failed to inspect control table columns"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|_| migration_err("failed to read control table columns"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect control table columns"))
}

fn table_has_column(
    tx: &rusqlite::Transaction<'_>,
    schema: &str,
    table: &str,
    column: &str,
) -> Result<bool, PlatformError> {
    Ok(table_columns(tx, schema, table)?
        .iter()
        .any(|c| c == column))
}

fn copy_single_control_table(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    has_ownership: bool,
    source_control_version: i64,
) -> Result<(), PlatformError> {
    let dst_cols = table_columns(tx, "main", table)?;
    let src_cols: BTreeSet<String> = table_columns(tx, "src_ctrl", table)?.into_iter().collect();

    let mut insert_cols = Vec::new();
    let mut select_exprs = Vec::new();
    for col in &dst_cols {
        if src_cols.contains(col) {
            insert_cols.push(format!("\"{col}\""));
            select_exprs.push(format!("s.\"{col}\""));
        } else if table == "worker_host_routes" && col == "transport" {
            insert_cols.push("\"transport\"".to_owned());
            select_exprs.push(
                "CASE s.exposure WHEN 'local' THEN 'local_http' ELSE 'managed_gateway' END"
                    .to_owned(),
            );
        }
    }
    if insert_cols.is_empty() {
        return Ok(());
    }

    let base_filter = if has_ownership {
        system_dashboard_exclusion_clause(table)
    } else {
        ""
    };
    let filter = if table == "control_idempotency" && source_control_version < 20 {
        if base_filter.is_empty() {
            " WHERE s.state != 'failed'".to_owned()
        } else {
            format!("{base_filter} AND s.state != 'failed'")
        }
    } else {
        base_filter.to_owned()
    };
    let sql = format!(
        "INSERT OR REPLACE INTO main.\"{table}\" ({}) SELECT {} FROM src_ctrl.\"{table}\" s{filter}",
        insert_cols.join(", "),
        select_exprs.join(", "),
    );
    tx.execute(&sql, [])
        .map_err(|_| migration_err("failed to copy authoritative control table rows"))?;
    Ok(())
}

/// Apply V22 queue consumer and cron activation transforms for pre-V22 source control DBs.
fn apply_pre_v22_queue_cron_transforms(
    tx: &rusqlite::Transaction<'_>,
    src_tables: &BTreeSet<String>,
) -> Result<(), PlatformError> {
    if src_tables.contains("queue_consumers") {
        tx.execute_batch(
            "INSERT INTO main.queue_consumers
             (id, queue_id, worker_id, declaration_id, version_id, consumer_generation,
              state, created_at_ms, updated_at_ms)
             SELECT c.id, c.queue_id, c.worker_id,
                    CASE WHEN d.origin='api' AND c.version_id=p.version_id THEN c.declaration_id
                         ELSE COALESCE(desired.id, c.declaration_id) END,
                    COALESCE(desired.version_id, c.version_id),
                    c.consumer_generation,
                    CASE WHEN c.state='paused'
                           OR c.availability_code='QUEUE_CONSUMER_DRAINING_PAUSED'
                           OR q.delivery_paused THEN 'paused'
                         ELSE 'active' END,
                    c.created_at_ms, c.updated_at_ms
             FROM src_ctrl.queue_consumers c
             JOIN main.version_queue_consumers d ON d.id = c.declaration_id
             JOIN main.workers w ON w.id = c.worker_id
             JOIN main.worker_deployments p ON p.id = w.active_deployment_id
             JOIN main.queues q ON q.id = c.queue_id
             LEFT JOIN main.version_queue_consumers desired
               ON desired.version_id = p.version_id
              AND desired.queue_id = c.queue_id
              AND desired.origin = 'version'
             WHERE c.state NOT IN ('deleting', 'tombstoned')
               AND (desired.id IS NOT NULL OR (d.origin='api' AND c.version_id=p.version_id));",
        )
        .map_err(|_| migration_err("failed to transform pre-V22 queue_consumers"))?;
    }

    if src_tables.contains("queue_consumer_state") {
        tx.execute_batch(
            "INSERT INTO main.queue_consumer_state
             (consumer_id, queue_id, consumer_generation, version_id, worker_id,
              execution_generation, entrypoint, state, max_batch_size, max_batch_timeout_ms,
              max_retries, retry_delay_seconds, max_concurrency, dlq_queue_id,
              dlq_queue_generation, descriptor_sha256, updated_at_ms)
             SELECT c.id, c.queue_id, c.consumer_generation, c.version_id, c.worker_id,
                    COALESCE((SELECT execution_generation FROM src_ctrl.queue_consumer_state old
                              WHERE old.consumer_id = c.id AND old.version_id = c.version_id),
                             w.route_generation),
                    d.entrypoint, c.state, d.max_batch_size, d.max_batch_timeout_seconds * 1000,
                    d.max_retries, d.retry_delay_seconds, d.max_concurrency, d.dlq_queue_id,
                    d.dlq_lifecycle_generation, d.descriptor_sha256, c.updated_at_ms
             FROM main.queue_consumers c
             JOIN main.version_queue_consumers d ON d.id = c.declaration_id
             JOIN main.workers w ON w.id = c.worker_id
             JOIN main.queue_state q ON q.queue_id = c.queue_id;",
        )
        .map_err(|_| migration_err("failed to transform pre-V22 queue_consumer_state"))?;
    }

    if src_tables.contains("cron_activations") {
        let has_activation_generation =
            table_has_column(tx, "src_ctrl", "cron_activations", "activation_generation")?;
        let sql = if has_activation_generation {
            "INSERT INTO main.cron_activations
             (id, worker_id, version_id, expression, expression_sha256, parser_version,
              scheduled_handler, workflow_bindings_json, created_at_ms, updated_at_ms)
             SELECT a.id, a.worker_id, a.version_id, a.expression, a.expression_sha256,
                    a.parser_version, a.scheduled_handler, a.workflow_bindings_json,
                    a.created_at_ms, a.updated_at_ms
             FROM src_ctrl.cron_activations a
             JOIN main.workers w ON w.id = a.worker_id
             JOIN main.worker_deployments d ON d.id = w.active_deployment_id
             WHERE a.version_id = d.version_id
               AND a.activation_generation = (
                 SELECT MAX(old.activation_generation)
                 FROM src_ctrl.cron_activations old
                 WHERE old.worker_id = a.worker_id
                   AND old.version_id = a.version_id
                   AND old.expression = a.expression
               );"
        } else {
            "INSERT INTO main.cron_activations
             (id, worker_id, version_id, expression, expression_sha256, parser_version,
              scheduled_handler, workflow_bindings_json, created_at_ms, updated_at_ms)
             SELECT a.id, a.worker_id, a.version_id, a.expression, a.expression_sha256,
                    a.parser_version, a.scheduled_handler, a.workflow_bindings_json,
                    a.created_at_ms, a.updated_at_ms
             FROM src_ctrl.cron_activations a
             JOIN main.workers w ON w.id = a.worker_id
             JOIN main.worker_deployments d ON d.id = w.active_deployment_id
             WHERE a.version_id = d.version_id;"
        };
        tx.execute_batch(sql)
            .map_err(|_| migration_err("failed to transform pre-V22 cron_activations"))?;
    }

    if src_tables.contains("cron_schedules") {
        tx.execute_batch(
            "INSERT INTO main.cron_schedules
             (activation_id, worker_id, version_id, execution_generation, expression,
              expression_sha256, parser_version, next_fire_at_ms, updated_at_ms)
             SELECT a.id, a.worker_id, a.version_id,
                    COALESCE(old.execution_generation, w.route_generation),
                    a.expression, a.expression_sha256, a.parser_version,
                    COALESCE(old.next_fire_at_ms, (a.updated_at_ms / 60000 + 1) * 60000),
                    a.updated_at_ms
             FROM main.cron_activations a
             JOIN main.workers w ON w.id = a.worker_id
             LEFT JOIN src_ctrl.cron_schedules old ON old.activation_id = a.id;",
        )
        .map_err(|_| migration_err("failed to transform pre-V22 cron_schedules"))?;
    }

    if src_tables.contains("cron_runs") {
        let has_worker_id = table_has_column(tx, "src_ctrl", "cron_runs", "worker_id")?;
        if has_worker_id {
            copy_single_control_table(tx, "cron_runs", false, 22)?;
        } else if src_tables.contains("cron_schedules") {
            tx.execute_batch(
                "INSERT INTO main.cron_runs
                 (id, activation_id, worker_id, scheduled_at_ms, version_id, execution_generation,
                  expression, state, attempt, no_retry, next_attempt_at_ms, claimed_at_ms,
                  claim_until_ms, first_dispatched_at_ms, dispatch_deadline_at_ms,
                  last_unknown_reason, error_code, created_at_ms, completed_at_ms)
                 SELECT r.id, r.activation_id,
                        (SELECT s.worker_id FROM src_ctrl.cron_schedules s
                         WHERE s.activation_id = r.activation_id),
                        r.scheduled_at_ms, r.version_id, r.execution_generation, r.expression,
                        r.state, r.attempt, r.no_retry, r.next_attempt_at_ms, r.claimed_at_ms,
                        r.claim_until_ms, r.first_dispatched_at_ms, r.dispatch_deadline_at_ms,
                        r.last_unknown_reason, r.error_code, r.created_at_ms, r.completed_at_ms
                 FROM src_ctrl.cron_runs r
                 WHERE EXISTS (
                   SELECT 1 FROM src_ctrl.cron_schedules s
                   JOIN main.workers w ON w.id = s.worker_id
                   WHERE s.activation_id = r.activation_id
                 );",
            )
            .map_err(|_| migration_err("failed to transform pre-V22 cron_runs"))?;
        }
    }

    // Reconcile pre-V22 version_referrers and API queue_referrers identically to V22.
    tx.execute_batch(
        "DELETE FROM main.version_referrers
         WHERE kind IN ('queue_consumer', 'queue_consumer_pending', 'cron_activation');
         INSERT OR IGNORE INTO main.version_referrers
         SELECT version_id, 'queue_consumer', id, created_at_ms FROM main.queue_consumers;
         INSERT OR IGNORE INTO main.version_referrers
         SELECT version_id, 'cron_activation', id, created_at_ms FROM main.cron_activations;
         DELETE FROM main.queue_referrers
         WHERE referrer_kind IN ('consumer', 'dlq')
           AND referrer_id IN (SELECT id FROM main.version_queue_consumers WHERE origin = 'api')
           AND referrer_id NOT IN (SELECT declaration_id FROM main.queue_consumers);",
    )
    .map_err(|_| migration_err("failed to reconcile pre-V22 version_referrers"))?;
    Ok(())
}

fn system_dashboard_exclusion_clause(table: &str) -> &'static str {
    match table {
        "workers" => " WHERE NOT (s.ownership = 'system' AND s.name = 'open-compute-dashboard')",
        "worker_versions"
        | "worker_deployments"
        | "worker_host_routes"
        | "worker_observability_settings"
        | "worker_delete_intents"
        | "version_uploads" => {
            " WHERE s.worker_id NOT IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard')"
        }
        "hostname_claims" => {
            " WHERE s.id NOT IN (SELECT claim_id FROM src_ctrl.worker_host_routes WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))"
        }
        "deployment_runtime_assessments" => {
            " WHERE s.deployment_id NOT IN (SELECT id FROM src_ctrl.worker_deployments WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))"
        }
        "version_upload_objects" => {
            " WHERE s.session_id NOT IN (SELECT id FROM src_ctrl.version_uploads WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))"
        }
        "control_idempotency" => {
            " WHERE s.idempotency_key NOT GLOB 'system-dashboard:*' AND (s.version_id IS NULL OR s.version_id NOT IN (SELECT id FROM src_ctrl.worker_versions WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard')))"
        }
        "control_audit_events" => {
            " WHERE NOT ((s.target_type = 'worker' AND s.target_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard')) OR (s.target_type = 'version' AND s.target_id IN (SELECT id FROM src_ctrl.worker_versions WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))) OR (s.target_type = 'deployment' AND s.target_id IN (SELECT id FROM src_ctrl.worker_deployments WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))))"
        }
        "version_annotations"
        | "version_vars"
        | "version_secrets"
        | "version_assets"
        | "version_object_refs"
        | "version_cache_policies"
        | "version_referrers"
        | "version_bindings"
        | "version_artifact_bindings"
        | "queue_producer_bindings"
        | "workflow_bindings"
        | "version_services"
        | "version_builtin_bindings"
        | "version_containers"
        | "version_cron_configs"
        | "version_cron_declarations"
        | "version_queue_consumers"
        | "version_python_prepared"
        | "version_legacy_digests" => {
            " WHERE s.version_id NOT IN (SELECT id FROM src_ctrl.worker_versions WHERE worker_id IN (SELECT id FROM src_ctrl.workers WHERE ownership = 'system' AND name = 'open-compute-dashboard'))"
        }
        _ => "",
    }
}

fn apply_verified_version_conversions(
    tx: &rusqlite::Transaction<'_>,
    conversions: &HashMap<VersionId, VersionConversionOverride>,
) -> Result<u64, PlatformError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, loader_schema_version, worker_code_sha256
             FROM main.worker_versions
             WHERE state IN ('staging', 'validating', 'ready')
               AND loader_schema_version != ?1
             ORDER BY id",
        )
        .map_err(|_| migration_err("failed to inspect legacy versions in target control DB"))?;
    let rows = stmt
        .query_map([LOADER_SCHEMA_VERSION], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(|_| migration_err("failed to read legacy versions in target control DB"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect legacy versions in target control DB"))?;
    drop(stmt);

    let mut converted = 0_u64;
    for (raw_id, loader, digest_bytes) in rows {
        let version_id = VersionId::from_str(&raw_id)
            .map_err(|_| migration_err("invalid version_id during conversion"))?;
        let Some(plan) = conversions.get(&version_id) else {
            return Err(PlatformError::new(
                ErrorCode::MigrationFailed,
                "stored Worker loader schema is not supported by this release",
            ));
        };
        if !(1..=3).contains(&plan.source_loader_schema_version)
            || i64::from(plan.source_loader_schema_version) != loader
            || digest_bytes.as_slice() != plan.source_worker_code_sha256.as_slice()
        {
            return Err(migration_err(
                "legacy version conversion source digest or loader version mismatch",
            ));
        }

        // Verify workflow references match source digest before updating.
        update_workflow_version_digests_tx(tx, plan)?;

        tx.execute(
            "UPDATE main.worker_versions
             SET worker_code_sha256 = ?1, loader_schema_version = ?2
             WHERE id = ?3",
            params![
                plan.target_worker_code_sha256.as_slice(),
                LOADER_SCHEMA_VERSION,
                version_id,
            ],
        )
        .map_err(|_| migration_err("failed to update converted Worker version metadata"))?;

        tx.execute(
            "INSERT INTO main.version_legacy_digests
             (version_id, source_loader_schema_version, source_worker_code_sha256, converted_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                version_id,
                i64::from(plan.source_loader_schema_version),
                plan.source_worker_code_sha256.as_slice(),
                plan.converted_at_ms,
            ],
        )
        .map_err(|_| migration_err("failed to preserve original legacy version digest"))?;

        if let Some(py) = &plan.updated_python_prepared {
            tx.execute(
                "INSERT OR REPLACE INTO main.version_python_prepared
                 (version_id, prepared_identity_sha256, identity_json,
                  artifact_sha256, artifact_size, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    py.version_id,
                    py.prepared_identity_sha256.as_slice(),
                    py.identity_json,
                    py.artifact_sha256.as_slice(),
                    i64::try_from(py.artifact_size)
                        .map_err(|_| migration_err("invalid Python prepared artifact size"))?,
                    py.created_at_ms,
                ],
            )
            .map_err(|_| migration_err("failed to update rebuilt Python prepared artifact"))?;
        } else {
            let has_stale_python: bool = tx
                .query_row(
                    "SELECT EXISTS(
                       SELECT 1 FROM main.version_python_prepared
                       WHERE version_id = ?1
                         AND json_extract(CAST(identity_json AS TEXT), '$.workerCodeSha256')
                             != ?2
                     )",
                    params![version_id, hex::encode(plan.target_worker_code_sha256)],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if has_stale_python {
                return Err(migration_err(
                    "converted Python Worker requires an offline rebuilt prepared artifact",
                ));
            }
        }
        converted += 1;
    }
    Ok(converted)
}

fn update_workflow_version_digests_tx(
    tx: &rusqlite::Transaction<'_>,
    plan: &VersionConversionOverride,
) -> Result<(), PlatformError> {
    crate::workflows::helpers::update_workflow_digests_tx(tx, plan, true)?;
    crate::workflows::helpers::update_workflow_digests_tx(tx, plan, false)
}

#[derive(Debug, Eq, PartialEq)]
struct ControlParity {
    instance_id: String,
    worker_ids: BTreeMap<String, Option<String>>,
    version_ids: BTreeSet<String>,
    deployments: BTreeMap<String, bool>,
    legacy_digests: BTreeSet<(String, i64, Vec<u8>)>,
    resource_ids: BTreeMap<String, String>,
    binding_count: u64,
}

fn capture_control_parity(conn: &Connection) -> Result<ControlParity, PlatformError> {
    let instance_id = read_instance_id(conn)?.to_string();
    let has_ownership: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('workers') WHERE name = 'ownership')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let worker_filter = if has_ownership {
        "WHERE deleted_at_ms IS NULL AND NOT (ownership = 'system' AND name = 'open-compute-dashboard')"
    } else {
        "WHERE deleted_at_ms IS NULL"
    };
    let mut worker_ids = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, active_deployment_id FROM workers {worker_filter} ORDER BY id"
            ))
            .map_err(|_| migration_err("failed to capture worker parity"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|_| migration_err("failed to read worker parity"))?;
        for row in rows {
            let (id, active) = row.map_err(|_| migration_err("failed to decode worker parity"))?;
            worker_ids.insert(id, active);
        }
    }

    let version_filter = if has_ownership {
        "JOIN workers w ON w.id = v.worker_id WHERE v.state != 'tombstoned' AND NOT (w.ownership = 'system' AND w.name = 'open-compute-dashboard')"
    } else {
        "WHERE v.state != 'tombstoned'"
    };
    let version_ids = query_string_set(
        conn,
        &format!("SELECT v.id FROM worker_versions v {version_filter} ORDER BY v.id"),
    )?;
    let deployment_filter = if has_ownership {
        "JOIN workers w ON w.id = d.worker_id WHERE NOT (w.ownership = 'system' AND w.name = 'open-compute-dashboard')"
    } else {
        ""
    };
    let mut deployments = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT d.id, d.deleted_at_ms IS NOT NULL FROM worker_deployments d {deployment_filter} ORDER BY d.id"
            ))
            .map_err(|_| migration_err("failed to capture deployment parity"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .map_err(|_| migration_err("failed to read deployment parity"))?;
        for row in rows {
            let (id, deleted) =
                row.map_err(|_| migration_err("failed to decode deployment parity"))?;
            deployments.insert(id, deleted);
        }
    }

    let mut legacy_digests = BTreeSet::new();
    if schema_migrations::table_exists(conn, "version_legacy_digests").unwrap_or(false) {
        let legacy_filter = if has_ownership {
            "JOIN worker_versions v ON v.id = l.version_id
             JOIN workers w ON w.id = v.worker_id
             WHERE NOT (w.ownership = 'system' AND w.name = 'open-compute-dashboard')"
        } else {
            ""
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT l.version_id, l.source_loader_schema_version, l.source_worker_code_sha256
                 FROM version_legacy_digests l {legacy_filter} ORDER BY l.version_id"
            ))
            .map_err(|_| migration_err("failed to capture legacy digest parity"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(|_| migration_err("failed to read legacy digest parity"))?;
        for row in rows {
            let entry = row.map_err(|_| migration_err("failed to decode legacy digest parity"))?;
            legacy_digests.insert(entry);
        }
    }

    let mut resource_ids = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, kind FROM resources WHERE state != 'tombstoned' ORDER BY id")
            .map_err(|_| migration_err("failed to capture resource parity"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| migration_err("failed to read resource parity"))?;
        for row in rows {
            let (id, kind) = row.map_err(|_| migration_err("failed to decode resource parity"))?;
            resource_ids.insert(id, kind);
        }
    }

    let binding_count = [
        "version_bindings",
        "version_services",
        "version_builtin_bindings",
        "queue_producer_bindings",
        "workflow_bindings",
        "version_artifact_bindings",
    ]
    .into_iter()
    .map(|table| {
        if schema_migrations::table_exists(conn, table).unwrap_or(false) {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .ok()
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0)
        } else {
            0
        }
    })
    .sum();

    Ok(ControlParity {
        instance_id,
        worker_ids,
        version_ids,
        deployments,
        legacy_digests,
        resource_ids,
        binding_count,
    })
}

fn verify_control_parity(
    source: &ControlParity,
    target: &ControlParity,
    conversions: &HashMap<VersionId, VersionConversionOverride>,
) -> Result<(), PlatformError> {
    if source.instance_id != target.instance_id
        || source.worker_ids != target.worker_ids
        || source.version_ids != target.version_ids
        || source.deployments != target.deployments
        || source.resource_ids != target.resource_ids
        || source.binding_count != target.binding_count
    {
        return Err(migration_err(
            "migrated control database parity mismatch against source catalog",
        ));
    }
    let mut expected_legacy = source.legacy_digests.clone();
    for plan in conversions.values() {
        expected_legacy.insert((
            plan.version_id.to_string(),
            i64::from(plan.source_loader_schema_version),
            plan.source_worker_code_sha256.to_vec(),
        ));
    }
    if expected_legacy != target.legacy_digests {
        return Err(migration_err(
            "migrated control database lost or altered version_legacy_digests records",
        ));
    }
    Ok(())
}

fn query_string_set(conn: &Connection, sql: &str) -> Result<BTreeSet<String>, PlatformError> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|_| migration_err("failed to prepare parity query"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to run parity query"))?;
    rows.collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| migration_err("failed to collect parity query"))
}

fn read_instance_id(conn: &Connection) -> Result<InstanceId, PlatformError> {
    let raw: String = conn
        .query_row(
            "SELECT instance_id FROM instance_identity LIMIT 1",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("source control database is missing instance_identity"))?;
    InstanceId::from_str(&raw)
        .map_err(|_| migration_err("source control database has invalid instance_id"))
}

fn prepare_empty_staging_root(path: &Path) -> Result<(), PlatformError> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            crate::fs::ensure_dir_secure(path)?;
            Ok(())
        }
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            crate::fs::validate_owned_dir(path)?;
            if std::fs::read_dir(path)
                .map_err(|_| migration_err("failed to inspect staging directory"))?
                .next()
                .is_some()
            {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "upgrade staging target directory must be empty",
                ));
            }
            Ok(())
        }
        _ => Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "upgrade staging target path is invalid",
        )),
    }
}

fn check_staging_disk_space(
    staging_root: &Path,
    estimated_bytes: u64,
    min_free_bytes: u64,
) -> Result<(), PlatformError> {
    let Ok((free, _)) = open_compute_host::filesystem_space(staging_root) else {
        return Ok(());
    };
    let required = estimated_bytes.saturating_add(min_free_bytes);
    if free < required {
        return Err(PlatformError::new(
            ErrorCode::DiskHardLimit,
            "insufficient free disk space on staging filesystem for copy-based migration",
        ));
    }
    Ok(())
}

fn remap_master_key_for_staging(
    source_root: &Path,
    staged_root: &Path,
    master_key_file: &Path,
) -> PathBuf {
    if let Ok(rel) = master_key_file.strip_prefix(source_root) {
        staged_root.join(rel)
    } else {
        master_key_file.to_path_buf()
    }
}

/// Verify read-only that `root/control.sqlite` exists and matches `expected_instance_id`.
pub fn verify_data_root_instance_id(
    root: &Path,
    expected_instance_id: &str,
) -> Result<(), PlatformError> {
    let control_path = root.join("control.sqlite");
    if !control_path.is_file() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "restored or retained data root is missing control.sqlite",
        ));
    }
    let db = ControlDb::open_readonly(&control_path, 5_000)?;
    let stored_id = db.with_read(read_instance_id)?;
    if stored_id.as_str() != expected_instance_id {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "restored or retained data root instance identity does not match operation record",
        ));
    }
    Ok(())
}

/// Count all persisted deployment rows (active and soft-deleted) for post-migration verification.
pub fn count_all_deployments(db: &ControlDb) -> Result<u64, PlatformError> {
    db.with_read(|conn| {
        conn.query_row("SELECT COUNT(*) FROM worker_deployments", [], |row| {
            row.get::<_, i64>(0)
        })
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .ok_or_else(|| migration_err("failed to count migrated deployment rows"))
    })
}

/// Seed a control SQLite database at an exact historical Refinery version for cross-crate upgrade tests.
#[cfg(any(test, feature = "test-support"))]
pub fn seed_control_schema_version_for_test(
    path: &Path,
    version: i64,
) -> Result<(), PlatformError> {
    let mut conn = Connection::open(path)
        .map_err(|_| migration_err("failed to open historical test control DB"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|_| migration_err("failed to enable foreign_keys on historical test DB"))?;
    schema_migrations::apply_to_version(&mut conn, DatabaseKind::Control, version)
}
