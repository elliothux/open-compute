//! 4-step same-host upgrade workflow: `plan`, `prepare`, `switch`, and `recover`.

use crate::config_load::{
    InstanceEnv, load_platform_config_with_env_for_scope_from, load_platform_config_with_env_from,
};
use crate::install_receipt;
use crate::instance_ops::{read_daemon, wait_scoped_daemon_state};
use crate::instance_registry::{InstanceRegistry, RegisteredEntryInspection, ServiceScope};
use crate::release_upgrade::preflight::{
    ScopeUpgradePlanReport, plan_scope_upgrade_with_env, preflight_instance_config_with_env,
    preflight_loaded_platform_config,
};
use crate::release_upgrade::state::{
    UPGRADE_OPERATION_SCHEMA_VERSION, UpgradeInstanceOperation, UpgradeOperationPhase,
    UpgradeOperationRecord, acquire_scope_lock, has_unfinished_operation, read_operation_record,
    validate_operation_id, write_operation_record,
};
use crate::service_manager::ServiceManager;

#[path = "workflow_rollback.rs"]
mod rollback;

use open_compute_core::{ErrorCode, PlatformError, SystemClock, VersionId};
use open_compute_storage::PlatformStorage;
use open_compute_storage::data_dir::DataDir;
use open_compute_storage::upgrade_migrate::{
    CopyMigrationRequest, VersionConversionOverride, list_legacy_versions,
    migrate_data_root_to_staging_with_env,
};
use open_compute_storage::upgrade_preflight::{PreflightLimits, PreflightStatus};
pub(super) use rollback::restore_running_instance_set;
#[cfg(test)]
pub(super) use rollback::restore_running_instance_set_with;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

/// Optional overrides for programmatic or test-driven preparation.
#[derive(Clone, Debug, Default)]
pub struct PrepareOptions {
    /// Explicit single instance config path, or `None` to prepare every registered instance in scope.
    pub config_path: Option<PathBuf>,
    /// Optional explicit `--env-file` path bound non-secretly to this operation.
    pub env_file: Option<PathBuf>,
    /// Startup working directory used to resolve relative `--config`.
    pub startup_cwd: PathBuf,
    /// Optional explicit isolated staging root directory.
    pub staging_dir: Option<PathBuf>,
    /// Emit versioned JSON instead of text lines.
    pub json: bool,
    /// Pre-verified legacy version conversions (populated automatically or injected by tests).
    pub conversion_overrides: HashMap<VersionId, VersionConversionOverride>,
}

/// Step 1: Read-only upgrade compatibility plan for one `--config` or the full selected scope.
pub async fn run_upgrade_plan(
    config_path: Option<&Path>,
    startup_cwd: &Path,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    json: bool,
    out: &mut impl Write,
) -> Result<ScopeUpgradePlanReport, PlatformError> {
    run_upgrade_plan_with_env(config_path, None, startup_cwd, registry, scope, json, out).await
}

/// Step 1 with an optional explicit `--env-file` override.
pub async fn run_upgrade_plan_with_env(
    config_path: Option<&Path>,
    env_file: Option<&Path>,
    startup_cwd: &Path,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    json: bool,
    out: &mut impl Write,
) -> Result<ScopeUpgradePlanReport, PlatformError> {
    let limits = PreflightLimits::default();
    let resolved_env_file = env_file
        .map(|path| crate::config_load::lexical_absolute(startup_cwd, path))
        .transpose()?;
    let env_ref = resolved_env_file.as_deref();
    let plan = if let Some(config) = config_path {
        let loaded = load_platform_config_with_env_from(config, env_ref, startup_cwd)?;
        let report =
            preflight_instance_config_with_env(config, env_ref, startup_cwd, limits).await?;
        let overall_status = report.status;
        ScopeUpgradePlanReport {
            schema_version: report.schema_version,
            binary_version: report.binary_version.clone(),
            scope: scope.as_str().to_owned(),
            overall_status,
            instances: vec![
                crate::release_upgrade::preflight::PlannedInstancePreflight {
                    config_path: loaded.path.to_string_lossy().into_owned(),
                    name: loaded.config.instance.name.map(|n| n.to_string()),
                    report,
                },
            ],
        }
    } else {
        plan_scope_upgrade_with_env(registry, scope, env_ref, limits).await?
    };
    if json {
        let bytes = serde_json::to_vec_pretty(&plan).map_err(|_| {
            PlatformError::new(ErrorCode::Internal, "failed to encode upgrade plan")
        })?;
        out.write_all(&bytes).map_err(|_| io_err())?;
        writeln!(out).map_err(|_| io_err())?;
    } else {
        plan.write_text(out)?;
    }
    Ok(plan)
}

