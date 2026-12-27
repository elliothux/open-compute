//! Service-level read-only upgrade preflight covering config, storage, DO, Artifacts, and objects.

use crate::config_load::{InstanceEnv, load_platform_config_with_env_from};
use crate::instance_registry::{InstanceRegistry, RegisteredEntryInspection, ServiceScope};
use open_compute_artifacts::{
    ObjectBackend, ObjectKey, R2_MAX_MULTIPART_OBJECT_BYTES, resolve_s3_credentials_with,
};
use open_compute_core::{ErrorCode, ObjectStorageConfig, PlatformConfig, PlatformError};
use open_compute_storage::PlatformStorage;
use open_compute_storage::upgrade_preflight::{
    PREFLIGHT_REPORT_SCHEMA_VERSION, PreflightDatabaseKind, PreflightFinding,
    PreflightFindingCategory, PreflightLimits, PreflightStatus, UpgradePreflightReport,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

const OBJECT_VERIFY_BATCH_SIZE: usize = 64;

/// One instance entry in a multi-instance scope upgrade plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedInstancePreflight {
    /// Registered configuration path.
    pub config_path: String,
    /// Optional operator display name.
    pub name: Option<String>,
    /// Detailed per-instance storage and object preflight report.
    pub report: UpgradePreflightReport,
}

/// Complete read-only upgrade plan across all registered instances in one OCD scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeUpgradePlanReport {
    /// Report schema version (1).
    pub schema_version: u32,
    /// Target binary version producing the plan.
    pub binary_version: String,
    /// Selected OCD service scope (`user` or `system`).
    pub scope: String,
    /// Overall verdict across every registered instance in `scope`.
    pub overall_status: PreflightStatus,
    /// Per-instance preflight verdicts in registration order.
    pub instances: Vec<PlannedInstancePreflight>,
}

impl ScopeUpgradePlanReport {
    /// True when every registered instance is safe for in-place upgrade.
    #[must_use]
    pub fn is_in_place_compatible(&self) -> bool {
        self.instances
            .iter()
            .all(|entry| entry.report.is_in_place_compatible())
    }

    /// True when no instance is corrupt or blocked, and at least one requires copy-based migration.
    #[must_use]
    pub fn requires_copy_migration(&self) -> bool {
        self.overall_status == PreflightStatus::MigrationRequired
    }

    /// Render a concise, sanitized human-readable plan.
    pub fn write_text(&self, out: &mut impl Write) -> Result<(), PlatformError> {
        let io_err = |_| PlatformError::new(ErrorCode::Internal, "failed to write upgrade plan");
        writeln!(
            out,
            "UPGRADE_CHECK_PLAN binary={} scope={} instances={} status={}",
            self.binary_version,
            self.scope,
            self.instances.len(),
            self.overall_status.as_str(),
        )
        .map_err(io_err)?;
        for entry in &self.instances {
            writeln!(
                out,
                "UPGRADE_CHECK_ENTRY config={} name={} status={} instance={}",
                entry.config_path,
                entry.name.as_deref().unwrap_or("-"),
                entry.report.status.as_str(),
                entry.report.instance_id.as_deref().unwrap_or("unknown"),
            )
            .map_err(io_err)?;
            entry.report.write_text(out)?;
        }
        Ok(())
    }
}

/// Run complete read-only preflight for one explicit instance configuration path.
pub async fn preflight_instance_config(
    config_path: &Path,
    startup_cwd: &Path,
    limits: PreflightLimits,
) -> Result<UpgradePreflightReport, PlatformError> {
    preflight_instance_config_with_env(config_path, None, startup_cwd, limits).await
}

/// Run complete read-only preflight for one config path with an optional explicit `--env-file`.
pub async fn preflight_instance_config_with_env(
    config_path: &Path,
    env_file: Option<&Path>,
    startup_cwd: &Path,
    mut limits: PreflightLimits,
) -> Result<UpgradePreflightReport, PlatformError> {
    let loaded = load_platform_config_with_env_from(config_path, env_file, startup_cwd)?;
    preflight_loaded_platform_config(&loaded.config, &loaded.env, &mut limits).await
}

