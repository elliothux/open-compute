//! Rollback, root-identity/fingerprint verification, and daemon recovery for 4-step upgrades.

use super::config_startup_cwd;
use crate::config_load::load_platform_config_with_env_for_scope_from;
use crate::instance_ops::{INSTANCE_READY_TIMEOUT, read_daemon, wait_scoped_daemon_state};
use crate::instance_registry::{InstanceRegistry, ServiceScope};
use crate::release_upgrade::state::{UpgradeInstanceOperation, UpgradeOperationRecord};
use crate::run::daemon_control::{ControlRequest, ControlResponse, InstanceView, exchange};
use crate::service_manager::ServiceManager;
use open_compute_core::{ErrorCode, InstanceId, PlatformError};
use open_compute_storage::PlatformStorage;
use open_compute_storage::upgrade_preflight::{
    PreflightLimits, PreflightStatus, UpgradePreflightReport,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

const RESTORE_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) fn restart_and_reconcile_daemon(
    registry: &InstanceRegistry,
    scope: ServiceScope,
    manager: &dyn ServiceManager,
    running_ids: Option<&[String]>,
) -> Result<(), PlatformError> {
    manager.start(scope)?;
    wait_scoped_daemon_state(registry, manager, scope, true)?;
    restore_running_instance_set(registry, scope, running_ids)
}

pub(in crate::release_upgrade) fn restore_running_instance_set(
    registry: &InstanceRegistry,
    scope: ServiceScope,
    running_ids: Option<&[String]>,
) -> Result<(), PlatformError> {
    let Some(target_ids) = running_ids else {
        return Ok(());
    };
    let root = registry.root_for(scope);
    restore_running_instance_set_with(
        target_ids,
        INSTANCE_READY_TIMEOUT,
        RESTORE_POLL_INTERVAL,
        || read_daemon(root),
        |request| exchange(root, request),
    )
}

pub(in crate::release_upgrade) fn restore_running_instance_set_with(
    target_ids: &[String],
    timeout: Duration,
    poll_interval: Duration,
    mut read_views: impl FnMut() -> Result<Option<Vec<InstanceView>>, PlatformError>,
    mut send_control: impl FnMut(&ControlRequest) -> Result<ControlResponse, PlatformError>,
) -> Result<(), PlatformError> {
    let Some(initial_views) = read_views()? else {
        return Err(PlatformError::new(
            ErrorCode::RuntimeUnavailable,
            "daemon control is unavailable while restoring running instances",
        ));
    };
    let wanted: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
    for target_id in &wanted {
        if !initial_views
            .iter()
            .any(|view| view.instance_id == *target_id)
        {
            return Err(PlatformError::new(
                ErrorCode::InstanceNotFound,
                "previously running instance is missing from daemon state",
            ));
        }
    }
    for view in &initial_views {
        let should_run = wanted.contains(view.instance_id.as_str());
        let Ok(instance_id) = view.instance_id.parse::<InstanceId>() else {
            if should_run {
                return Err(PlatformError::new(
                    ErrorCode::InstanceRegistryInvalid,
                    "previously running instance id is invalid",
                ));
            }
            continue;
        };
        let is_active_or_starting = matches!(view.state.as_str(), "running" | "starting");
        if should_run && !is_active_or_starting {
            let response = send_control(&ControlRequest::Start { instance_id })?;
            if !response.ok {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeUnavailable,
                    "daemon rejected starting previously running instance",
                ));
            }
        } else if !should_run && is_active_or_starting {
            let response = send_control(&ControlRequest::Stop { instance_id })?;
            if !response.ok {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeUnavailable,
                    "daemon rejected stopping previously stopped instance",
                ));
            }
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        let Some(views) = read_views()? else {
            return Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "daemon control became unavailable while waiting for restored instances",
            ));
        };
        let mut all_ready = true;
        for target_id in &wanted {
            let Some(view) = views.iter().find(|view| view.instance_id == *target_id) else {
                return Err(PlatformError::new(
                    ErrorCode::InstanceNotFound,
                    "previously running instance disappeared while restoring daemon state",
                ));
            };
            if view.state == "failed" {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeUnavailable,
                    "previously running instance failed while restoring daemon state",
                ));
            }
            if view.state != "running" {
                all_ready = false;
            }
        }
        for view in &views {
            if !wanted.contains(view.instance_id.as_str()) && view.state != "stopped" {
                all_ready = false;
            }
        }
        if all_ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "timed out waiting for daemon instances to reach restored state",
            ));
        }
        std::thread::sleep(poll_interval);
    }
}