/// Step 2: Stage and verify copy-based migration in an isolated directory, returning a persistent `operation_id`.
pub async fn run_upgrade_prepare(
    options: &PrepareOptions,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    manager: &dyn ServiceManager,
    out: &mut impl Write,
) -> Result<UpgradeOperationRecord, PlatformError> {
    let ocd_root = registry.root_for(scope);
    let _scope_lock = acquire_scope_lock(ocd_root)?;
    if has_unfinished_operation(ocd_root)?.is_some() {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "an unfinished upgrade operation exists; run `ocd upgrade recover --operation-id <id>` first",
        ));
    }

    let targets = resolve_prepare_targets(options, registry, scope)?;
    if targets.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::InstanceNotFound,
            "no registered instances found in the selected scope",
        ));
    }

    let operation_id = Uuid::now_v7().hyphenated().to_string();
    let staging_parent = match &options.staging_dir {
        Some(path) => {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "upgrade staging directory must be an absolute path without '..'",
                ));
            }
            path.clone()
        }
        None => ocd_root.join("upgrade-staging"),
    };
    open_compute_storage::fs::ensure_dir_secure(&staging_parent)?;
    let staging_root = staging_parent.join(&operation_id);
    open_compute_storage::fs::ensure_dir_secure(&staging_root)?;
    open_compute_storage::fs::ensure_dir_secure(&staging_root.join("instances"))?;

    let now_ms_u64 = install_receipt::unix_ms_now(SystemTime::now())?;
    let now_ms = i64::try_from(now_ms_u64).unwrap_or(i64::MAX);
    let expected_workerd = open_compute_runtime::embedded_runtime_lock()
        .ok()
        .map(|(lock, _)| lock.expected_version_output);
    let daemon_was_active = manager.is_active(scope)?;
    let running_instance_ids = if daemon_was_active {
        capture_running_instance_ids(registry, scope)
    } else {
        None
    };

    let mut prepared_instances = Vec::with_capacity(targets.len());
    let mut source_version = "unknown".to_owned();

    let bound_env_file = options
        .env_file
        .as_deref()
        .map(|path| crate::config_load::lexical_absolute(&options.startup_cwd, path))
        .transpose()?;
    for (config_path, was_autostart) in targets {
        let loaded = load_platform_config_with_env_from(
            &config_path,
            bound_env_file.as_deref(),
            &options.startup_cwd,
        )?;
        let report = preflight_instance_config_with_env(
            &loaded.path,
            bound_env_file.as_deref(),
            &options.startup_cwd,
            PreflightLimits {
                require_initialized: true,
                expected_workerd_version: expected_workerd.clone(),
                ..PreflightLimits::default()
            },
        )
        .await?;
        if matches!(
            report.status,
            PreflightStatus::Corrupt | PreflightStatus::Blocked
        ) {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(report.to_platform_error().unwrap_or_else(|| {
                PlatformError::new(
                    ErrorCode::MigrationFailed,
                    "source instance failed preflight before staging",
                )
            }));
        }
        if source_version == "unknown"
            && let Some(ver) = &report.source_last_started_version
        {
            source_version = ver.clone();
        }
        let instance_id = report.instance_id.clone().ok_or_else(|| {
            PlatformError::new(
                ErrorCode::MigrationFailed,
                "source instance identity could not be read",
            )
        })?;
        let staged_data_dir = staging_root.join("instances").join(&instance_id);
        let retained_old_data_dir = retained_old_path(&loaded.config.data.path, &operation_id)?;

        let conversions = resolve_conversions_for_instance(
            &loaded.config,
            &loaded.env,
            ocd_root,
            &staging_root,
            &options.conversion_overrides,
            now_ms,
        )
        .await
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&staging_root);
        })?;
        let request = CopyMigrationRequest {
            source_data_dir: loaded.config.data.path.clone(),
            staged_target_dir: staged_data_dir.clone(),
            master_key_file: loaded.config.data.master_key_file.clone(),
            master_key_env: loaded.config.data.master_key_env.clone(),
            busy_timeout_ms: loaded.config.data.sqlite_busy_timeout_ms,
            min_free_bytes: loaded.config.data.free_space_hard_bytes,
            expected_workerd_version: expected_workerd.clone(),
            version_conversions: conversions,
            now_ms,
        };
        let env_for_migrate = loaded.env.clone();
        let verification = match tokio::task::spawn_blocking(move || {
            migrate_data_root_to_staging_with_env(&request, move |name| {
                env_for_migrate.get_or_process(name)
            })
        })
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => {
                let _ = fs::remove_dir_all(&staging_root);
                return Err(err);
            }
            Err(_) => {
                let _ = fs::remove_dir_all(&staging_root);
                return Err(PlatformError::new(
                    ErrorCode::MigrationFailed,
                    "copy-based migration staging task failed",
                ));
            }
        };

        materialize_staged_assets(&loaded.config, &loaded.env, &staged_data_dir)
            .await
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(&staging_root);
            })?;

        // Isolated readback and restart test on the staged target root (never touching live root).
        verify_staged_isolated_restart(
            &loaded.config.data,
            &loaded.env,
            &loaded.config.data.path,
            &staged_data_dir,
            &instance_id,
            verification.preserved_deployments,
        )
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&staging_root);
        })?;

        let source_control_identity = rollback::control_db_file_identity(&loaded.config.data.path);
        let target_control_identity = rollback::control_db_file_identity(&staged_data_dir);
        prepared_instances.push(UpgradeInstanceOperation {
            instance_id,
            config_path: loaded.path,
            source_data_dir: loaded.config.data.path,
            staged_data_dir,
            retained_old_data_dir,
            source_manifest_fingerprint: verification.source_manifest_fingerprint.clone(),
            target_manifest_fingerprint: verification.target_manifest_fingerprint.clone(),
            source_control_identity,
            target_control_identity,
            was_autostart,
            switched: false,
            deferred_object_verification: report.deferred_object_verification,
            verification,
        });
    }

    let record = UpgradeOperationRecord {
        schema_version: UPGRADE_OPERATION_SCHEMA_VERSION,
        operation_id: operation_id.clone(),
        scope,
        source_version,
        target_version: env!("CARGO_PKG_VERSION").to_owned(),
        phase: UpgradeOperationPhase::Prepared,
        created_at_ms: now_ms_u64,
        updated_at_ms: now_ms_u64,
        daemon_was_active,
        running_instance_ids,
        env_file: bound_env_file,
        staging_root,
        binary_backup_path: None,
        receipt_backup_path: None,
        instances: prepared_instances,
    };
    write_operation_record(ocd_root, &record)?;

    if options.json {
        let bytes = serde_json::to_vec_pretty(&record).map_err(|_| {
            PlatformError::new(ErrorCode::Internal, "failed to encode prepare result")
        })?;
        out.write_all(&bytes).map_err(|_| io_err())?;
        writeln!(out).map_err(|_| io_err())?;
    } else {
        writeln!(
            out,
            "UPGRADE_PREPARE_OK operation_id={} instances={} staging={}",
            record.operation_id,
            record.instances.len(),
            record.staging_root.display(),
        )
        .map_err(|_| io_err())?;
    }
    Ok(record)
}

