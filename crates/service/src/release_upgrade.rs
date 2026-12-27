//! Formal release download, `ocd upgrade`, and `ocd uninstall`.

use crate::install_receipt::{
    self, InstallReceipt, cmp_stable_semver, is_stable_semver, path_looks_package_manager_owned,
    receipt_path_in, require_upgradeable_receipt, write_receipt,
};
use crate::instance_ops::wait_scoped_daemon_state;
use crate::instance_registry::{InstanceRegistry, ServiceScope};
use crate::service_manager::ServiceManager;
use open_compute_core::{ErrorCode, PlatformError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

mod backups;
pub mod preflight;
pub mod state;
pub mod workflow;
use backups::UpgradeBackups;
#[cfg(test)]
use backups::backup_path;
pub use backups::run_upgrade_restore;

#[cfg(any(test, feature = "test-support"))]
pub use crate::release_http::FixtureReleaseHttp;

pub use crate::release_http::{
    DEFAULT_RELEASE_DOWNLOAD_BASE, LiveReleaseHttp, MAX_BINARY_BYTES, MAX_METADATA_BYTES,
    RELEASE_HTTP_TIMEOUT, ReleaseHttp,
};

/// Supported formal release targets.
pub const RELEASE_TARGETS: &[&str] = &["darwin-arm64", "linux-arm64", "linux-x64", "windows-x64"];

/// Parsed `release.json` identity for one formal tag.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifest {
    /// Schema version (must be 1).
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    /// Git tag including the leading `v`.
    pub tag: String,
    /// Stable `SemVer` without `v`.
    pub version: String,
    /// Embedded Git revision.
    #[serde(rename = "gitRevision")]
    pub git_revision: String,
    /// Pinned workerd release label.
    #[serde(rename = "workerdRelease")]
    pub workerd_release: String,
    /// SHA-256 of `workerd.lock.json`.
    #[serde(rename = "workerdLockSha256")]
    pub workerd_lock_sha256: String,
    /// Per-target artifacts.
    pub artifacts: Vec<ReleaseArtifact>,
}

/// One target artifact listed in `release.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseArtifact {
    /// Target token.
    pub target: String,
    /// OS label.
    pub os: String,
    /// Arch label.
    pub arch: String,
    /// Asset filename.
    pub filename: String,
    /// Exact byte length.
    pub bytes: u64,
    /// Lowercase hex SHA-256.
    pub sha256: String,
}

/// Options for [`run_upgrade`].
#[derive(Clone, Debug)]
pub struct UpgradeOptions {
    /// Explicit OCD scope whose one service is upgraded.
    pub scope: ServiceScope,
    /// Exact stable `SemVer`, or `None` for latest stable.
    pub version: Option<String>,
    /// Resolve and verify only; do not replace the binary.
    pub dry_run: bool,
    /// Replace the binary but do not restart managed instances.
    pub no_restart: bool,
    /// Absolute path of the binary to replace.
    pub binary_path: PathBuf,
    /// Absolute install receipt path.
    pub receipt_path: PathBuf,
    /// Absolute staging directory on the same filesystem as the binary.
    pub staging_dir: PathBuf,
    /// GitHub download base without a trailing slash.
    pub download_base: String,
    /// Host release target token.
    pub target: String,
    /// Currently running version string.
    pub current_version: String,
}

impl UpgradeOptions {
    /// Production defaults derived from the running executable.
    pub fn production(
        version: Option<String>,
        dry_run: bool,
        no_restart: bool,
        scope: ServiceScope,
    ) -> Result<Self, PlatformError> {
        let binary_path = std::env::current_exe().map_err(|_| {
            PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "failed to resolve the current ocd executable path",
            )
        })?;
        let binary_path =
            crate::config_load::canonicalize_path(&binary_path).unwrap_or(binary_path);
        let receipt_path = receipt_path_in(InstanceRegistry::production()?.root_for(scope));
        let staging_dir = binary_path
            .parent()
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "binary path has no parent directory",
                )
            })?
            .to_owned();
        Ok(Self {
            scope,
            version,
            dry_run,
            no_restart,
            binary_path,
            receipt_path,
            staging_dir,
            download_base: DEFAULT_RELEASE_DOWNLOAD_BASE.to_owned(),
            target: host_release_target()?,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
        })
    }
}

/// Host target token for the running binary.
pub fn host_release_target() -> Result<String, PlatformError> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let target = match (os, arch) {
        ("macos", "aarch64") => "darwin-arm64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("windows", "x86_64") => "windows-x64",
        _ => {
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "this host OS/CPU is not a formal open-compute release target",
            ));
        }
    };
    Ok(target.to_owned())
}

