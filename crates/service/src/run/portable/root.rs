//! Private portable root validation, `portable.json` state machine, token rotation, and cleanup.

use super::config::{
    load_and_validate_portable_config, normalize_with_existing, path_has_prefix,
    render_portable_config_toml,
};
use crate::config_load::{LoadedConfig, canonicalize_path};
use crate::setup::generate_distinct_tokens;
use open_compute_core::clock::SystemClock;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, SecretString};
use open_compute_storage::PlatformStorage;
use open_compute_storage::fs::{atomic_write, atomic_write_with_on_publish, ensure_dir_secure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

pub(super) const PORTABLE_METADATA_FILE: &str = "portable.json";
pub(super) const PORTABLE_SCHEMA_VERSION: u32 = 1;
pub(super) const INIT_STAGING_FILE: &str = ".portable-init.tmp";
const LOCK_FILE: &str = "ocd.lock";
const CONFIG_FILE: &str = "compute.toml";

const ALLOWED_TOP_LEVEL: &[&str] = &[
    PORTABLE_METADATA_FILE,
    LOCK_FILE,
    CONFIG_FILE,
    "data",
    "extensions",
    "cache",
    "run",
    "tmp",
];

const MANAGED_MARKERS: &[&str] = &["ocd.toml", "install-receipt.json", "instances"];

const ADMIN_TOKEN_FILE: &str = "admin.token";
const DEPLOYER_TOKEN_FILE: &str = "deployer.token";
const READ_ONLY_TOKEN_FILE: &str = "read-only.token";
const TOKEN_FILES: &[&str] = &[ADMIN_TOKEN_FILE, DEPLOYER_TOKEN_FILE, READ_ONLY_TOKEN_FILE];

#[cfg(unix)]
const RUNTIME_SOCKET_FILES: &[&str] = &[
    "ingress.sock",
    "source.sock",
    "bindings.sock",
    "observability.sock",
    "prepare.sock",
];

/// Drop guard that removes only the ephemeral tokens published by this run and,
/// once armed after startup validation succeeds, allowlisted Unix sockets.
pub(super) struct EphemeralRunGuard<'a> {
    root: &'a Path,
    published_tokens: Vec<&'static str>,
    clean_sockets: bool,
}

impl<'a> EphemeralRunGuard<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            published_tokens: Vec::new(),
            clean_sockets: false,
        }
    }

    pub(super) fn record_published_token(&mut self, name: &'static str) {
        if !self.published_tokens.contains(&name) {
            self.published_tokens.push(name);
        }
    }

    pub(super) fn arm_socket_cleanup(&mut self) {
        self.clean_sockets = true;
    }
}

impl Drop for EphemeralRunGuard<'_> {
    fn drop(&mut self) {
        cleanup_ephemeral_run_files(self.root, &self.published_tokens, self.clean_sockets);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PortablePhase {
    Initializing,
    Initialized,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PortableMetadata {
    pub(super) schema_version: u32,
    pub(super) phase: PortablePhase,
    pub(super) instance_id: Option<String>,
}

#[derive(Debug)]
pub(super) enum RootState {
    Fresh,
    Initializing,
    Initialized(InstanceId),
}

#[derive(Debug)]
pub(super) struct PreparedPortableRoot {
    pub(super) loaded: LoadedConfig,
    pub(super) instance_id: InstanceId,
    pub(super) admin_token_path: PathBuf,
    pub(super) deployer_token: SecretString,
}

/// Strictly validate `--listen` accepting only `127.0.0.1:<port>` or `[::1]:<port>`.
pub(super) fn validate_listen(raw: &str) -> Result<SocketAddr, PlatformError> {
    let addr = SocketAddr::from_str(raw).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "--listen must be an IPv4/IPv6 loopback literal with port (127.0.0.1:<port> or [::1]:<port>)",
        )
    })?;
    let exact_loopback = matches!(
        addr.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
    );
    if !exact_loopback {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "--listen accepts only 127.0.0.1 or [::1] addresses",
        ));
    }
    Ok(addr)
}