/// Step 3: Quiesced atomic cutover bound strictly to one verified `operation_id`.
pub async fn run_upgrade_switch(
    operation_id: &str,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    manager: &dyn ServiceManager,
    conversion_overrides: &HashMap<VersionId, VersionConversionOverride>,
    json: bool,
    out: &mut impl Write,
) -> Result<UpgradeOperationRecord, PlatformError> {
    let op_id = validate_operation_id(operation_id)?;
    let ocd_root = registry.root_for(scope);
    let _scope_lock = acquire_scope_lock(ocd_root)?;
    if let Some(other_id) = has_unfinished_operation(ocd_root)?
        && other_id != op_id
    {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "another unfinished upgrade cutover exists; run `ocd upgrade recover --operation-id <id>` first",
        ));
    }
    let mut record = read_operation_record(ocd_root, &op_id)?;
    if record.scope != scope {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "operation_id belongs to a different OCD service scope",
        ));
    }
    if record.phase != UpgradeOperationPhase::Prepared {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "upgrade operation is not in prepared state; inspect status or run `ocd upgrade recover`",
        ));
    }
    if record.target_version != env!("CARGO_PKG_VERSION") {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "executing ocd version does not match the prepared upgrade target_version",
        ));
    }
    let expected_workerd = open_compute_runtime::embedded_runtime_lock()
        .ok()
        .map(|(lock, _)| lock.expected_version_output);

    // Verify all staged instances exist and still match their verified target fingerprint before touching live state.
    for inst in &record.instances {
        verify_staged_fingerprint(
            inst,
            record.env_file.as_deref(),
            ocd_root,
            record.scope,
            expected_workerd.as_deref(),
        )?;
    }

    // Quiesce writes and schedules before switching.
    let daemon_was_active = manager.is_active(scope)?;
    let running_instance_ids = if daemon_was_active {
        capture_running_instance_ids(registry, scope)
    } else {
        None
    };
    record.daemon_was_active = daemon_was_active;
    record.running_instance_ids = running_instance_ids;
    record.phase = UpgradeOperationPhase::Quiescing;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    if daemon_was_active {
        manager.stop(scope)?;
        wait_scoped_daemon_state(registry, manager, scope, false)?;
    }
    // Hold the scope daemon lock (refusing concurrent foreground owners) until right before start.
    let mut daemon_lock = Some(crate::run::DaemonLock::acquire(ocd_root)?);

    // Re-verify source roots under exclusive data-dir locks held across the entire switch loop.
    // Always perform full service-level preflight and quiesced offline recopy when Hybrid/DO stores exist.
    let source_locks = match quiesced_reverify_or_recopy(
        &mut record,
        ocd_root,
        expected_workerd.as_deref(),
        conversion_overrides,
    )
    .await
    {
        Ok(locks) => locks,
        Err(err) => {
            if daemon_was_active {
                record.phase = UpgradeOperationPhase::RollingBack;
                record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
                write_operation_record(ocd_root, &record)?;
                drop(daemon_lock.take());
                rollback::restart_and_reconcile_daemon(
                    registry,
                    scope,
                    manager,
                    record.running_instance_ids.as_deref(),
                )?;
                record.phase = UpgradeOperationPhase::RolledBack;
                record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
                write_operation_record(ocd_root, &record)?;
            } else {
                record.phase = UpgradeOperationPhase::Failed;
                record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
                write_operation_record(ocd_root, &record)?;
                drop(daemon_lock.take());
            }
            return Err(err);
        }
    };

    // All instances are prepared and verified under quiescence -> begin atomic directory switchover.
    record.phase = UpgradeOperationPhase::Switching;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    let mut source_locks = Some(source_locks);
    // NTFS forbids renaming a directory while any handle inside it (including `platform.lock`)
    // remains open. `daemon_lock` stays held across the entire swap loop, and NTFS itself blocks
    // concurrent processes holding open files inside `source`.
    #[cfg(windows)]
    drop(source_locks.take());

    for index in 0..record.instances.len() {
        let source = record.instances[index].source_data_dir.clone();
        let staged = record.instances[index].staged_data_dir.clone();
        let retained = record.instances[index].retained_old_data_dir.clone();
        if let Err(err) = swap_instance_directories(&source, &staged, &retained) {
            // Never leave Failed while any instance may have been swapped or retained exists.
            record.phase = UpgradeOperationPhase::RollingBack;
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            if let Err(rb_err) = rollback::rollback_pre_write_directories(
                &mut record,
                ocd_root,
                expected_workerd.as_deref(),
            ) {
                record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
                let _ = write_operation_record(ocd_root, &record);
                return Err(rb_err);
            }
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            drop(source_locks.take());
            drop(daemon_lock.take());
            if daemon_was_active
                && let Err(restart_err) = rollback::restart_and_reconcile_daemon(
                    registry,
                    scope,
                    manager,
                    record.running_instance_ids.as_deref(),
                )
            {
                return Err(restart_err);
            }
            record.phase = UpgradeOperationPhase::RolledBack;
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            return Err(err);
        }
        record.instances[index].switched = true;
        record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
        write_operation_record(ocd_root, &record)?;
    }
    // Promotion completed for every instance; release source locks so live verification can open promoted roots.
    drop(source_locks.take());

    // Verify switched live target roots BEFORE opening writes and schedules.
    record.phase = UpgradeOperationPhase::VerifyingTarget;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    for inst in &record.instances {
        if let Err(err) = verify_live_target_root(
            inst,
            record.env_file.as_deref(),
            ocd_root,
            record.scope,
            expected_workerd.as_deref(),
        ) {
            // Persist RollingBack before mutating directories. Never mark RolledBack until
            // restored roots are verified and (if previously active) daemon restart succeeds.
            record.phase = UpgradeOperationPhase::RollingBack;
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            if let Err(rb_err) = rollback::rollback_pre_write_directories(
                &mut record,
                ocd_root,
                expected_workerd.as_deref(),
            ) {
                record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
                let _ = write_operation_record(ocd_root, &record);
                return Err(rb_err);
            }
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            drop(daemon_lock.take());
            if daemon_was_active
                && let Err(restart_err) = rollback::restart_and_reconcile_daemon(
                    registry,
                    scope,
                    manager,
                    record.running_instance_ids.as_deref(),
                )
            {
                return Err(restart_err);
            }
            record.phase = UpgradeOperationPhase::RolledBack;
            record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
            write_operation_record(ocd_root, &record)?;
            return Err(err);
        }
    }

    // Point of no silent rollback: mark OpenedWrites before starting the daemon so any crash
    // after target accepts writes can never silently revert to the old root.
    record.phase = UpgradeOperationPhase::OpenedWrites;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    drop(daemon_lock.take());
    if daemon_was_active {
        rollback::restart_and_reconcile_daemon(
            registry,
            scope,
            manager,
            record.running_instance_ids.as_deref(),
        )?;
    }

    record.phase = UpgradeOperationPhase::Completed;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    if json {
        let bytes = serde_json::to_vec_pretty(&record).map_err(|_| {
            PlatformError::new(ErrorCode::Internal, "failed to encode switch result")
        })?;
        out.write_all(&bytes).map_err(|_| io_err())?;
        writeln!(out).map_err(|_| io_err())?;
    } else {
        writeln!(
            out,
            "UPGRADE_SWITCH_OK operation_id={} instances={} daemon_started={}",
            record.operation_id,
            record.instances.len(),
            daemon_was_active,
        )
        .map_err(|_| io_err())?;
        for inst in &record.instances {
            writeln!(
                out,
                "UPGRADE_RETAINED_OLD_ROOT instance={} path={}",
                inst.instance_id,
                inst.retained_old_data_dir.display(),
            )
            .map_err(|_| io_err())?;
        }
    }
    Ok(record)
}