/// Run complete read-only preflight for one already-loaded [`PlatformConfig`] and [`InstanceEnv`].
pub async fn preflight_loaded_platform_config(
    config: &PlatformConfig,
    env: &InstanceEnv,
    limits: &mut PreflightLimits,
) -> Result<UpgradePreflightReport, PlatformError> {
    let started = Instant::now();
    if limits.expected_workerd_version.is_none()
        && let Ok((lock, _)) = open_compute_runtime::embedded_runtime_lock()
    {
        limits.expected_workerd_version = Some(lock.expected_version_output);
    }
    if limits.system_object_prefix.is_none() {
        limits.system_object_prefix = Some(system_prefix_for(&config.object_storage));
    }
    if limits.min_free_bytes == 0 {
        limits.min_free_bytes = config.data.free_space_hard_bytes;
    }

    let data_config = config.data.clone();
    let storage_limits = limits.clone();
    let env_for_preflight = env.clone();
    let mut report = tokio::task::spawn_blocking(move || {
        PlatformStorage::preflight_upgrade_report_with_env(
            &data_config,
            storage_limits,
            move |name| env_for_preflight.get_or_process(name),
        )
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::MigrationFailed,
            "upgrade preflight storage task failed",
        )
    })??;

    if report.inventory.is_some() {
        verify_object_storage_references(config, env, &mut report, started, limits).await;
        report.recompute_status();
    }
    Ok(report)
}

/// Enumerate and preflight every registered instance in `scope` (never skipping stopped instances).
pub async fn plan_scope_upgrade(
    registry: &InstanceRegistry,
    scope: ServiceScope,
    limits: PreflightLimits,
) -> Result<ScopeUpgradePlanReport, PlatformError> {
    plan_scope_upgrade_with_env(registry, scope, None, limits).await
}

/// Enumerate and preflight every registered instance in `scope` with an optional `--env-file`.
pub async fn plan_scope_upgrade_with_env(
    registry: &InstanceRegistry,
    scope: ServiceScope,
    env_file: Option<&Path>,
    limits: PreflightLimits,
) -> Result<ScopeUpgradePlanReport, PlatformError> {
    let entries = registry.inspect_scope_entries(scope)?;
    let root = registry.root_for(scope);
    let mut instances = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            RegisteredEntryInspection::Healthy(record) => {
                let report = preflight_instance_config_with_env(
                    record.config_path(),
                    env_file,
                    root,
                    limits.clone(),
                )
                .await?;
                instances.push(PlannedInstancePreflight {
                    config_path: record.canonical_config_path,
                    name: record.name,
                    report,
                });
            }
            RegisteredEntryInspection::MissingData {
                config_path, name, ..
            } => {
                let report = match preflight_instance_config_with_env(
                    &config_path,
                    env_file,
                    root,
                    limits.clone(),
                )
                .await
                {
                    Ok(report) => report,
                    Err(_) => {
                        let mut report = empty_error_report(PreflightFinding::new(
                            PreflightFindingCategory::MissingDatabase,
                            PreflightDatabaseKind::Control,
                            "root_inspect",
                            "registered instance data directory or control.sqlite is missing",
                            "restore the missing data directory from backup or unregister the stale instance",
                        ));
                        report.recompute_status();
                        report
                    }
                };
                instances.push(PlannedInstancePreflight {
                    config_path: config_path.to_string_lossy().into_owned(),
                    name,
                    report,
                });
            }
            RegisteredEntryInspection::Invalid { config_path, .. } => {
                // Config might still be valid while storage is at an older/incompatible schema.
                let report = match load_platform_config_with_env_from(&config_path, env_file, root)
                {
                    Ok(loaded) => {
                        let mut instance_limits = limits.clone();
                        preflight_loaded_platform_config(
                            &loaded.config,
                            &loaded.env,
                            &mut instance_limits,
                        )
                        .await?
                    }
                    Err(_) => {
                        let mut report = empty_error_report(PreflightFinding::new(
                            PreflightFindingCategory::ConfigInvalid,
                            PreflightDatabaseKind::Control,
                            "config_load",
                            "registered instance configuration is missing or invalid",
                            "repair the reported compute.toml configuration before retrying upgrade",
                        ));
                        report.recompute_status();
                        report
                    }
                };
                instances.push(PlannedInstancePreflight {
                    config_path: config_path.to_string_lossy().into_owned(),
                    name: None,
                    report,
                });
            }
        }
    }
    let overall_status = aggregate_status(&instances);
    Ok(ScopeUpgradePlanReport {
        schema_version: PREFLIGHT_REPORT_SCHEMA_VERSION,
        binary_version: env!("CARGO_PKG_VERSION").to_owned(),
        scope: scope.as_str().to_owned(),
        overall_status,
        instances,
    })
}