/// Resolve latest or exact stable release metadata (no binary download).
pub async fn resolve_release(
    http: &dyn ReleaseHttp,
    download_base: &str,
    version: Option<&str>,
    target: &str,
) -> Result<(ReleaseManifest, ReleaseArtifact, String), PlatformError> {
    if !RELEASE_TARGETS.contains(&target) {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "requested release target is not published",
        ));
    }
    let (tag, manifest_bytes) = match version {
        Some(value) => {
            if !is_stable_semver(value) {
                return Err(PlatformError::new(
                    ErrorCode::ReleaseUnsupported,
                    "upgrade version must be a stable SemVer X.Y.Z",
                ));
            }
            let tag = format!("v{value}");
            let bytes = http
                .get(
                    &format!("{download_base}/{tag}/release.json"),
                    MAX_METADATA_BYTES,
                )
                .await?;
            (tag, bytes)
        }
        None => {
            let releases_base = download_base.strip_suffix("/download").ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::ReleaseUnsupported,
                    "release download base is invalid",
                )
            })?;
            let bytes = http
                .get(
                    &format!("{releases_base}/latest/download/release.json"),
                    MAX_METADATA_BYTES,
                )
                .await?;
            let manifest = parse_manifest(&bytes)?;
            if manifest.tag != format!("v{}", manifest.version) {
                return Err(PlatformError::new(
                    ErrorCode::ReleaseUnsupported,
                    "latest release.json tag/version is inconsistent",
                ));
            }
            (manifest.tag.clone(), bytes)
        }
    };
    if !tag.starts_with('v') || !is_stable_semver(tag.trim_start_matches('v')) {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "resolved release tag is not a stable SemVer",
        ));
    }
    let base = format!("{download_base}/{tag}");
    let sums_bytes = http
        .get(&format!("{base}/SHA256SUMS"), MAX_METADATA_BYTES)
        .await?;
    let manifest = parse_manifest(&manifest_bytes)?;
    if manifest.tag != tag || format!("v{}", manifest.version) != tag {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "release.json tag/version does not match the requested release",
        ));
    }
    let sums = parse_sha256sums(&sums_bytes)?;
    verify_checksum(&sums, "release.json", &manifest_bytes)?;
    let artifact = manifest
        .artifacts
        .iter()
        .find(|item| item.target == target)
        .cloned()
        .ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "release.json does not list an artifact for this target",
            )
        })?;
    let expected = sums.get(&artifact.filename).ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "SHA256SUMS does not list the target binary",
        )
    })?;
    if expected != &artifact.sha256 {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "release.json sha256 does not match SHA256SUMS",
        ));
    }
    Ok((manifest, artifact, base))
}

/// Execute upgrade (or dry-run) using injectable HTTP and service manager.
pub async fn run_upgrade(
    options: &UpgradeOptions,
    http: &dyn ReleaseHttp,
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    run_upgrade_with_env(options, http, registry, manager, None, out).await
}