/// Validate `--data-dir` syntax, refuse managed roots, reparse points, foreign owners,
/// and unknown non-empty directories, and check Unix socket path bounds BEFORE locking.
pub(super) fn preflight_root(data_dir: &Path) -> Result<PathBuf, PlatformError> {
    if !data_dir.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--data-dir must be an absolute path",
        ));
    }
    if data_dir
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--data-dir must not contain '..'",
        ));
    }
    open_compute_host::validate_host_path_syntax(data_dir).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--data-dir path syntax is invalid",
        )
    })?;
    let Some(parent) = data_dir.parent() else {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--data-dir cannot be a filesystem root",
        ));
    };
    let Some(leaf) = data_dir.file_name() else {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "--data-dir must name a directory",
        ));
    };

    reject_default_managed_roots(data_dir)?;

    let canonical_root = match fs::symlink_metadata(data_dir) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_dir() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "--data-dir must be a real directory, not a symlink or file",
                ));
            }
            verify_owner_if_unix(&meta)?;
            let canonical = canonicalize_path(data_dir).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "--data-dir could not be canonicalized",
                )
            })?;
            reject_default_managed_roots(&canonical)?;
            let _ = inspect_root_contents(&canonical)?;
            canonical
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let canonical_parent = canonicalize_path(parent).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "--data-dir parent directory does not exist",
                )
            })?;
            if !fs::metadata(&canonical_parent).is_ok_and(|m| m.is_dir()) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "--data-dir parent must be a directory",
                ));
            }
            let candidate = canonical_parent.join(leaf);
            reject_default_managed_roots(&candidate)?;
            candidate
        }
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "--data-dir could not be inspected",
            ));
        }
    };

    #[cfg(unix)]
    open_compute_runtime::validate_socket_path(&canonical_root.join("run/observability.sock"))
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "--data-dir path is too long for Unix domain sockets; choose a shorter root",
            )
        })?;

    Ok(canonical_root)
}

/// Ensure the validated root exists privately without altering permissions on an
/// already-existing directory before `ocd.lock` is held.
pub(super) fn ensure_root_exists_private(root: &Path) -> Result<(), PlatformError> {
    match fs::symlink_metadata(root) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_dir() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "--data-dir must be a real directory",
                ));
            }
            verify_owner_if_unix(&meta)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            open_compute_host::create_dir_private(root).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to create private portable root",
                )
            })
        }
        Err(_) => Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to inspect portable root",
        )),
    }
}

/// Re-inspect root contents while holding `ocd.lock` and complete initialization or reopen checks.
pub(super) fn prepare_locked_root(
    root: &Path,
    guard: &mut EphemeralRunGuard<'_>,
) -> Result<PreparedPortableRoot, PlatformError> {
    reject_default_managed_roots(root)?;
    validate_owned_real_dir(root)?;
    let state = inspect_root_contents(root)?;
    open_compute_host::set_private_dir_permissions(root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to apply private permissions to portable root",
        )
    })?;
    match state {
        RootState::Fresh => initialize_or_resume(root, true, guard),
        RootState::Initializing => initialize_or_resume(root, false, guard),
        RootState::Initialized(expected_id) => reopen_initialized(root, expected_id, guard),
    }
}