/// Step 4: Idempotent crash recovery and pre-write rollback bound strictly to one verified `operation_id`.
pub fn run_upgrade_recover(
    operation_id: &str,
    registry: &InstanceRegistry,
    scope: ServiceScope,
    manager: &dyn ServiceManager,
    json: bool,
    out: &mut impl Write,
) -> Result<UpgradeOperationRecord, PlatformError> {
    let op_id = validate_operation_id(operation_id)?;
    let ocd_root = registry.root_for(scope);
    let _scope_lock = acquire_scope_lock(ocd_root)?;
    if let Some(other_id) = has_unfinished_operation(ocd_root)?
        && other_id != op_id
    {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "another unfinished upgrade cutover exists; run `ocd upgrade recover --operation-id <id>` first",
        ));
    }
    let mut record = read_operation_record(ocd_root, &op_id)?;
    if record.scope != scope {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "operation_id belongs to a different OCD service scope",
        ));
    }

    match record.phase {
        UpgradeOperationPhase::OpenedWrites | UpgradeOperationPhase::Completed => {
            // Never silently point back to old root after target has opened writes.
            if manager.is_active(scope)? {
                manager.stop(scope)?;
                let _ = wait_scoped_daemon_state(registry, manager, scope, false);
            }
            writeln!(
                out,
                "UPGRADE_RECOVERY_FROZEN operation_id={} phase={} guidance='target already opened writes; daemon stopped to preserve new data; inspect live roots and retained old roots for forward repair or verified reverse export'",
                record.operation_id,
                record.phase.as_str(),
            )
            .map_err(|_| io_err())?;
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "target already opened writes; refusing silent rollback to old root",
            ));
        }
        UpgradeOperationPhase::RolledBack => {
            emit_recover_result(&record, json, out)?;
            return Ok(record);
        }
        UpgradeOperationPhase::Prepared
        | UpgradeOperationPhase::Quiescing
        | UpgradeOperationPhase::Switching
        | UpgradeOperationPhase::VerifyingTarget
        | UpgradeOperationPhase::RollingBack
        | UpgradeOperationPhase::Failed => {}
    }

    if manager.is_active(scope)? {
        manager.stop(scope)?;
        wait_scoped_daemon_state(registry, manager, scope, false)?;
    }
    // Hold the scope daemon lock until roots are restored and verified, releasing right before start.
    let mut daemon_lock = Some(crate::run::DaemonLock::acquire(ocd_root)?);

    record.phase = UpgradeOperationPhase::RollingBack;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    let expected_workerd = open_compute_runtime::embedded_runtime_lock()
        .ok()
        .map(|(lock, _)| lock.expected_version_output);
    rollback::rollback_pre_write_directories(&mut record, ocd_root, expected_workerd.as_deref())?;
    // Persist cleared `switched` flags while remaining RollingBack so daemon startup can proceed
    // once roots are restored, and stay RollingBack if `manager.start` fails.
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    drop(daemon_lock.take());
    if record.daemon_was_active {
        rollback::restart_and_reconcile_daemon(
            registry,
            scope,
            manager,
            record.running_instance_ids.as_deref(),
        )?;
    }

    record.phase = UpgradeOperationPhase::RolledBack;
    record.updated_at_ms = install_receipt::unix_ms_now(SystemTime::now())?;
    write_operation_record(ocd_root, &record)?;

    emit_recover_result(&record, json, out)?;
    Ok(record)
}

fn emit_recover_result(
    record: &UpgradeOperationRecord,
    json: bool,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    if json {
        let bytes = serde_json::to_vec_pretty(record).map_err(|_| {
            PlatformError::new(ErrorCode::Internal, "failed to encode recover result")
        })?;
        out.write_all(&bytes).map_err(|_| io_err())?;
        writeln!(out).map_err(|_| io_err())?;
    } else {
        writeln!(
            out,
            "UPGRADE_RECOVER_OK operation_id={} phase={} daemon_restored={}",
            record.operation_id,
            record.phase.as_str(),
            record.daemon_was_active,
        )
        .map_err(|_| io_err())?;
    }
    Ok(())
}

