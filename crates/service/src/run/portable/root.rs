//! Private portable root validation, `portable.json` state machine, token rotation, and cleanup.

use super::config::{
    load_and_validate_portable_config, path_has_prefix, render_portable_config_toml,
};
use crate::config_load::{LoadedConfig, canonicalize_path};
use crate::setup::generate_distinct_tokens;
use open_compute_core::clock::SystemClock;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, SecretString};
use open_compute_storage::PlatformStorage;
use open_compute_storage::fs::{atomic_write, ensure_dir_secure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

pub(super) const PORTABLE_METADATA_FILE: &str = "portable.json";
pub(super) const PORTABLE_SCHEMA_VERSION: u32 = 1;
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

const TOKEN_FILES: &[&str] = &["admin.token", "deployer.token", "read-only.token"];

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
            let parent_meta = fs::symlink_metadata(parent).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "--data-dir parent directory does not exist",
                )
            })?;
            if !parent_meta.is_dir() {
                return Err(PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "--data-dir parent must be a directory",
                ));
            }
            let canonical_parent = canonicalize_path(parent).map_err(|_| {
                PlatformError::new(
                    ErrorCode::ConfigPathInvalid,
                    "--data-dir parent could not be canonicalized",
                )
            })?;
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
pub(super) fn prepare_locked_root(root: &Path) -> Result<PreparedPortableRoot, PlatformError> {
    reject_default_managed_roots(root)?;
    let root_meta = fs::symlink_metadata(root)
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "portable root is unavailable"))?;
    if open_compute_host::is_reparse_point(&root_meta) || !root_meta.is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "portable root must be a real directory",
        ));
    }
    verify_owner_if_unix(&root_meta)?;
    let state = inspect_root_contents(root)?;
    open_compute_host::set_private_dir_permissions(root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to apply private permissions to portable root",
        )
    })?;
    match state {
        RootState::Fresh => initialize_or_resume(root, true),
        RootState::Initializing => initialize_or_resume(root, false),
        RootState::Initialized(expected_id) => reopen_initialized(root, expected_id),
    }
}

fn initialize_or_resume(root: &Path, fresh: bool) -> Result<PreparedPortableRoot, PlatformError> {
    ensure_portable_dirs(root)?;
    if fresh {
        write_metadata(
            root,
            &PortableMetadata {
                schema_version: PORTABLE_SCHEMA_VERSION,
                phase: PortablePhase::Initializing,
                instance_id: None,
            },
        )?;
    }

    let config_path = root.join(CONFIG_FILE);
    if !config_path.exists() {
        let toml = render_portable_config_toml(root)?;
        write_exclusive_private(&config_path, toml.as_bytes())?;
    }
    let loaded = load_and_validate_portable_config(root)?;

    // Validate/reclaim any partial runtime artifacts and rotate tokens only after config checks pass.
    recover_owned_staging(root)?;
    let (admin_token_path, deployer_token) = rotate_runtime_tokens(root)?;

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
) -> Result<PreparedPortableRoot, PlatformError> {
    require_existing_regular_file(&root.join(CONFIG_FILE), "compute.toml")?;
    require_existing_regular_file(&root.join("data/control.sqlite"), "data/control.sqlite")?;
    require_existing_regular_file(&root.join("data/keys/master.key"), "data/keys/master.key")?;

    let loaded = load_and_validate_portable_config(root)?;
    ensure_portable_dirs(root)?;
    recover_owned_staging(root)?;
    let (admin_token_path, deployer_token) = rotate_runtime_tokens(root)?;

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
    let mut has_other_entries = false;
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
        if !ALLOWED_TOP_LEVEL.contains(&name.as_str()) {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root contains unknown entries; refusing to initialize",
            ));
        }
        if name == PORTABLE_METADATA_FILE {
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
        if has_other_entries {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "portable root is non-empty without portable.json",
            ));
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
        if let Ok(meta) = fs::symlink_metadata(&dir) {
            verify_owner_if_unix(&meta)?;
        }
    }
    Ok(())
}

fn rotate_runtime_tokens(root: &Path) -> Result<(PathBuf, SecretString), PlatformError> {
    let keys_dir = root.join("run/keys");
    ensure_dir_secure(&keys_dir)?;
    for name in TOKEN_FILES {
        let path = keys_dir.join(name);
        verify_existing_private_file(&path)?;
    }
    let (admin, deployer, read_only) = generate_distinct_tokens()?;
    for (name, value) in [
        ("admin.token", admin.as_str()),
        ("deployer.token", deployer.as_str()),
        ("read-only.token", read_only.as_str()),
    ] {
        let path = keys_dir.join(name);
        let mut body = value.as_bytes().to_vec();
        body.push(b'\n');
        atomic_write(&path, &body)?;
        open_compute_host::set_private_file_permissions(&path).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to secure portable token file",
            )
        })?;
    }
    Ok((keys_dir.join("admin.token"), SecretString::new(deployer)))
}

/// Remove ephemeral runtime credentials and runtime socket leftovers after shutdown.
pub(super) fn cleanup_ephemeral_run_files(root: &Path) {
    let keys_dir = root.join("run/keys");
    for name in TOKEN_FILES {
        let path = keys_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !open_compute_host::is_reparse_point(&meta)
            && meta.is_file()
        {
            let _ = fs::remove_file(&path);
        }
    }
    clean_stale_run_sockets(&root.join("run"));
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
    let Ok(entries) = fs::read_dir(run_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "keys" {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !open_compute_host::is_reparse_point(&meta)
            && !meta.is_dir()
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_exclusive_private(path: &Path, contents: &[u8]) -> Result<(), PlatformError> {
    let mut file =
        open_compute_host::open_regular_nofollow(path, true, true, true).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "refusing to overwrite an existing portable file",
            )
        })?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to write portable file"))?;
    open_compute_host::set_private_file_permissions(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to secure portable config file",
        )
    })?;
    Ok(())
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
    for managed in default_managed_roots() {
        if path_has_prefix(candidate, &managed) {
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