fn initialize_or_resume(
    root: &Path,
    fresh: bool,
    guard: &mut EphemeralRunGuard<'_>,
) -> Result<PreparedPortableRoot, PlatformError> {
    if fresh {
        write_initial_metadata(root)?;
    } else {
        clean_root_atomic_temps(root)?;
        remove_owned_regular_file_if_present(&root.join(INIT_STAGING_FILE))?;
        if matches!(
            fs::symlink_metadata(root.join(PORTABLE_METADATA_FILE)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        ) {
            write_initial_metadata(root)?;
        }
    }
    ensure_portable_dirs(root)?;

    let config_path = root.join(CONFIG_FILE);
    match fs::symlink_metadata(&config_path) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "portable compute.toml must be a regular file",
                ));
            }
            verify_owner_if_unix(&meta)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let toml = render_portable_config_toml(root)?;
            atomic_write(&config_path, toml.as_bytes())?;
            open_compute_host::set_private_file_permissions(&config_path).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to secure portable config file",
                )
            })?;
            let file =
                open_compute_host::open_regular_nofollow(&config_path, false, cfg!(windows), false)
                    .map_err(|_| {
                        PlatformError::new(
                            ErrorCode::PathInvalid,
                            "failed to open portable config file for sync",
                        )
                    })?;
            file.sync_all().map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to sync portable config file",
                )
            })?;
        }
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to inspect portable compute.toml",
            ));
        }
    }
    let loaded = load_and_validate_portable_config(root)?;

    // Validate/reclaim any partial runtime artifacts and rotate tokens only after config checks pass.
    recover_owned_staging(root)?;
    let (admin_token_path, deployer_token) = rotate_runtime_tokens(root, guard)?;
    guard.arm_socket_cleanup();

    // Bootstrap (or reopen an interrupted bootstrap without re-allocating identity).
    let storage = PlatformStorage::bootstrap_with_hardening(
        &loaded.config.data,
        &loaded.config.hardening,
        &SystemClock,
    )?;
    let instance_id = storage.identity().instance_id;
    drop(storage);

    write_metadata(
        root,
        &PortableMetadata {
            schema_version: PORTABLE_SCHEMA_VERSION,
            phase: PortablePhase::Initialized,
            instance_id: Some(instance_id.to_string()),
        },
    )?;

    Ok(PreparedPortableRoot {
        loaded,
        instance_id,
        admin_token_path,
        deployer_token,
    })
}

fn reopen_initialized(
    root: &Path,
    expected_id: InstanceId,
    guard: &mut EphemeralRunGuard<'_>,
) -> Result<PreparedPortableRoot, PlatformError> {
    let control_db = root.join("data/control.sqlite");
    require_existing_regular_file(&root.join(CONFIG_FILE), "compute.toml")?;
    require_existing_regular_file(&control_db, "data/control.sqlite")?;
    require_existing_regular_file(&root.join("data/keys/master.key"), "data/keys/master.key")?;

    let loaded = load_and_validate_portable_config(root)?;
    let (_, identity) = open_compute_storage::inspect::inspect_control_db_wal_aware(
        &control_db,
        loaded.config.data.sqlite_busy_timeout_ms,
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "portable control database failed read-only inspection",
        )
    })?;
    if identity.instance_id != expected_id {
        return Err(PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "portable control database instance_id does not match portable.json",
        ));
    }

    ensure_portable_dirs(root)?;
    recover_owned_staging(root)?;
    let (admin_token_path, deployer_token) = rotate_runtime_tokens(root, guard)?;
    guard.arm_socket_cleanup();

    Ok(PreparedPortableRoot {
        loaded,
        instance_id: expected_id,
        admin_token_path,
        deployer_token,
    })
}