/// Execute upgrade with an optional explicit `--env-file` forwarded to preflight checks.
pub async fn run_upgrade_with_env(
    options: &UpgradeOptions,
    http: &dyn ReleaseHttp,
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    env_file: Option<&Path>,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    let receipt = require_upgradeable_receipt(&options.receipt_path, &options.binary_path)?;
    UpgradeBackups::new(options)?.ensure_absent()?;
    let (manifest, artifact, base) = resolve_release(
        http,
        &options.download_base,
        options.version.as_deref(),
        &options.target,
    )
    .await?;
    match cmp_stable_semver(&manifest.version, &options.current_version) {
        Some(std::cmp::Ordering::Greater) => {}
        Some(std::cmp::Ordering::Equal) => {
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "requested version is already installed",
            ));
        }
        Some(std::cmp::Ordering::Less) => {
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "refusing to downgrade; choose a newer stable version",
            ));
        }
        None => {
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "current or target version is not a stable SemVer",
            ));
        }
    }

    let targets = enumerate_scope_upgrade_targets(registry, options.scope)?;
    let daemon_active = manager.is_active(options.scope)?;
    let restart = !options.no_restart && daemon_active;
    for target in &targets {
        if let Some(record) = &target.healthy_record
            && let Err(error) = registry.validate_registered_config(record)
        {
            writeln!(
                out,
                "UPGRADE_INVALID_INSTANCE {} config={} error={} recovery='restore the config or stop the daemon and edit ocd.toml'",
                record.instance_id,
                record.config_path().display(),
                error.code().as_str(),
            )
            .map_err(|_| io_failed())?;
            return Err(PlatformError::new(
                ErrorCode::InstanceRegistryInvalid,
                "an owned instance has invalid configuration; resolve the reported config before retrying",
            ));
        }
    }
    writeln!(
        out,
        "UPGRADE_PLAN current={} target={} binary={} instances={} restart={} dry_run={}",
        options.current_version,
        manifest.version,
        options.binary_path.display(),
        targets.len(),
        restart,
        options.dry_run
    )
    .map_err(|_| io_failed())?;
    for target in &targets {
        writeln!(
            out,
            "UPGRADE_INSTANCE {} {}",
            target.instance_id.as_deref().unwrap_or("unverified"),
            target.config_path.display()
        )
        .map_err(|_| io_failed())?;
    }
    let asset_url = format!("{base}/{}", artifact.filename);
    let bytes = http.get(&asset_url, MAX_BINARY_BYTES).await?;
    if bytes.len() as u64 != artifact.bytes {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "downloaded binary size does not match release.json",
        ));
    }
    let digest = hex::encode(Sha256::digest(&bytes));
    if digest != artifact.sha256 {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "downloaded binary checksum mismatch",
        ));
    }

    fs::create_dir_all(&options.staging_dir).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to create upgrade staging directory",
        )
    })?;
    let staged = options.staging_dir.join(staged_binary_name(".ocd-upgrade"));
    write_staged_binary(&staged, &bytes)?;
    if let Err(error) = verify_staged_version(&staged, &manifest.version) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }

    // Always preflight EVERY registered instance in the selected scope, regardless of
    // daemon state, individual instance stopped state, --no-restart, or --dry-run.
    let mut online_states = Vec::with_capacity(targets.len());
    let mut first_preflight_error: Option<PlatformError> = None;
    for target in &targets {
        if let Err(error) =
            verify_staged_instance(&staged, &target.config_path, env_file, daemon_active)
        {
            let _ = writeln!(
                out,
                "UPGRADE_PREFLIGHT_FAILED instance={} config={} error={}",
                target.instance_id.as_deref().unwrap_or("unknown"),
                target.config_path.display(),
                error.code().as_str(),
            );
            if first_preflight_error.is_none() {
                first_preflight_error = Some(error);
            }
        } else {
            online_states.push(
                capture_instance_manifest_state(
                    &target.config_path,
                    env_file,
                    registry.root_for(options.scope),
                )
                .await,
            );
        }
    }
    if let Some(error) = first_preflight_error {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }

    if options.dry_run {
        fs::remove_file(&staged).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to remove staged upgrade binary",
            )
        })?;
        writeln!(out, "UPGRADE_DRY_RUN_OK {}", manifest.version).map_err(|_| io_failed())?;
        return Ok(());
    }

    // Prepare recoverable backups BEFORE stopping an active daemon so backup errors leave it up.
    let backups = match UpgradeBackups::create(options) {
        Ok(backups) => backups,
        Err(error) => {
            let _ = fs::remove_file(&staged);
            return Err(error);
        }
    };

    // Capture the exact set of currently running instances before quiescence so stopped
    // autostart instances stay stopped and manually started ones resume afterward.
    let running_instances = if restart && !targets.is_empty() {
        workflow::capture_running_instance_ids(registry, options.scope)
    } else {
        None
    };

    // Quiesce writes and schedules before real switchover whenever restarting an active daemon,
    // even if zero instances are registered so the new binary always replaces the running process (1-R9).
    let mut daemon_was_stopped = false;
    if restart {
        if let Err(error) = manager
            .stop(options.scope)
            .and_then(|()| wait_scoped_daemon_state(registry, manager, options.scope, false))
        {
            let _ = fs::remove_file(&staged);
            let _ = backups.remove();
            return Err(error);
        }
        daemon_was_stopped = true;
    }
    if (restart || !daemon_active)
        && !targets.is_empty()
        && let Err(error) = reverify_quiesced_targets(
            &staged,
            &targets,
            &online_states,
            env_file,
            registry.root_for(options.scope),
            out,
        )
        .await
    {
        let _ = fs::remove_file(&staged);
        let _ = backups.remove();
        if daemon_was_stopped {
            let _ = restart_and_restore_instances(
                registry,
                manager,
                options.scope,
                running_instances.as_deref(),
            );
        }
        return Err(error);
    }

    if let Err(error) = atomic_replace_binary(&staged, &options.binary_path) {
        let _ = fs::remove_file(&staged);
        let _ = backups.remove();
        if daemon_was_stopped {
            let _ = restart_and_restore_instances(
                registry,
                manager,
                options.scope,
                running_instances.as_deref(),
            );
        }
        return Err(error);
    }
    let updated = InstallReceipt {
        schema_version: install_receipt::RECEIPT_SCHEMA_VERSION,
        version: manifest.version.clone(),
        target: options.target.clone(),
        binary_path: options.binary_path.to_string_lossy().into_owned(),
        method: receipt.method,
        source: asset_url,
        installed_at_ms: install_receipt::unix_ms_now(SystemTime::now())?,
    };
    if let Err(error) = write_receipt(&options.receipt_path, &updated) {
        if backups.restore(options).is_ok() {
            let _ = backups.remove();
        }
        if daemon_was_stopped {
            let _ = restart_and_restore_instances(
                registry,
                manager,
                options.scope,
                running_instances.as_deref(),
            );
        }
        return Err(error);
    }

    if options.no_restart {
        writeln!(
            out,
            "UPGRADE_OK {} binary replaced; scoped daemon was not restarted (--no-restart)",
            manifest.version
        )
        .map_err(|_| io_failed())?;
        backups.remove()?;
        return Ok(());
    }

    if daemon_was_stopped {
        if let Err(error) = restart_and_restore_instances(
            registry,
            manager,
            options.scope,
            running_instances.as_deref(),
        ) {
            let recovery = backups.restore(options).and_then(|()| {
                if manager.is_active(options.scope)? {
                    manager.stop(options.scope)?;
                    wait_scoped_daemon_state(registry, manager, options.scope, false)?;
                }
                restart_and_restore_instances(
                    registry,
                    manager,
                    options.scope,
                    running_instances.as_deref(),
                )
            });
            if let Err(recovery) = recovery {
                writeln!(
                    out,
                    "UPGRADE_ROLLBACK_FAILED primary={} recovery={} backup_binary={} backup_receipt={}",
                    error.code().as_str(),
                    recovery.code().as_str(),
                    backups.binary.display(),
                    backups.receipt.display(),
                )
                .map_err(|_| io_failed())?;
            } else {
                backups.remove()?;
            }
            return Err(error);
        }
        writeln!(out, "UPGRADE_DAEMON_RESTARTED {}", options.scope.as_str())
            .map_err(|_| io_failed())?;
    }
    backups.remove()?;
    writeln!(out, "UPGRADE_OK {}", manifest.version).map_err(|_| io_failed())?;
    Ok(())
}