fn resolve_prepare_targets(
    options: &PrepareOptions,
    registry: &InstanceRegistry,
    scope: ServiceScope,
) -> Result<Vec<(PathBuf, bool)>, PlatformError> {
    if let Some(config) = &options.config_path {
        let loaded = load_platform_config_with_env_from(
            config,
            options.env_file.as_deref(),
            &options.startup_cwd,
        )?;
        return Ok(vec![(loaded.path, true)]);
    }
    let entries = registry.inspect_scope_entries(scope)?;
    let mut targets = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            RegisteredEntryInspection::Healthy(record) => {
                targets.push((record.config_path().to_owned(), record.autostart));
            }
            RegisteredEntryInspection::MissingData { config_path, .. } => {
                return Err(PlatformError::new(
                    ErrorCode::MigrationFailed,
                    "registered instance data directory or control.sqlite is missing",
                ))
                .inspect_err(|_| {
                    let _ = config_path;
                });
            }
            RegisteredEntryInspection::Invalid { config_path, .. } => {
                let loaded = load_platform_config_with_env_from(
                    &config_path,
                    options.env_file.as_deref(),
                    &options.startup_cwd,
                )
                .map_err(|_| {
                    PlatformError::new(
                        ErrorCode::InstanceRegistryInvalid,
                        "registered instance config is unavailable or invalid",
                    )
                })?;
                targets.push((loaded.path, true));
            }
        }
    }
    Ok(targets)
}

async fn resolve_conversions_for_instance(
    config: &open_compute_core::PlatformConfig,
    env: &InstanceEnv,
    ocd_root: &Path,
    snapshot_dir: &Path,
    provided: &HashMap<VersionId, VersionConversionOverride>,
    now_ms: i64,
) -> Result<HashMap<VersionId, VersionConversionOverride>, PlatformError> {
    let legacy = list_legacy_versions(&config.data.path, config.data.sqlite_busy_timeout_ms)?;
    if legacy.is_empty() {
        return Ok(HashMap::new());
    }
    let mut resolved = HashMap::with_capacity(legacy.len());
    let mut pending = Vec::new();
    for row in legacy {
        if let Some(override_entry) = provided.get(&row.version_id) {
            resolved.insert(row.version_id, override_entry.clone());
        } else {
            pending.push(row);
        }
    }
    if pending.is_empty() {
        return Ok(resolved);
    }

    // Automatic R6 §1 verification & conversion for retained legacy versions (v1/v2/v3 -> v4),
    // reading strictly from an online-backup snapshot and supporting V13..V28 schemas.
    let legacy_sources = discover_legacy_descriptor_sources(&config.data.path, ocd_root);
    let key = open_compute_storage::master_key::inspect_existing_with_env(&config.data, |name| {
        env.get_or_process(name)
    })?;
    let crypto = open_compute_storage::crypto::SecretCrypto::new(key.bytes(), key.fingerprint())?;
    let backend = match &config.object_storage {
        open_compute_core::ObjectStorageConfig::Local(local) => {
            open_compute_artifacts::ObjectBackend::open_local_readonly(
                local,
                open_compute_artifacts::R2_MAX_MULTIPART_OBJECT_BYTES,
            )?
            .0
        }
        open_compute_core::ObjectStorageConfig::S3(s3) => {
            let creds = open_compute_artifacts::resolve_s3_credentials_with(s3, env)?;
            open_compute_artifacts::ObjectBackend::connect_s3(
                s3,
                &creds,
                open_compute_artifacts::R2_MAX_MULTIPART_OBJECT_BYTES,
            )?
        }
    };
    let artifacts = open_compute_artifacts::ArtifactStore::new(backend);
    let (runtime_lock, _) = open_compute_runtime::embedded_runtime_lock()?;
    let (_, target_lock) = runtime_lock.current_target()?;
    let python_pin = open_compute_workers::python_artifact::PythonRuntimePin {
        workerd_revision: runtime_lock.revision.clone(),
        workerd_binary_sha256: target_lock.binary_sha256.clone(),
        process_flags: runtime_lock.process_flags.clone(),
        pyodide_bundle_sha256: runtime_lock.pyodide_bundle.bundle_sha256.clone(),
        runtime_assets_sha256: open_compute_runtime::embedded_runtime_assets_sha256().to_owned(),
    };
    let (compatibility, _) = open_compute_runtime::embedded_runtime_compatibility()?;
    let limits = open_compute_workers::BundleLimits::default();

    for row in pending {
        let source_bundle =
            open_compute_storage::upgrade_migrate::load_source_version_for_conversion(
                &config.data.path,
                snapshot_dir,
                config.data.sqlite_busy_timeout_ms,
                row.instance_id,
                row.worker_id,
                row.version_id,
            )?;
        let verified = open_compute_workers::verify_and_plan_snapshot_conversion(
            open_compute_workers::VersionConversionInput {
                snapshot: &source_bundle.snapshot,
                artifact_bindings: &source_bundle.artifact_bindings,
                container_declarations: &source_bundle.container_declarations,
                cron_config: source_bundle.cron_config.as_ref(),
                artifacts: &artifacts,
                crypto: Some(&crypto),
                limits,
                python_runtime_pin: &python_pin,
                compatibility: Some(&compatibility),
                legacy_sources: &legacy_sources,
            },
        )
        .await
        .map_err(|err| {
            PlatformError::new(
                err.code(),
                "stored Worker version failed offline legacy verification or conversion",
            )
        })?;
        if matches!(
            verified.python_prepared,
            open_compute_workers::python_artifact::PythonPreparedStatus::NeedsOfflineRebuild { .. }
        ) {
            return Err(PlatformError::new(
                ErrorCode::MigrationFailed,
                "retained Python Worker requires an offline prepared-artifact rebuild before cutover",
            ));
        }
        resolved.insert(
            row.version_id,
            VersionConversionOverride {
                version_id: row.version_id,
                source_loader_schema_version: verified.original_loader_schema_version,
                source_worker_code_sha256: verified.original_worker_code_sha256,
                target_worker_code_sha256: verified.target_worker_code_sha256,
                converted_at_ms: now_ms,
                updated_python_prepared: None,
            },
        );
    }
    Ok(resolved)
}