/// Inspect `<root>` contents without modifying any file or directory.
pub(super) fn inspect_root_contents(root: &Path) -> Result<RootState, PlatformError> {
    let mut has_metadata = false;
    let mut has_init_staging = false;
    let mut has_other_entries = false;
    let mut has_temp_files = false;
    for entry in fs::read_dir(root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to read portable root directory",
        )
    })? {
        let entry = entry.map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to read portable root entry")
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root contains a non-UTF-8 entry",
            )
        })?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to inspect portable root entry",
            )
        })?;
        if open_compute_host::is_reparse_point(&meta) {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root must not contain symlinks or reparse points",
            ));
        }
        verify_owner_if_unix(&meta)?;
        if MANAGED_MARKERS.contains(&name.as_str()) {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable mode refuses managed OCD root directories",
            ));
        }
        let is_temp = is_atomic_temp_file(&name);
        let is_init_staging = name == INIT_STAGING_FILE;
        if !ALLOWED_TOP_LEVEL.contains(&name.as_str()) && !is_temp && !is_init_staging {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root contains unknown entries; refusing to initialize",
            ));
        }
        if is_init_staging {
            if !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "portable staging file must be a regular file",
                ));
            }
            has_init_staging = true;
        } else if is_temp {
            if !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "portable staging file must be a regular file",
                ));
            }
            has_temp_files = true;
        } else if name == PORTABLE_METADATA_FILE {
            if !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "portable.json must be a regular file",
                ));
            }
            has_metadata = true;
        } else if name == LOCK_FILE {
            if !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "ocd.lock must be a regular file",
                ));
            }
        } else {
            has_other_entries = true;
        }
    }

    if !has_metadata {
        if has_other_entries || has_temp_files {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root is non-empty without portable.json",
            ));
        }
        if has_init_staging {
            return Ok(RootState::Initializing);
        }
        return Ok(RootState::Fresh);
    }

    let metadata = read_metadata(&root.join(PORTABLE_METADATA_FILE))?;
    match metadata.phase {
        PortablePhase::Initializing => {
            if metadata.instance_id.is_some() {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "portable.json initializing state must not contain an instance_id",
                ));
            }
            Ok(RootState::Initializing)
        }
        PortablePhase::Initialized => {
            if has_temp_files || has_init_staging {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "portable root contains unknown entries; refusing to initialize",
                ));
            }
            let Some(raw_id) = metadata.instance_id.as_deref() else {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "portable.json initialized state is missing instance_id",
                ));
            };
            let id = InstanceId::from_str(raw_id).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "portable.json contains an invalid instance_id",
                )
            })?;
            Ok(RootState::Initialized(id))
        }
    }
}

pub(super) fn read_metadata(path: &Path) -> Result<PortableMetadata, PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "portable.json could not be inspected",
        )
    })?;
    if open_compute_host::is_reparse_point(&meta) || !meta.is_file() || meta.len() > 16 * 1024 {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "portable.json is invalid",
        ));
    }
    let bytes = fs::read(path).map_err(|_| {
        PlatformError::new(ErrorCode::ConfigInvalid, "failed to read portable.json")
    })?;
    let parsed: PortableMetadata = serde_json::from_slice(&bytes)
        .map_err(|_| PlatformError::new(ErrorCode::ConfigInvalid, "portable.json is malformed"))?;
    if parsed.schema_version != PORTABLE_SCHEMA_VERSION {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "portable.json schema_version is incompatible with this binary",
        ));
    }
    Ok(parsed)
}

fn write_initial_metadata(root: &Path) -> Result<(), PlatformError> {
    let bytes = serde_json::to_vec_pretty(&PortableMetadata {
        schema_version: PORTABLE_SCHEMA_VERSION,
        phase: PortablePhase::Initializing,
        instance_id: None,
    })
    .map_err(|_| PlatformError::new(ErrorCode::Internal, "failed to serialize portable.json"))?;
    let staging_path = root.join(INIT_STAGING_FILE);
    remove_owned_regular_file_if_present(&staging_path)?;
    let mut file = open_compute_host::open_regular_nofollow(&staging_path, true, true, true)
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to create portable init staging file",
            )
        })?;
    file.write_all(&bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to write portable init staging file",
        )
    })?;
    file.sync_all().map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to sync portable init staging file",
        )
    })?;
    drop(file);
    open_compute_host::set_private_file_permissions(&staging_path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to secure portable init staging file",
        )
    })?;
    open_compute_host::atomic_replace_file(&staging_path, &root.join(PORTABLE_METADATA_FILE))
        .map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to publish portable.json")
        })?;
    open_compute_host::sync_dir(root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to sync portable root directory",
        )
    })
}

fn write_metadata(root: &Path, metadata: &PortableMetadata) -> Result<(), PlatformError> {
    let bytes = serde_json::to_vec_pretty(metadata).map_err(|_| {
        PlatformError::new(ErrorCode::Internal, "failed to serialize portable.json")
    })?;
    atomic_write(&root.join(PORTABLE_METADATA_FILE), &bytes)
}