/// Data-removal and confirmation controls for [`run_uninstall`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UninstallOptions {
    /// Irreversibly remove proven local instance state.
    pub purge: bool,
    /// Confirm the destructive purge without an interactive prompt.
    pub yes: bool,
    /// Print the complete plan without mutating the host.
    pub dry_run: bool,
}

/// Uninstall the receipt-owned binary and receipt only.
pub fn run_uninstall(
    receipt_path: &Path,
    binary_path: &Path,
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    scope: ServiceScope,
    options: UninstallOptions,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    let UninstallOptions {
        purge,
        yes,
        dry_run,
    } = options;
    let receipt = require_upgradeable_receipt(receipt_path, binary_path)?;
    if path_looks_package_manager_owned(Path::new(&receipt.binary_path)) {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "refusing to uninstall a package-manager path",
        ));
    }
    let owned = PathBuf::from(&receipt.binary_path);
    if owned != binary_path {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "install receipt binary_path does not match the running executable",
        ));
    }
    let records = registry.list_scope(scope)?;
    writeln!(
        out,
        "UNINSTALL_PLAN binary={} receipt={} instances={} purge={} dry_run={}",
        owned.display(),
        receipt_path.display(),
        records.len(),
        purge,
        dry_run
    )
    .map_err(|_| io_failed())?;
    if purge {
        crate::instance_purge::purge_records(
            &records,
            registry,
            manager,
            yes,
            true,
            &mut std::io::sink(),
        )?;
    } else {
        crate::instance_purge::unregister_preserving_data(
            &records,
            registry,
            manager,
            true,
            &mut std::io::sink(),
        )?;
    }
    if !dry_run && manager.is_active(scope)? {
        manager.stop(scope)?;
        wait_scoped_daemon_state(registry, manager, scope, false)?;
    }
    if purge {
        crate::instance_purge::purge_records(&records, registry, manager, yes, dry_run, out)?;
    } else {
        crate::instance_purge::unregister_preserving_data(
            &records, registry, manager, dry_run, out,
        )?;
    }
    if dry_run {
        writeln!(out, "UNINSTALL_DRY_RUN_OK").map_err(|_| io_failed())?;
        return Ok(());
    }
    // Delete the OS service only after registrations are removed so its account SID remains
    // resolvable during Windows system-scope manifest updates.
    manager.uninstall(scope)?;
    #[cfg(windows)]
    let mut deferred_cleanup: Option<PathBuf> = None;
    match fs::remove_file(&owned) {
        Ok(()) => {
            install_receipt::remove_receipt(receipt_path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            install_receipt::remove_receipt(receipt_path)?;
        }
        Err(err) => {
            #[cfg(windows)]
            if owned.is_file()
                && (err.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(
                        err.raw_os_error(),
                        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                    ))
            {
                if is_current_executable(&owned) {
                    deferred_cleanup =
                        Some(remove_current_windows_executable(&owned, receipt_path)?);
                } else {
                    return Err(PlatformError::new(
                        ErrorCode::PathInvalid,
                        "failed to remove the installed ocd binary because it is currently running or in use; close running ocd processes and retry uninstall",
                    ));
                }
            } else {
                let _ = err;
                return Err(uninstall_remove_failed());
            }
            #[cfg(not(windows))]
            {
                let _ = err;
                return Err(uninstall_remove_failed());
            }
        }
    }
    #[cfg(windows)]
    if let Some(old_path) = deferred_cleanup
        && !spawn_self_delete_helper(&old_path)
    {
        writeln!(
            out,
            "UNINSTALL_CLEANUP_PENDING {} could not be scheduled for deletion after exit; remove it manually",
            old_path.display()
        )
        .map_err(|_| io_failed())?;
    }
    if purge {
        writeln!(
            out,
            "UNINSTALL_OK removed {} and {}; planned local state was purged and reported external authorities were retained",
            owned.display(),
            receipt_path.display()
        )
        .map_err(|_| io_failed())?;
    } else {
        writeln!(
            out,
            "UNINSTALL_OK removed {} and {}; config and data were not deleted",
            owned.display(),
            receipt_path.display()
        )
        .map_err(|_| io_failed())?;
    }
    Ok(())
}