fn discover_legacy_descriptor_sources(
    source_data_dir: &Path,
    ocd_root: &Path,
) -> Vec<open_compute_workers::LegacyDescriptorSource> {
    let mut digests = std::collections::BTreeSet::new();
    for base in [
        source_data_dir.join("runtime").join("packages"),
        source_data_dir.join("cache").join("packages"),
        ocd_root.join("cache").join("packages"),
    ] {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let manifest = entry
                .path()
                .join("runtime")
                .join("dist")
                .join("manifest.json");
            if let Ok(bytes) = fs::read(&manifest) {
                digests.insert(open_compute_workers::system_worker_manifest_sha256(&bytes));
            }
        }
    }
    let mut sources = Vec::with_capacity(digests.len() * 4);
    for sha in digests {
        for format in [
            open_compute_workers::LegacyLoaderFormat::V1PreContainers,
            open_compute_workers::LegacyLoaderFormat::V2Containers,
            open_compute_workers::LegacyLoaderFormat::V3SystemManifest,
            open_compute_workers::LegacyLoaderFormat::V4SystemManifest,
        ] {
            sources.push(open_compute_workers::LegacyDescriptorSource {
                format,
                system_worker_sources_sha256: sha.clone(),
            });
        }
    }
    sources
}

fn verify_staged_isolated_restart(
    source_data_config: &open_compute_core::config::DataConfig,
    env: &InstanceEnv,
    source_root: &Path,
    staged_root: &Path,
    expected_instance_id: &str,
    expected_deployments: u64,
) -> Result<(), PlatformError> {
    let mut cfg = source_data_config.clone();
    cfg.path = staged_root.to_path_buf();
    if let Ok(rel) = source_data_config.master_key_file.strip_prefix(source_root) {
        cfg.master_key_file = staged_root.join(rel);
    }
    let mut hardening = open_compute_core::HardeningConfig::default();
    hardening.emergency_reserve_bytes = hardening
        .emergency_reserve_bytes
        .min(cfg.free_space_hard_bytes.saturating_sub(1));
    for _pass in 0..2 {
        let storage = PlatformStorage::bootstrap_with_hardening_and_workerd_with_env(
            &cfg,
            &hardening,
            &SystemClock,
            None,
            |name| env.get_or_process(name),
        )?;
        if storage.identity().instance_id.as_str() != expected_instance_id {
            return Err(PlatformError::new(
                ErrorCode::MigrationFailed,
                "staged target instance identity changed during isolated restart test",
            ));
        }
        // Initialize scheduler tables and run production startup schema inspection
        // (matching `run/storage_bootstrap.rs`, accepting Hybrid KV/D1 DO layouts).
        drop(open_compute_storage::scheduler::SchedulerStore::open(
            &storage.data_dir().control_db_path(),
            cfg.sqlite_busy_timeout_ms,
            open_compute_core::wall_time_ms(),
            storage.identity().instance_id,
        )?);
        open_compute_storage::schema_inspection::inspect_current_schema(
            storage.data_dir(),
            storage.db(),
            cfg.sqlite_busy_timeout_ms,
        )?;
        // Match all deployment history rows (active and soft-deleted) against migration parity.
        let total_deployments =
            open_compute_storage::upgrade_migrate::count_all_deployments(storage.db())?;
        if total_deployments != expected_deployments {
            return Err(PlatformError::new(
                ErrorCode::MigrationFailed,
                "staged target deployment history changed during isolated restart test",
            ));
        }
        let _ = crate::workerd_d1::prepare_and_migrate_workerd_d1(&storage)?;
        drop(storage);
    }
    Ok(())
}

pub(super) fn config_startup_cwd<'a>(config_path: &'a Path, ocd_root: &'a Path) -> &'a Path {
    config_path
        .parent()
        .filter(|p| p.is_absolute())
        .unwrap_or(ocd_root)
}

fn normalize_binding_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = crate::config_load::canonicalize_path(path) {
        return canonical;
    }
    if path.is_absolute()
        && let Ok(normalized) = crate::config_load::lexical_absolute(path, path)
    {
        return normalized;
    }
    path.to_path_buf()
}

pub(super) fn verify_source_path_binding(
    loaded_path: &Path,
    recorded_source: &Path,
) -> Result<(), PlatformError> {
    if normalize_binding_path(loaded_path) != normalize_binding_path(recorded_source) {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "instance data.path changed since upgrade prepare; re-run `ocd upgrade prepare`",
        ));
    }
    Ok(())
}

fn verify_staged_fingerprint(
    inst: &UpgradeInstanceOperation,
    env_file: Option<&Path>,
    ocd_root: &Path,
    scope: ServiceScope,
    expected_workerd: Option<&str>,
) -> Result<(), PlatformError> {
    if !inst.staged_data_dir.is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "prepared staging directory is missing; re-run `ocd upgrade prepare`",
        ));
    }
    let loaded = load_platform_config_with_env_for_scope_from(
        &inst.config_path,
        env_file,
        config_startup_cwd(&inst.config_path, ocd_root),
        scope,
    )?;
    verify_source_path_binding(&loaded.config.data.path, &inst.source_data_dir)?;
    let env = loaded.env;
    let mut cfg = loaded.config.data;
    cfg.path = inst.staged_data_dir.clone();
    if let Ok(rel) = cfg.master_key_file.strip_prefix(&inst.source_data_dir) {
        cfg.master_key_file = inst.staged_data_dir.join(rel);
    }
    let report = PlatformStorage::preflight_upgrade_report_with_env(
        &cfg,
        PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            expected_workerd_version: expected_workerd.map(str::to_owned),
            ..PreflightLimits::default()
        },
        |name| env.get_or_process(name),
    )?;
    if report.status != PreflightStatus::CompatibleInPlace {
        return Err(report.to_platform_error().unwrap_or_else(|| {
            PlatformError::new(
                ErrorCode::MigrationFailed,
                "staged target root failed pre-switch verification",
            )
        }));
    }
    Ok(())
}