fn aggregate_status(instances: &[PlannedInstancePreflight]) -> PreflightStatus {
    if instances
        .iter()
        .any(|entry| entry.report.status == PreflightStatus::Corrupt)
    {
        return PreflightStatus::Corrupt;
    }
    if instances
        .iter()
        .any(|entry| entry.report.status == PreflightStatus::Blocked)
    {
        return PreflightStatus::Blocked;
    }
    if instances
        .iter()
        .any(|entry| entry.report.status == PreflightStatus::MigrationRequired)
    {
        return PreflightStatus::MigrationRequired;
    }
    PreflightStatus::CompatibleInPlace
}

fn empty_error_report(finding: PreflightFinding) -> UpgradePreflightReport {
    UpgradePreflightReport {
        schema_version: PREFLIGHT_REPORT_SCHEMA_VERSION,
        binary_version: env!("CARGO_PKG_VERSION").to_owned(),
        instance_id: None,
        source_last_started_version: None,
        status: PreflightStatus::Blocked,
        databases: Vec::new(),
        findings: vec![finding],
        inventory: None,
        manifest_fingerprint: None,
        deferred_object_verification: false,
    }
}

fn system_prefix_for(config: &ObjectStorageConfig) -> String {
    let raw = match config {
        ObjectStorageConfig::Local(local) => local.prefix.as_str(),
        ObjectStorageConfig::S3(s3) => s3.prefix.as_str(),
    };
    if raw.ends_with('/') {
        raw.to_owned()
    } else {
        format!("{raw}/")
    }
}

async fn verify_object_storage_references(
    config: &PlatformConfig,
    env: &InstanceEnv,
    report: &mut UpgradePreflightReport,
    started: Instant,
    limits: &PreflightLimits,
) {
    let Some(inventory) = report.inventory.clone() else {
        return;
    };
    let bound_kind = inventory.object_backend_kind;
    let bound_authority = inventory.object_authority_sha256.as_deref();
    if let Some(expected_kind) = bound_kind
        && expected_kind != config.object_storage.kind()
    {
        report.findings.push(PreflightFinding::new(
            PreflightFindingCategory::ObjectAuthorityMismatch,
            PreflightDatabaseKind::ObjectStorage,
            "objects_verify",
            "configured object storage backend kind does not match the stored instance binding",
            "restore the original [storage] backend configuration before upgrading",
        ));
        return;
    }

    // If the instance has never bound object storage AND has no immutable references, nothing to check.
    if bound_kind.is_none() && inventory.immutable_references.is_empty() {
        return;
    }

    let backend = match connect_readonly_object_backend(
        config,
        env,
        report.instance_id.as_deref(),
        bound_authority,
    ) {
        Ok(Some(backend)) => backend,
        Ok(None) => {
            // Explicitly record deferred object verification so cutover cannot accept an
            // incomplete preflight without completing object head checks under quiescence.
            report.deferred_object_verification = true;
            return;
        }
        Err(finding) => {
            report.findings.push(*finding);
            return;
        }
    };

    let mut missing_count = 0_u64;
    for batch in inventory
        .immutable_references
        .chunks(OBJECT_VERIFY_BATCH_SIZE)
    {
        for reference in batch {
            let Some(remaining) = limits.max_total_duration.checked_sub(started.elapsed()) else {
                report.findings.push(PreflightFinding::new(
                    PreflightFindingCategory::PreflightTimeout,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "object reference verification exceeded the bounded preflight deadline",
                    "verify object storage latency and retry upgrade preflight",
                ));
                return;
            };
            let Ok(key) = ObjectKey::new(&reference.object_key) else {
                missing_count += 1;
                continue;
            };
            let head = tokio::time::timeout(
                remaining,
                backend.head(&key, open_compute_artifacts::HeadOptions::default()),
            )
            .await;
            match head {
                Ok(Ok(meta))
                    if if matches!(
                        reference.role.as_str(),
                        "kv_backup_manifest" | "d1_backup_manifest"
                    ) {
                        meta.size > 0
                    } else {
                        meta.size == reference.size
                    } => {}
                Ok(Ok(_)) | Ok(Err(_)) => {
                    missing_count += 1;
                }
                Err(_) => {
                    report.findings.push(PreflightFinding::new(
                        PreflightFindingCategory::PreflightTimeout,
                        PreflightDatabaseKind::ObjectStorage,
                        "objects_verify",
                        "object reference lookup timed out during upgrade preflight",
                        "verify object storage connectivity and retry upgrade preflight",
                    ));
                    return;
                }
            }
        }
    }
    if missing_count > 0 {
        let mut finding = PreflightFinding::new(
            PreflightFindingCategory::MissingObjectReference,
            PreflightDatabaseKind::ObjectStorage,
            "objects_verify",
            "one or more referenced immutable objects are missing or mismatched in object storage",
            "restore the missing objects from backup before switching over; retain the original installation",
        );
        finding.affected_resources = missing_count;
        report.findings.push(finding);
    }
}