/// Build a check result from cache / fresh metadata for Dashboard.
pub async fn check_upgrade_available(
    http: &dyn ReleaseHttp,
    download_base: &str,
    current_version: &str,
    receipt_path: &Path,
    binary_path: &Path,
    target: &str,
) -> Result<crate::upgrade_api::UpgradeCheckResult, PlatformError> {
    let (allowed, blocked) = match require_upgradeable_receipt(receipt_path, binary_path) {
        Ok(_) => (true, None),
        Err(err) => (false, Some(err.message().to_owned())),
    };
    let available = match resolve_release(http, download_base, None, target).await {
        Ok((manifest, _, _)) => {
            if cmp_stable_semver(&manifest.version, current_version)
                == Some(std::cmp::Ordering::Greater)
            {
                Some(manifest.version)
            } else {
                None
            }
        }
        Err(err) => return Err(err),
    };
    Ok(crate::upgrade_api::check_result(
        current_version,
        available.as_deref(),
        allowed,
        blocked.as_deref(),
    ))
}

fn parse_manifest(bytes: &[u8]) -> Result<ReleaseManifest, PlatformError> {
    let manifest: ReleaseManifest = serde_json::from_slice(bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "release.json is corrupt or invalid",
        )
    })?;
    if manifest.schema_version != 1 {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "release.json schema is unsupported",
        ));
    }
    if !is_stable_semver(&manifest.version) {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "release.json version is not a stable SemVer",
        ));
    }
    Ok(manifest)
}

fn parse_sha256sums(bytes: &[u8]) -> Result<HashMap<String, String>, PlatformError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "SHA256SUMS is not valid UTF-8",
        )
    })?;
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let digest = parts.next().ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "SHA256SUMS line is malformed",
            )
        })?;
        let name = parts.next().ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "SHA256SUMS line is malformed",
            )
        })?;
        if parts.next().is_some() || digest.len() != 64 {
            return Err(PlatformError::new(
                ErrorCode::ReleaseUnsupported,
                "SHA256SUMS line is malformed",
            ));
        }
        map.insert(name.to_owned(), digest.to_ascii_lowercase());
    }
    Ok(map)
}

fn verify_checksum(
    sums: &HashMap<String, String>,
    name: &str,
    bytes: &[u8],
) -> Result<(), PlatformError> {
    let expected = sums.get(name).ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "SHA256SUMS is missing a required file",
        )
    })?;
    let actual = hex::encode(Sha256::digest(bytes));
    if &actual != expected {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "release metadata checksum mismatch",
        ));
    }
    Ok(())
}

fn write_staged_binary(path: &Path, bytes: &[u8]) -> Result<(), PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "staging path must be absolute",
        ));
    }
    #[cfg(unix)]
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to create staged upgrade binary",
            )
        })?;
    #[cfg(windows)]
    let mut file =
        open_compute_host::open_regular_nofollow(path, false, true, true).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to create staged upgrade binary",
            )
        })?;
    file.write_all(bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to write staged upgrade binary",
        )
    })?;
    file.sync_all().map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to fsync staged upgrade binary",
        )
    })?;
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to set staged upgrade binary permissions",
        )
    })?;
    Ok(())
}

fn run_command_with_timeout(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
    capture_stdout: bool,
    spawn_err_code: ErrorCode,
    err_msg: &'static str,
) -> Result<(std::process::ExitStatus, Vec<u8>), PlatformError> {
    use std::io::Read as _;
    use std::process::Stdio;
    let mut child = command
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| PlatformError::new(spawn_err_code, err_msg))?;
    let stdout_handle = if capture_stdout {
        child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.by_ref().take(64 * 1024).read_to_end(&mut buf);
                buf
            })
        })
    } else {
        None
    };
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(handle) = stdout_handle {
                        let _ = handle.join();
                    }
                    return Err(PlatformError::new(
                        ErrorCode::PlatformUnavailable,
                        "staged binary verification timed out",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(handle) = stdout_handle {
                    let _ = handle.join();
                }
                return Err(PlatformError::new(spawn_err_code, err_msg));
            }
        }
    };
    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok((status, stdout))
}

fn verify_staged_version(path: &Path, expected: &str) -> Result<(), PlatformError> {
    let mut cmd = std::process::Command::new(path);
    cmd.arg("--version");
    let (status, stdout) = run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(15),
        true,
        ErrorCode::ReleaseUnsupported,
        "staged binary failed to execute --version",
    )?;
    if !status.success() {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "staged binary --version exited unsuccessfully",
        ));
    }
    let text = String::from_utf8_lossy(&stdout);
    if text
        .split_whitespace()
        .nth(1)
        .filter(|version| is_stable_semver(version))
        != Some(expected)
    {
        return Err(PlatformError::new(
            ErrorCode::ReleaseUnsupported,
            "staged binary version does not match the release identity",
        ));
    }
    Ok(())
}