async fn quiesced_reverify_or_recopy(
    record: &mut UpgradeOperationRecord,
    ocd_root: &Path,
    expected_workerd: Option<&str>,
    conversion_overrides: &HashMap<VersionId, VersionConversionOverride>,
) -> Result<Vec<DataDir>, PlatformError> {
    let now_ms =
        i64::try_from(install_receipt::unix_ms_now(SystemTime::now())?).unwrap_or(i64::MAX);
    let mut source_locks = Vec::with_capacity(record.instances.len());
    let scope = record.scope;
    for inst in &mut record.instances {
        let loaded = load_platform_config_with_env_for_scope_from(
            &inst.config_path,
            record.env_file.as_deref(),
            config_startup_cwd(&inst.config_path, ocd_root),
            scope,
        )?;
        verify_source_path_binding(&loaded.config.data.path, &inst.source_data_dir)?;
        // Retain every source exclusive lock until ALL instances finish promotion (1-R2).
        // Initialized sources must have a valid lock file; never proceed unlocked if missing.
        source_locks.push(DataDir::acquire_existing_offline(&loaded.config.data)?);
        let mut limits = PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            expected_workerd_version: expected_workerd.map(str::to_owned),
            ..PreflightLimits::default()
        };
        let current =
            preflight_loaded_platform_config(&loaded.config, &loaded.env, &mut limits).await?;
        if matches!(
            current.status,
            PreflightStatus::Corrupt | PreflightStatus::Blocked
        ) {
            return Err(current.to_platform_error().unwrap_or_else(|| {
                PlatformError::new(
                    ErrorCode::MigrationFailed,
                    "source instance failed quiesced service preflight before cutover",
                )
            }));
        }
        if current.deferred_object_verification {
            return Err(PlatformError::new(
                ErrorCode::ObjectStorageIntegrityError,
                "object reference verification remained deferred under quiescence",
            ));
        }
        let current_fp = current.manifest_fingerprint.clone().unwrap_or_default();
        let was_deferred = inst.deferred_object_verification;
        inst.deferred_object_verification = false;
        if !was_deferred
            && !has_hybrid_or_do_stores(&loaded.config.data.path)
            && current_fp == inst.source_manifest_fingerprint
        {
            inst.source_control_identity =
                rollback::control_db_file_identity(&loaded.config.data.path);
            inst.target_control_identity =
                rollback::control_db_file_identity(&inst.staged_data_dir);
            continue;
        }
        // Online writes happened between `prepare` and `switch`, or Hybrid/DO stores exist,
        // or object verification was deferred: perform a final quiesced offline copy.
        let quiesced_parent = record.staging_root.join("quiesced");
        open_compute_storage::fs::ensure_dir_secure(&quiesced_parent)?;
        let refreshed_staging = quiesced_parent.join(&inst.instance_id);
        if refreshed_staging.exists() {
            let _ = fs::remove_dir_all(&refreshed_staging);
        }
        let conversions = resolve_conversions_for_instance(
            &loaded.config,
            &loaded.env,
            ocd_root,
            &record.staging_root,
            conversion_overrides,
            now_ms,
        )
        .await?;
        let request = CopyMigrationRequest {
            source_data_dir: loaded.config.data.path.clone(),
            staged_target_dir: refreshed_staging.clone(),
            master_key_file: loaded.config.data.master_key_file.clone(),
            master_key_env: loaded.config.data.master_key_env.clone(),
            busy_timeout_ms: loaded.config.data.sqlite_busy_timeout_ms,
            min_free_bytes: loaded.config.data.free_space_hard_bytes,
            expected_workerd_version: expected_workerd.map(str::to_owned),
            version_conversions: conversions,
            now_ms,
        };
        let env_for_migrate = loaded.env.clone();
        let verification = tokio::task::spawn_blocking(move || {
            migrate_data_root_to_staging_with_env(&request, move |name| {
                env_for_migrate.get_or_process(name)
            })
        })
        .await
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::MigrationFailed,
                "quiesced final copy migration task failed",
            )
        })??;
        materialize_staged_assets(&loaded.config, &loaded.env, &refreshed_staging).await?;
        verify_staged_isolated_restart(
            &loaded.config.data,
            &loaded.env,
            &loaded.config.data.path,
            &refreshed_staging,
            &inst.instance_id,
            verification.preserved_deployments,
        )?;
        inst.staged_data_dir = refreshed_staging;
        inst.source_control_identity = rollback::control_db_file_identity(&loaded.config.data.path);
        inst.target_control_identity = rollback::control_db_file_identity(&inst.staged_data_dir);
        inst.source_manifest_fingerprint = verification.source_manifest_fingerprint.clone();
        inst.target_manifest_fingerprint = verification.target_manifest_fingerprint.clone();
        inst.verification = verification;
    }
    Ok(source_locks)
}