fn connect_readonly_object_backend(
    config: &PlatformConfig,
    env: &InstanceEnv,
    instance_id: Option<&str>,
    bound_authority: Option<&str>,
) -> Result<Option<ObjectBackend>, Box<PreflightFinding>> {
    match &config.object_storage {
        ObjectStorageConfig::Local(local) => {
            // Lock-free read-only inspection works even while a live daemon holds `backend.lock`.
            let (discovered_instance, authority_sha, _) =
                ObjectBackend::inspect_local_authority(local).map_err(|_| {
                    Box::new(PreflightFinding::new(
                        PreflightFindingCategory::ObjectAuthorityMismatch,
                        PreflightDatabaseKind::ObjectStorage,
                        "objects_verify",
                        "local object storage authority directory is missing or invalid",
                        "verify local [storage] path and ownership before upgrading",
                    ))
                })?;
            if let Some(expected_id) = instance_id
                && discovered_instance.as_str() != expected_id
            {
                return Err(Box::new(PreflightFinding::new(
                    PreflightFindingCategory::ObjectAuthorityMismatch,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "local object storage authority belongs to a different instance",
                    "verify the [storage] directory matches this instance before upgrading",
                )));
            }
            if let Some(expected_auth) = bound_authority
                && hex::encode(authority_sha) != expected_auth
            {
                return Err(Box::new(PreflightFinding::new(
                    PreflightFindingCategory::ObjectAuthorityMismatch,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "local object storage authority fingerprint does not match stored identity",
                    "verify the [storage] configuration matches this instance before upgrading",
                )));
            }
            match ObjectBackend::open_local_readonly(local, R2_MAX_MULTIPART_OBJECT_BYTES) {
                Ok((backend, _)) => Ok(Some(backend)),
                Err(err) if err.code() == ErrorCode::DataDirInUse => Ok(None),
                Err(_) => Err(Box::new(PreflightFinding::new(
                    PreflightFindingCategory::ObjectAuthorityMismatch,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "local object storage authority directory could not be opened",
                    "verify local [storage] path and ownership before upgrading",
                ))),
            }
        }
        ObjectStorageConfig::S3(s3) => {
            let credentials = resolve_s3_credentials_with(s3, env).map_err(|_| {
                Box::new(PreflightFinding::new(
                    PreflightFindingCategory::ObjectAuthorityMismatch,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "S3 object storage credentials are unavailable for preflight verification",
                    "ensure S3 credential files or environment variables are present before upgrading",
                ))
            })?;
            let backend =
                ObjectBackend::connect_s3(s3, &credentials, R2_MAX_MULTIPART_OBJECT_BYTES)
                    .map_err(|_| {
                        Box::new(PreflightFinding::new(
                            PreflightFindingCategory::ObjectAuthorityMismatch,
                            PreflightDatabaseKind::ObjectStorage,
                            "objects_verify",
                            "failed to initialize S3 object storage client for preflight",
                            "verify S3 endpoint and bucket configuration before upgrading",
                        ))
                    })?;
            if let Some(expected_auth) = bound_authority
                && hex::encode(backend.authority_sha256()) != expected_auth
            {
                return Err(Box::new(PreflightFinding::new(
                    PreflightFindingCategory::ObjectAuthorityMismatch,
                    PreflightDatabaseKind::ObjectStorage,
                    "objects_verify",
                    "S3 object storage authority fingerprint does not match stored identity",
                    "verify the [storage] endpoint, bucket, and prefix match this instance",
                )));
            }
            Ok(Some(backend))
        }
    }
}