struct ScopeUpgradeTarget {
    instance_id: Option<String>,
    config_path: PathBuf,
    healthy_record: Option<crate::instance_registry::InstanceRecord>,
}

fn enumerate_scope_upgrade_targets(
    registry: &InstanceRegistry,
    scope: ServiceScope,
) -> Result<Vec<ScopeUpgradeTarget>, PlatformError> {
    let entries = registry.inspect_scope_entries(scope)?;
    let root = registry.root_for(scope);
    let mut targets = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            crate::instance_registry::RegisteredEntryInspection::Healthy(record) => {
                targets.push(ScopeUpgradeTarget {
                    instance_id: Some(record.instance_id.clone()),
                    config_path: record.config_path().to_owned(),
                    healthy_record: Some(record),
                });
            }
            crate::instance_registry::RegisteredEntryInspection::MissingData {
                config_path,
                ..
            } => {
                targets.push(ScopeUpgradeTarget {
                    instance_id: None,
                    config_path,
                    healthy_record: None,
                });
            }
            crate::instance_registry::RegisteredEntryInspection::Invalid { config_path, error } => {
                // Config TOML must be loadable; if only storage is incompatible with the old
                // binary, let the staged target binary evaluate it during preflight.
                let loaded = crate::config_load::load_platform_config_from(&config_path, root)
                    .map_err(|_| error)?;
                targets.push(ScopeUpgradeTarget {
                    instance_id: None,
                    config_path: loaded.path,
                    healthy_record: None,
                });
            }
        }
    }
    Ok(targets)
}

struct OnlinePreflightState {
    fingerprint: Option<String>,
    deferred_object_verification: bool,
    status: Option<open_compute_storage::upgrade_preflight::PreflightStatus>,
}

async fn capture_instance_manifest_state(
    config_path: &Path,
    env_file: Option<&Path>,
    startup_cwd: &Path,
) -> OnlinePreflightState {
    let Ok(report) = preflight::preflight_instance_config_with_env(
        config_path,
        env_file,
        startup_cwd,
        open_compute_storage::upgrade_preflight::PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            ..Default::default()
        },
    )
    .await
    else {
        return OnlinePreflightState {
            fingerprint: None,
            deferred_object_verification: true,
            status: None,
        };
    };
    OnlinePreflightState {
        fingerprint: report.manifest_fingerprint,
        deferred_object_verification: report.deferred_object_verification,
        status: Some(report.status),
    }
}

async fn reverify_quiesced_targets(
    staged: &Path,
    targets: &[ScopeUpgradeTarget],
    online_states: &[OnlinePreflightState],
    env_file: Option<&Path>,
    startup_cwd: &Path,
    out: &mut impl Write,
) -> Result<(), PlatformError> {
    use open_compute_storage::upgrade_preflight::PreflightStatus;
    let mut source_locks = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        let loaded = crate::config_load::load_platform_config_with_env_from(
            &target.config_path,
            env_file,
            startup_cwd,
        )?;
        if loaded.config.data.data_lock_path().exists() {
            source_locks.push(
                open_compute_storage::data_dir::DataDir::acquire_existing_offline(
                    &loaded.config.data,
                )?,
            );
        }
        let quiesced =
            capture_instance_manifest_state(&target.config_path, env_file, startup_cwd).await;
        if matches!(
            quiesced.status,
            None | Some(PreflightStatus::Corrupt | PreflightStatus::Blocked)
        ) {
            return Err(PlatformError::new(
                ErrorCode::MigrationFailed,
                "instance failed quiesced service preflight",
            ));
        }
        if quiesced.deferred_object_verification {
            return Err(PlatformError::new(
                ErrorCode::ObjectStorageIntegrityError,
                "object reference verification remained deferred under quiescence",
            ));
        }
        let online = online_states.get(index);
        let online_fp = online.and_then(|s| s.fingerprint.clone());
        let online_deferred = online.is_none_or(|s| s.deferred_object_verification);
        let has_hybrid = workflow::has_hybrid_or_do_stores(&loaded.config.data.path);
        if online_deferred || has_hybrid || quiesced.fingerprint != online_fp {
            let _ = writeln!(
                out,
                "UPGRADE_QUIESCED_RECHECK instance={} config={}",
                target.instance_id.as_deref().unwrap_or("unknown"),
                target.config_path.display(),
            );
            verify_staged_instance(staged, &target.config_path, env_file, false)?;
        }
    }
    drop(source_locks);
    Ok(())
}

fn verify_staged_instance(
    path: &Path,
    config: &Path,
    env_file: Option<&Path>,
    daemon_active: bool,
) -> Result<(), PlatformError> {
    let mut cmd = std::process::Command::new(path);
    cmd.args(["--no-update-check", "--config"]).arg(config);
    if let Some(env_path) = env_file {
        cmd.arg("--env-file").arg(env_path);
    }
    cmd.arg("__upgrade_preflight");
    let (status, _) = run_command_with_timeout(
        &mut cmd,
        std::time::Duration::from_secs(120),
        false,
        ErrorCode::MigrationFailed,
        "staged binary upgrade preflight failed to execute",
    )?;
    if !status.success() {
        let message = if daemon_active {
            "staged binary rejected an active instance during upgrade preflight"
        } else {
            "staged binary rejected a registered instance during upgrade preflight"
        };
        return Err(PlatformError::new(ErrorCode::MigrationFailed, message));
    }
    Ok(())
}

fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        #[cfg(windows)]
        {
            let _ = open_compute_host::sync_dir(parent);
        }
    }
}

fn staged_binary_name(prefix: &str) -> String {
    let ext = if cfg!(windows) { ".exe" } else { "" };
    format!("{prefix}-{}{ext}", Uuid::now_v7().as_hyphenated())
}

fn atomic_replace_binary(staged: &Path, destination: &Path) -> Result<(), PlatformError> {
    // Same-directory rename keeps the replace on one filesystem.
    if staged.parent() != destination.parent() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "upgrade staging directory must be on the same filesystem as the destination",
        ));
    }
    #[cfg(unix)]
    {
        open_compute_host::atomic_replace_file(staged, destination).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to atomically replace the ocd binary",
            )
        })?;
        sync_parent(destination);
        Ok(())
    }
    #[cfg(windows)]
    {
        replace_windows_binary(staged, destination)
    }
}

#[cfg(windows)]
const ERROR_ACCESS_DENIED: i32 = 5;
#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;
#[cfg(windows)]
const OLD_BINARY_PREFIX: &str = ".ocd-old-";
#[cfg(windows)]
const OLD_BINARY_SUFFIX: &str = ".exe";

#[cfg(windows)]
fn is_old_binary_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(OLD_BINARY_PREFIX) else {
        return false;
    };
    let Some(uuid_part) = rest.strip_suffix(OLD_BINARY_SUFFIX) else {
        return false;
    };
    Uuid::parse_str(uuid_part).is_ok()
}

#[cfg(windows)]
fn remove_old_binary_best_effort(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if open_compute_host::is_reparse_point(&meta) || !meta.is_file() {
        return;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || matches!(
                    err.raw_os_error(),
                    Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                ) => {}
        Err(_) => {}
    }
}

#[cfg(windows)]
fn sweep_stale_old_binaries(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_old_binary_name(name_str) {
            remove_old_binary_best_effort(&entry.path());
        }
    }
}

#[cfg(windows)]
fn replace_failed() -> PlatformError {
    PlatformError::new(
        ErrorCode::PathInvalid,
        "failed to atomically replace the ocd binary",
    )
}

#[cfg(windows)]
fn check_not_reparse(path: &Path) -> Result<Option<fs::Metadata>, PlatformError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "refusing to replace a reparse point binary path",
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(replace_failed()),
    }
}

#[cfg(windows)]
fn same_volume_and_regular(staged: &Path, destination: &Path) -> Result<bool, PlatformError> {
    let parent = destination.parent().ok_or_else(replace_failed)?;
    let _ = check_not_reparse(parent)?.ok_or_else(replace_failed)?;
    let staged_meta = check_not_reparse(staged)?.ok_or_else(replace_failed)?;
    if !staged_meta.is_file() {
        return Err(replace_failed());
    }
    let staged_file = open_compute_host::open_regular_nofollow(staged, false, false, false)
        .map_err(|_| replace_failed())?;
    let parent_dir = open_compute_host::open_dir_nofollow(parent).map_err(|_| replace_failed())?;
    let staged_vol = open_compute_host::file_identity(&staged_file)
        .map_err(|_| replace_failed())?
        .0;
    let parent_vol = open_compute_host::file_identity(&parent_dir)
        .map_err(|_| replace_failed())?
        .0;
    if staged_vol != parent_vol {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "upgrade staging directory must be on the same filesystem as the destination",
        ));
    }
    let Some(dest_meta) = check_not_reparse(destination)? else {
        return Ok(false);
    };
    if !dest_meta.is_file() {
        return Err(replace_failed());
    }
    let dest_file = open_compute_host::open_regular_nofollow(destination, false, false, false)
        .map_err(|_| replace_failed())?;
    let dest_vol = open_compute_host::file_identity(&dest_file)
        .map_err(|_| replace_failed())?
        .0;
    if dest_vol != staged_vol {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "upgrade staging directory must be on the same filesystem as the destination",
        ));
    }
    Ok(true)
}

#[cfg(windows)]
fn replace_windows_binary(staged: &Path, destination: &Path) -> Result<(), PlatformError> {
    let dest_exists = same_volume_and_regular(staged, destination)?;
    let parent = destination.parent().ok_or_else(replace_failed)?;
    sweep_stale_old_binaries(parent);
    if !dest_exists {
        open_compute_host::atomic_replace_file(staged, destination)
            .map_err(|_| replace_failed())?;
        sync_parent(destination);
        return Ok(());
    }
    let old_path = parent.join(staged_binary_name(".ocd-old"));
    // Rename-aside succeeds on NTFS even while `destination` is executing.
    fs::rename(destination, &old_path).map_err(|_| replace_failed())?;
    if open_compute_host::atomic_replace_file(staged, destination).is_err() {
        // Restore the original binary, moving any unexpected occupant aside first.
        if destination.exists() {
            let displaced = parent.join(staged_binary_name(".ocd-old"));
            if fs::rename(destination, &displaced).is_ok() {
                remove_old_binary_best_effort(&displaced);
            }
        }
        let _ = open_compute_host::atomic_replace_file(&old_path, destination);
        sync_parent(destination);
        return Err(replace_failed());
    }
    remove_old_binary_best_effort(&old_path);
    sync_parent(destination);
    Ok(())
}