async fn materialize_staged_assets(
    config: &open_compute_core::PlatformConfig,
    env: &InstanceEnv,
    staged_root: &Path,
) -> Result<(), PlatformError> {
    let assets_dir = crate::workerd_assets::prepare_workerd_assets_dir(staged_root)?;
    let mut data_cfg = config.data.clone();
    data_cfg.path = staged_root.to_path_buf();
    if let Ok(rel) = config.data.master_key_file.strip_prefix(&config.data.path) {
        data_cfg.master_key_file = staged_root.join(rel);
    }
    let env_for_assets = env.clone();
    let blobs = tokio::task::spawn_blocking(move || {
        let mut hardening = open_compute_core::HardeningConfig::default();
        hardening.emergency_reserve_bytes = hardening
            .emergency_reserve_bytes
            .min(data_cfg.free_space_hard_bytes.saturating_sub(1));
        let storage = PlatformStorage::bootstrap_with_hardening_and_workerd_with_env(
            &data_cfg,
            &hardening,
            &SystemClock,
            None,
            |name| env_for_assets.get_or_process(name),
        )?;
        let instance_id = storage.identity().instance_id;
        let workers = open_compute_storage::worker_repository::WorkerRepository::new(storage.db());
        let assets_repo = open_compute_storage::assets::VersionAssetsRepository::new(storage.db());
        let mut unique = std::collections::BTreeMap::<String, u64>::new();
        for worker in workers.list_workers(instance_id)? {
            for version in workers.list_versions(instance_id, worker.id)? {
                if version.state
                    == open_compute_storage::worker_repository::VersionState::Tombstoned
                {
                    continue;
                }
                for (digest, size) in assets_repo.list_asset_blobs(version.id)? {
                    unique.insert(hex::encode(digest), size);
                }
            }
        }
        Ok::<_, PlatformError>(unique)
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::MigrationFailed,
            "staged static asset inventory task failed",
        )
    })??;
    if blobs.is_empty() {
        return Ok(());
    }
    let backend = match &config.object_storage {
        open_compute_core::ObjectStorageConfig::Local(local) => {
            let mut local_cfg = local.clone();
            if let Ok(rel) = local.path.strip_prefix(&config.data.path) {
                let staged_objects = staged_root.join(rel);
                if staged_objects.is_dir() {
                    local_cfg.path = staged_objects;
                }
            }
            open_compute_artifacts::ObjectBackend::open_local_readonly(
                &local_cfg,
                open_compute_artifacts::R2_MAX_MULTIPART_OBJECT_BYTES,
            )?
            .0
        }
        open_compute_core::ObjectStorageConfig::S3(s3) => {
            let creds = open_compute_artifacts::resolve_s3_credentials_with(s3, env)?;
            open_compute_artifacts::ObjectBackend::connect_s3(
                s3,
                &creds,
                open_compute_artifacts::R2_MAX_MULTIPART_OBJECT_BYTES,
            )?
        }
    };
    let artifacts = open_compute_artifacts::ArtifactStore::new(backend);
    for (sha256, size) in blobs {
        crate::workerd_assets::materialize_asset_from_store(
            &assets_dir,
            &artifacts,
            None,
            &sha256,
            size,
        )
        .await?;
    }
    Ok(())
}

fn swap_instance_directories(
    source: &Path,
    staged: &Path,
    retained: &Path,
) -> Result<(), PlatformError> {
    if retained.exists() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "retained pre-upgrade directory path already exists",
        ));
    }
    fs::rename(source, retained).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to move source data directory to retained pre-upgrade path",
        )
    })?;
    if fs::rename(staged, source).is_err() {
        let comp = fs::rename(retained, source);
        super::sync_parent(source);
        if comp.is_err() {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to promote staged target directory and failed to restore retained source directory",
            ));
        }
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to promote staged target directory to live data path",
        ));
    }
    super::sync_parent(source);
    Ok(())
}

fn verify_live_target_root(
    inst: &UpgradeInstanceOperation,
    env_file: Option<&Path>,
    ocd_root: &Path,
    scope: ServiceScope,
    expected_workerd: Option<&str>,
) -> Result<(), PlatformError> {
    let loaded = load_platform_config_with_env_for_scope_from(
        &inst.config_path,
        env_file,
        config_startup_cwd(&inst.config_path, ocd_root),
        scope,
    )?;
    verify_source_path_binding(&loaded.config.data.path, &inst.source_data_dir)?;
    let storage = PlatformStorage::bootstrap_with_hardening_and_workerd_with_env(
        &loaded.config.data,
        &loaded.config.hardening,
        &SystemClock,
        expected_workerd.map(str::to_owned),
        |name| loaded.env.get_or_process(name),
    )?;
    if storage.identity().instance_id.as_str() != inst.instance_id {
        return Err(PlatformError::new(
            ErrorCode::MigrationFailed,
            "live target root identity mismatch before opening writes",
        ));
    }
    // Initialize scheduler tables and execute production startup schema inspection
    // BEFORE recording OpenedWrites.
    drop(open_compute_storage::scheduler::SchedulerStore::open(
        &storage.data_dir().control_db_path(),
        loaded.config.data.sqlite_busy_timeout_ms,
        open_compute_core::wall_time_ms(),
        storage.identity().instance_id,
    )?);
    open_compute_storage::schema_inspection::inspect_current_schema(
        storage.data_dir(),
        storage.db(),
        loaded.config.data.sqlite_busy_timeout_ms,
    )?;
    drop(storage);
    Ok(())
}

pub(super) fn has_hybrid_or_do_stores(data_root: &Path) -> bool {
    data_root.join("kv").join("workerd-do").is_dir()
        || data_root.join("kv").join("workerd-blobs").is_dir()
        || data_root.join("d1").join("workerd-do").is_dir()
        || data_root.join("do").is_dir()
}

pub(super) fn capture_running_instance_ids(
    registry: &InstanceRegistry,
    scope: ServiceScope,
) -> Option<Vec<String>> {
    let views = read_daemon(registry.root_for(scope)).ok().flatten()?;
    Some(
        views
            .into_iter()
            .filter(|view| matches!(view.state.as_str(), "running" | "starting"))
            .map(|view| view.instance_id)
            .collect(),
    )
}

fn retained_old_path(source: &Path, operation_id: &str) -> Result<PathBuf, PlatformError> {
    let leaf = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "source data directory has no valid UTF-8 leaf name",
            )
        })?;
    Ok(source.with_file_name(format!(".{leaf}.pre-upgrade-{operation_id}")))
}

fn io_err() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "failed to write upgrade output")
}