fn ensure_portable_dirs(root: &Path) -> Result<(), PlatformError> {
    for rel in [
        "data",
        "data/keys",
        "data/objects",
        "extensions",
        "cache",
        "run",
        "run/keys",
        "tmp",
    ] {
        let dir = root.join(rel);
        ensure_dir_secure(&dir)?;
        validate_owned_real_dir(&dir)?;
    }
    Ok(())
}

fn rotate_runtime_tokens(
    root: &Path,
    guard: &mut EphemeralRunGuard<'_>,
) -> Result<(PathBuf, SecretString), PlatformError> {
    validate_owned_real_dir(root)?;
    let run_dir = root.join("run");
    validate_owned_real_dir(&run_dir)?;
    let keys_dir = run_dir.join("keys");
    validate_owned_real_dir(&keys_dir)?;
    for name in TOKEN_FILES {
        let path = keys_dir.join(name);
        verify_existing_private_file(&path)?;
    }
    let (admin, deployer, read_only) = generate_distinct_tokens()?;
    for (name, value) in [
        (ADMIN_TOKEN_FILE, admin.as_str()),
        (DEPLOYER_TOKEN_FILE, deployer.as_str()),
        (READ_ONLY_TOKEN_FILE, read_only.as_str()),
    ] {
        let path = keys_dir.join(name);
        let mut body = value.as_bytes().to_vec();
        body.push(b'\n');
        atomic_write_with_on_publish(&path, &body, || {
            guard.record_published_token(name);
        })?;
        open_compute_host::set_private_file_permissions(&path).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to secure portable token file",
            )
        })?;
    }
    Ok((keys_dir.join(ADMIN_TOKEN_FILE), SecretString::new(deployer)))
}

/// Remove ephemeral runtime credentials published by this run and allowlisted runtime sockets.
pub(super) fn cleanup_ephemeral_run_files(
    root: &Path,
    published_tokens: &[&str],
    clean_sockets: bool,
) {
    if published_tokens.is_empty() && !clean_sockets {
        return;
    }
    if validate_owned_real_dir(root).is_err() {
        return;
    }
    let run_dir = root.join("run");
    if validate_owned_real_dir(&run_dir).is_err() {
        return;
    }
    if !published_tokens.is_empty() {
        let keys_dir = run_dir.join("keys");
        if validate_owned_real_dir(&keys_dir).is_ok() {
            for name in published_tokens {
                let path = keys_dir.join(name);
                if let Ok(meta) = fs::symlink_metadata(&path)
                    && !open_compute_host::is_reparse_point(&meta)
                    && meta.is_file()
                    && verify_owner_if_unix(&meta).is_ok()
                {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    if clean_sockets {
        clean_stale_run_sockets(&run_dir);
    }
}

fn recover_owned_staging(root: &Path) -> Result<(), PlatformError> {
    crate::task_workspace::recover(
        &root.join("tmp"),
        &["caddy-tool-", "caddy-validate-"],
        "tool.lease",
    )?;
    let lease = root.join("data/runtime/child.lease");
    if path_present_or_unknown(&lease) || path_present_or_unknown(&lease.with_extension("staging"))
    {
        open_compute_runtime::PersistentHostProcess::recover_orphan(&lease)?;
    }
    let ext_dir = root.join("data/runtime/extensions");
    if let Ok(meta) = fs::symlink_metadata(&ext_dir)
        && !open_compute_host::is_reparse_point(&meta)
        && meta.is_dir()
    {
        for entry in fs::read_dir(&ext_dir).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to inspect portable extension runtime directory",
            )
        })? {
            let entry = entry.map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to inspect portable extension runtime entry",
                )
            })?;
            let path = entry.path();
            let Ok(entry_meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if open_compute_host::is_reparse_point(&entry_meta) || !entry_meta.is_dir() {
                continue;
            }
            let provider_lease = path.join("provider.lease");
            if path_present_or_unknown(&provider_lease)
                || path_present_or_unknown(&provider_lease.with_extension("staging"))
            {
                open_compute_runtime::PersistentHostProcess::recover_orphan(&provider_lease)?;
            }
        }
    }
    clean_stale_run_sockets(&root.join("run"));
    Ok(())
}