pub(super) fn rollback_pre_write_directories(
    record: &mut UpgradeOperationRecord,
    ocd_root: &Path,
    expected_workerd: Option<&str>,
) -> Result<(), PlatformError> {
    // Validate switched instances whose retained root is missing before mutating sibling roots.
    for inst in &record.instances {
        if !inst.retained_old_data_dir.exists() && inst.switched {
            verify_missing_retained_switched_root(
                inst,
                record.env_file.as_deref(),
                record.scope,
                ocd_root,
                expected_workerd,
            )?;
        }
    }
    let aborted_root = record.staging_root.join("aborted-targets");
    let env_file = record.env_file.clone();
    let scope = record.scope;
    for inst in &mut record.instances {
        if inst.retained_old_data_dir.exists() {
            verify_root_identity(&inst.retained_old_data_dir, &inst.instance_id)?;
            if inst.source_data_dir.exists() {
                if !inst.switched && inst.staged_data_dir.exists() {
                    return Err(PlatformError::new(
                        ErrorCode::PathInvalid,
                        "retained and staged directories both exist while source root is present; inspect before recovery",
                    ));
                }
                open_compute_storage::fs::ensure_dir_secure(&aborted_root)?;
                let aside = aborted_root.join(format!(
                    "{}-{}",
                    inst.instance_id,
                    Uuid::now_v7().as_hyphenated()
                ));
                fs::rename(&inst.source_data_dir, &aside).map_err(|_| {
                    PlatformError::new(
                        ErrorCode::PathInvalid,
                        "failed to move aborted target directory aside during recovery",
                    )
                })?;
            }
            fs::rename(&inst.retained_old_data_dir, &inst.source_data_dir).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to restore retained pre-upgrade directory during recovery",
                )
            })?;
            super::super::sync_parent(&inst.source_data_dir);
            if inst.retained_old_data_dir.exists() || !inst.source_data_dir.exists() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "rollback did not restore original source data directory",
                ));
            }
            verify_root_identity(&inst.source_data_dir, &inst.instance_id)?;
            inst.switched = false;
        } else if inst.switched {
            verify_missing_retained_switched_root(
                inst,
                env_file.as_deref(),
                scope,
                ocd_root,
                expected_workerd,
            )?;
            inst.switched = false;
        } else {
            if !inst.source_data_dir.exists() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "rollback did not restore original source data directory",
                ));
            }
            verify_root_identity(&inst.source_data_dir, &inst.instance_id)?;
            inst.switched = false;
        }
    }
    Ok(())
}

pub(super) fn control_db_file_identity(root: &Path) -> Option<(u64, u64)> {
    let file =
        open_compute_host::open_regular_nofollow(&root.join("control.sqlite"), false, false, false)
            .ok()?;
    open_compute_host::file_identity(&file).ok()
}

fn preflight_source_root(
    inst: &UpgradeInstanceOperation,
    env_file: Option<&Path>,
    scope: ServiceScope,
    ocd_root: &Path,
    expected_workerd: Option<&str>,
) -> Result<UpgradePreflightReport, PlatformError> {
    let loaded = load_platform_config_with_env_for_scope_from(
        &inst.config_path,
        env_file,
        config_startup_cwd(&inst.config_path, ocd_root),
        scope,
    )?;
    let mut cfg = loaded.config.data;
    if let Ok(rel) = cfg.master_key_file.strip_prefix(&cfg.path) {
        cfg.master_key_file = inst.source_data_dir.join(rel);
    }
    cfg.path = inst.source_data_dir.clone();
    PlatformStorage::preflight_upgrade_report_with_env(
        &cfg,
        PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            expected_workerd_version: expected_workerd.map(str::to_owned),
            ..PreflightLimits::default()
        },
        |name| loaded.env.get_or_process(name),
    )
}

fn verify_missing_retained_switched_root(
    inst: &UpgradeInstanceOperation,
    env_file: Option<&Path>,
    scope: ServiceScope,
    ocd_root: &Path,
    expected_workerd: Option<&str>,
) -> Result<(), PlatformError> {
    if !inst.source_data_dir.exists() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "rollback did not restore original source data directory",
        ));
    }
    verify_root_identity(&inst.source_data_dir, &inst.instance_id)?;
    if let (Some(src_id), Some(tgt_id), Some(cur_id)) = (
        inst.source_control_identity,
        inst.target_control_identity,
        control_db_file_identity(&inst.source_data_dir),
    ) && src_id != tgt_id
    {
        if cur_id != src_id {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "retained pre-upgrade directory is missing while switched flag is set and live control.sqlite identity does not match original pre-upgrade root",
            ));
        }
        let report = preflight_source_root(inst, env_file, scope, ocd_root, expected_workerd)?;
        if report.status == PreflightStatus::Corrupt {
            return Err(report.to_platform_error().unwrap_or_else(|| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "restored original source data directory failed storage integrity check",
                )
            }));
        }
        return Ok(());
    }
    // Legacy records lacking stored file identities fall back to manifest fingerprint comparison.
    if inst.source_manifest_fingerprint.is_empty()
        || inst.source_manifest_fingerprint == inst.target_manifest_fingerprint
    {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "retained pre-upgrade directory is missing while switched flag is set and source fingerprint cannot distinguish original root",
        ));
    }
    let report = preflight_source_root(inst, env_file, scope, ocd_root, expected_workerd)?;
    if report.manifest_fingerprint.as_deref() != Some(inst.source_manifest_fingerprint.as_str()) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "retained pre-upgrade directory is missing while switched flag is set and live root does not match original pre-upgrade fingerprint",
        ));
    }
    Ok(())
}

fn verify_root_identity(root: &Path, expected_instance_id: &str) -> Result<(), PlatformError> {
    open_compute_storage::upgrade_migrate::verify_data_root_instance_id(root, expected_instance_id)
}