fn uninstall_remove_failed() -> PlatformError {
    PlatformError::new(
        ErrorCode::PathInvalid,
        "failed to remove the installed ocd binary",
    )
}

#[cfg(windows)]
fn is_current_executable(path: &Path) -> bool {
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    let current = crate::config_load::canonicalize_path(&current).unwrap_or(current);
    let Ok(current_file) = open_compute_host::open_regular_nofollow(&current, false, false, false)
    else {
        return false;
    };
    let Ok(target_file) = open_compute_host::open_regular_nofollow(path, false, false, false)
    else {
        return false;
    };
    let Ok(current_id) = open_compute_host::file_identity(&current_file) else {
        return false;
    };
    let Ok(target_id) = open_compute_host::file_identity(&target_file) else {
        return false;
    };
    current_id == target_id
}

#[cfg(windows)]
fn remove_current_windows_executable(
    owned: &Path,
    receipt_path: &Path,
) -> Result<PathBuf, PlatformError> {
    let parent = owned.parent().ok_or_else(uninstall_remove_failed)?;
    let _ = check_not_reparse(parent)?.ok_or_else(uninstall_remove_failed)?;
    let owned_meta = check_not_reparse(owned)?.ok_or_else(uninstall_remove_failed)?;
    if !owned_meta.is_file() {
        return Err(uninstall_remove_failed());
    }
    sweep_stale_old_binaries(parent);
    let old_path = parent.join(staged_binary_name(".ocd-old"));
    // Rename-aside succeeds on NTFS even while the current executable image is mapped.
    fs::rename(owned, &old_path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to move the running ocd binary aside during uninstall",
        )
    })?;
    if let Err(err) = install_receipt::remove_receipt(receipt_path) {
        let _ = fs::rename(&old_path, owned);
        sync_parent(owned);
        return Err(err);
    }
    sync_parent(owned);
    Ok(old_path)
}

#[cfg(windows)]
fn has_forbidden_cmd_chars(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().any(|unit| {
        unit == 0 || unit == u16::from(b'\r') || unit == u16::from(b'\n') || unit == u16::from(b'"')
    })
}

#[cfg(windows)]
fn resolve_system32_dir() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("SystemRoot")?);
    if !root.is_absolute() {
        return None;
    }
    let dir = root.join("System32");
    let _ = open_compute_host::open_dir_nofollow(&dir).ok()?;
    Some(dir)
}

#[cfg(windows)]
fn resolve_system32_tool(system32: &Path, name: &str) -> Option<PathBuf> {
    let tool = system32.join(name);
    let _ = open_compute_host::open_regular_nofollow(&tool, false, false, false).ok()?;
    Some(tool)
}

#[cfg(windows)]
fn spawn_self_delete_helper(old_path: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const SELF_DELETE_SCRIPT: &str = r#"/d /v:off /c for /l %i in (1,1,30) do @(del /f /q "%OCD_SELF_DELETE_PATH%" >nul 2>&1 & if exist "%OCD_SELF_DELETE_PATH%" ("%OCD_SELF_DELETE_PING%" -n 2 127.0.0.1 >nul) else (exit /b 0))"#;

    let Some(system32) = resolve_system32_dir() else {
        return false;
    };
    let Some(cmd_path) = resolve_system32_tool(&system32, "cmd.exe") else {
        return false;
    };
    let Some(ping_path) = resolve_system32_tool(&system32, "PING.EXE") else {
        return false;
    };
    if has_forbidden_cmd_chars(old_path) || has_forbidden_cmd_chars(&ping_path) {
        return false;
    }
    Command::new(cmd_path)
        .current_dir(system32)
        .raw_arg(SELF_DELETE_SCRIPT)
        .env("OCD_SELF_DELETE_PATH", old_path)
        .env("OCD_SELF_DELETE_PING", ping_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .is_ok()
}

fn restart_and_restore_instances(
    registry: &InstanceRegistry,
    manager: &dyn ServiceManager,
    scope: ServiceScope,
    running_instances: Option<&[String]>,
) -> Result<(), PlatformError> {
    manager.start(scope)?;
    wait_scoped_daemon_state(registry, manager, scope, true)?;
    workflow::restore_running_instance_set(registry, scope, running_instances)
}
fn io_failed() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "failed to write upgrade output")
}
#[cfg(test)]
#[path = "release_upgrade_tests.rs"]
mod coverage_tests;
#[cfg(test)]
mod tests;