fn clean_stale_run_sockets(run_dir: &Path) {
    #[cfg(windows)]
    {
        let _ = run_dir;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        for name in RUNTIME_SOCKET_FILES {
            let path = run_dir.join(name);
            if let Ok(meta) = fs::symlink_metadata(&path)
                && !open_compute_host::is_reparse_point(&meta)
                && meta.file_type().is_socket()
                && verify_owner_if_unix(&meta).is_ok()
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn is_atomic_temp_file(name: &str) -> bool {
    name.strip_prefix(".tmp-")
        .is_some_and(|rest| uuid::Uuid::parse_str(rest).is_ok())
}

pub(super) fn clean_root_atomic_temps(root: &Path) -> Result<(), PlatformError> {
    let entries = fs::read_dir(root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to read portable root directory",
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to read portable root entry")
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root contains a non-UTF-8 entry",
            )
        })?;
        if !is_atomic_temp_file(&name) {
            continue;
        }
        remove_owned_regular_file_if_present(&entry.path())?;
    }
    Ok(())
}

fn remove_owned_regular_file_if_present(path: &Path) -> Result<(), PlatformError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "portable staging file must be a regular file",
                ));
            }
            verify_owner_if_unix(&meta)?;
            fs::remove_file(path).map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to remove stale portable staging file",
                )
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to inspect portable staging file",
        )),
    }
}

fn validate_owned_real_dir(path: &Path) -> Result<(), PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        PlatformError::new(ErrorCode::PathInvalid, "portable directory is unavailable")
    })?;
    if open_compute_host::is_reparse_point(&meta) || !meta.is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "portable directory must be a real directory",
        ));
    }
    verify_owner_if_unix(&meta)
}

fn require_existing_regular_file(path: &Path, _label: &str) -> Result<(), PlatformError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "required portable file is missing; refusing to re-initialize",
        )
    })?;
    if open_compute_host::is_reparse_point(&meta) || !meta.is_file() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "required portable file must be a regular file",
        ));
    }
    verify_owner_if_unix(&meta)?;
    Ok(())
}

fn verify_existing_private_file(path: &Path) -> Result<(), PlatformError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_file() {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "existing portable token path is not a regular file",
                ));
            }
            verify_owner_if_unix(&meta)?;
            if !open_compute_host::is_private_permissions(path).unwrap_or(false) {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "existing portable token file permissions are not private",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to inspect existing portable token file",
        )),
    }
}

fn verify_owner_if_unix(meta: &fs::Metadata) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != rustix::process::getuid().as_raw() {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root entry is owned by another user",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(())
}

fn path_present_or_unknown(path: &Path) -> bool {
    !matches!(
        fs::symlink_metadata(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

fn reject_default_managed_roots(candidate: &Path) -> Result<(), PlatformError> {
    let canonical_candidate = normalize_with_existing(candidate).ok();
    for managed in default_managed_roots() {
        if path_has_prefix(candidate, &managed) {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable mode refuses managed OCD root directories",
            ));
        }
        if let Ok(canonical_managed) = normalize_with_existing(&managed)
            && (path_has_prefix(candidate, &canonical_managed)
                || canonical_candidate
                    .as_deref()
                    .is_some_and(|cand| path_has_prefix(cand, &canonical_managed)))
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable mode refuses managed OCD root directories",
            ));
        }
    }
    Ok(())
}

fn default_managed_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(unix)]
    {
        roots.push(PathBuf::from(
            crate::instance_registry::SYSTEM_REGISTRY_ROOT,
        ));
        if let Ok(home) = crate::instance_registry::user_home_for_uid() {
            roots.push(home.join(".open-compute"));
        }
    }
    #[cfg(windows)]
    {
        if let Ok(system_root) = open_compute_host::system_data_root() {
            roots.push(system_root);
        }
        if let Ok(user_root) = open_compute_host::user_data_root() {
            roots.push(user_root);
        }
    }
    roots
}
