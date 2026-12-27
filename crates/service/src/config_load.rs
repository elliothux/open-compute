//! Secure absolute-path config load and explicit `.env` loading with no-follow semantics.

use crate::ai_tokenizer::AiTokenizerRegistry;
use open_compute_core::config::{validate_bootstrap_config_path, validate_bootstrap_env_file_path};
use open_compute_core::{
    DaemonGatewayConfig, ErrorCode, PlatformConfig, PlatformError, Redactor, SecretString,
};
#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Formatter};
use std::fs::File;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Conservative TOML size bound.
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// Conservative explicit instance `.env` size bound.
pub const MAX_ENV_FILE_BYTES: u64 = 64 * 1024;
const MAX_ENV_ENTRIES: usize = 512;
const MAX_CADDY_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CADDY_INPUT_BYTES: u64 = 4 * MAX_CADDY_FILE_BYTES;

/// Explicit per-instance environment values loaded from an operator-supplied `.env` file.
///
/// Values are stored in zeroizing [`SecretString`] wrappers and are never written to the
/// shared process environment (`std::env::set_var` is never called), preserving isolation
/// across multiple instances inside one `ocd` daemon.
#[derive(Clone, Default)]
pub struct InstanceEnv {
    source: Option<PathBuf>,
    values: BTreeMap<String, SecretString>,
}

impl InstanceEnv {
    /// Construct an empty environment overlay with no `.env` source.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// True when no explicit `.env` entries are loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Number of loaded `.env` entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Canonical path of the loaded `.env` file, when present.
    #[must_use]
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// Look up an entry loaded strictly from this instance's `.env` file.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SecretString> {
        self.values.get(name)
    }

    /// Resolve `name` preferring this instance's explicit `.env` file, falling back
    /// to the inherited process environment only when `name` is absent from `.env`.
    #[must_use]
    pub fn get_or_process(&self, name: &str) -> Option<SecretString> {
        if let Some(secret) = self.values.get(name) {
            return Some(secret.clone());
        }
        std::env::var(name).ok().map(SecretString::new)
    }

    /// Iterate over all loaded `(name, secret)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &SecretString)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value))
    }

    /// Register every loaded secret value with `redactor` so it never reaches logs or errors.
    pub fn register_with_redactor(&self, redactor: &mut Redactor) {
        for value in self.values.values() {
            register_secret_with_lines(redactor, value.expose());
        }
    }
}

/// Register a secret and its LF-split line segments (`>= 4` bytes) after stripping
/// only a single trailing `\r` per line so embedded `\r` characters are preserved.
pub(crate) fn register_secret_with_lines(redactor: &mut Redactor, value: &str) {
    if value.is_empty() {
        return;
    }
    redactor.register_str(value);
    if !value.contains('\n') {
        if let Some(trimmed) = value.strip_suffix('\r')
            && trimmed.len() >= 4
        {
            redactor.register_str(trimmed);
        }
        return;
    }
    let mut normalized = Zeroizing::new(String::with_capacity(value.len()));
    for (idx, raw_segment) in value.split('\n').enumerate() {
        if idx > 0 {
            normalized.push('\n');
        }
        let segment = raw_segment.strip_suffix('\r').unwrap_or(raw_segment);
        normalized.push_str(segment);
        if segment.len() >= 4 {
            redactor.register_str(segment);
        }
    }
    if normalized.as_str() != value && !normalized.is_empty() {
        redactor.register_str(&normalized);
    }
}

impl Debug for InstanceEnv {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceEnv")
            .field("source", &self.source)
            .field("len", &self.values.len())
            .finish()
    }
}

impl open_compute_artifacts::CredentialEnv for InstanceEnv {
    fn get(&self, name: &str) -> Option<SecretString> {
        self.get_or_process(name)
    }
}

/// Config loaded from an exact path along with any explicit instance `.env` values.
#[derive(Clone, Debug)]
pub struct LoadedConfig {
    /// Canonical absolute path of the exact opened configuration file.
    pub path: PathBuf,
    /// Parsed and statically validated configuration.
    pub config: PlatformConfig,
    /// Explicit per-instance environment values from `--env-file` or `instance.env_file`.
    pub env: InstanceEnv,
}

/// Open `path` without following links, require a regular UTF-8 file, parse strictly.
pub fn load_platform_config(path: &Path) -> Result<LoadedConfig, PlatformError> {
    load_platform_config_with_env(path, None)
}

/// Open `path` with an optional explicit `--env-file` override.
pub fn load_platform_config_with_env(
    path: &Path,
    env_file_override: Option<&Path>,
) -> Result<LoadedConfig, PlatformError> {
    validate_bootstrap_config_path(path)?;
    if let Some(env_path) = env_file_override {
        validate_bootstrap_env_file_path(env_path)?;
    }
    let startup_cwd = std::env::current_dir().map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "startup working directory is unavailable",
        )
    })?;
    load_platform_config_with_env_from(path, env_file_override, &startup_cwd)
}

/// Load a config whose path must already be absolute.
pub(crate) fn load_absolute_platform_config(path: &Path) -> Result<LoadedConfig, PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must be absolute",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config parent is invalid",
        )
    })?;
    load_platform_config_from(path, parent)
}

/// Load a config using one previously captured startup working directory.
pub fn load_platform_config_from(
    path: &Path,
    startup_cwd: &Path,
) -> Result<LoadedConfig, PlatformError> {
    load_platform_config_with_env_from(path, None, startup_cwd)
}

/// Load a config and optional explicit `.env` override using one previously captured
/// startup working directory. Never searches cwd or `$HOME` implicitly.
pub fn load_platform_config_with_env_from(
    path: &Path,
    env_file_override: Option<&Path>,
    startup_cwd: &Path,
) -> Result<LoadedConfig, PlatformError> {
    load_platform_config_with_env_for_scope_from(
        path,
        env_file_override,
        startup_cwd,
        crate::instance_registry::ServiceScope::User,
    )
}

/// Load a config scoped to `ServiceScope` so Windows system-service `.env` ACLs match `auth.rs`.
pub(crate) fn load_platform_config_for_scope_from(
    path: &Path,
    startup_cwd: &Path,
    scope: crate::instance_registry::ServiceScope,
) -> Result<LoadedConfig, PlatformError> {
    load_platform_config_with_env_for_scope_from(path, None, startup_cwd, scope)
}

pub(crate) fn load_platform_config_with_env_for_scope_from(
    path: &Path,
    env_file_override: Option<&Path>,
    startup_cwd: &Path,
    scope: crate::instance_registry::ServiceScope,
) -> Result<LoadedConfig, PlatformError> {
    validate_bootstrap_config_path(path)?;
    if let Some(env_path) = env_file_override {
        validate_bootstrap_env_file_path(env_path)?;
    }
    if !startup_cwd.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "startup working directory must be absolute",
        ));
    }
    let candidate = lexical_absolute(startup_cwd, path)?;
    let leaf = candidate.file_name().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must name a regular file",
        )
    })?;
    let parent = candidate.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config parent is invalid",
        )
    })?;
    let config_base = canonicalize_path(parent).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config parent is unavailable",
        )
    })?;
    let opened_path = config_base.join(leaf);
    let file = open_config_file_nofollow(&config_base, leaf)?;
    let meta = file.metadata().map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must be a regular file",
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must be a regular file",
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config file exceeds the conservative size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "failed to read bootstrap --config file",
            )
        })?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config file exceeds the conservative size limit",
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigParseFailed,
            "bootstrap --config file is not valid UTF-8",
        )
    })?;
    let config = PlatformConfig::from_toml_str_at(text, &config_base)?;
    let _ = AiTokenizerRegistry::load(&config.ai)?;
    let env = match env_file_override {
        Some(override_path) => load_instance_env_file_for_scope(override_path, startup_cwd, scope)?,
        None => match &config.instance.env_file {
            Some(configured_path) => {
                load_instance_env_file_for_scope(configured_path, &config_base, scope)?
            }
            None => InstanceEnv::empty(),
        },
    };
    Ok(LoadedConfig {
        path: opened_path,
        config,
        env,
    })
}

/// Open an explicit `.env` file without following links, verify `0600` (Unix) / private ACL
/// (Windows) permissions and conservative size bounds, and strictly parse `KEY=VALUE` lines
/// into zeroizing [`SecretString`] entries without mutating process env.
pub fn load_instance_env_file(path: &Path, base_dir: &Path) -> Result<InstanceEnv, PlatformError> {
    load_instance_env_file_for_scope(path, base_dir, crate::instance_registry::ServiceScope::User)
}

fn load_instance_env_file_for_scope(
    path: &Path,
    base_dir: &Path,
    scope: crate::instance_registry::ServiceScope,
) -> Result<InstanceEnv, PlatformError> {
    validate_bootstrap_env_file_path(path)?;
    if !base_dir.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "base directory for explicit .env path must be absolute",
        ));
    }
    let candidate = lexical_absolute(base_dir, path)?;
    let leaf = candidate.file_name().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env path must name a regular file",
        )
    })?;
    let parent = candidate.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env parent directory is invalid",
        )
    })?;
    let canonical_parent = canonicalize_path(parent).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env parent directory is unavailable",
        )
    })?;
    let opened_path = canonical_parent.join(leaf);
    let file = open_env_file_nofollow(&canonical_parent, leaf)?;
    let meta = file.metadata().map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file could not be inspected",
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env path must be a regular file",
        ));
    }
    validate_env_file_permissions(&opened_path, &meta, scope)?;
    if meta.len() > MAX_ENV_FILE_BYTES {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file exceeds the conservative size limit",
        ));
    }
    let capacity = usize::try_from(MAX_ENV_FILE_BYTES.saturating_add(1)).unwrap_or(64 * 1024);
    let mut raw_bytes = Zeroizing::new(Vec::with_capacity(capacity));
    file.take(MAX_ENV_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw_bytes)
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::SecretRefInvalid,
                "failed to read instance .env file",
            )
        })?;
    if raw_bytes.len() as u64 > MAX_ENV_FILE_BYTES {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file exceeds the conservative size limit",
        ));
    }
    if raw_bytes.contains(&0) {
        return Err(PlatformError::new(
            ErrorCode::ConfigParseFailed,
            "instance .env file must not contain NUL bytes",
        ));
    }
    let text = std::str::from_utf8(&raw_bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigParseFailed,
            "instance .env file is not valid UTF-8",
        )
    })?;
    let values = parse_strict_env(text)?;
    Ok(InstanceEnv {
        source: Some(opened_path),
        values,
    })
}

fn parse_strict_env(source: &str) -> Result<BTreeMap<String, SecretString>, PlatformError> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut values = BTreeMap::new();
    for raw_line in source.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (raw_key, raw_value) = line.split_once('=').ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env line must have KEY=VALUE syntax",
            )
        })?;
        let key = raw_key.trim_start_matches([' ', '\t']);
        if !is_valid_env_key(key) {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env key must match [A-Z_][A-Z0-9_]* without trailing whitespace",
            ));
        }
        if values.contains_key(key) {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env file contains a duplicate key",
            ));
        }
        if values.len() >= MAX_ENV_ENTRIES {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env file exceeds the maximum entry count",
            ));
        }
        let parsed = parse_strict_env_value(raw_value)?;
        values.insert(key.to_owned(), parsed);
    }
    Ok(values)
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn parse_strict_env_value(raw_value: &str) -> Result<SecretString, PlatformError> {
    let trimmed_start = raw_value.trim_start_matches([' ', '\t']);
    if let Some(after_open) = trimmed_start.strip_prefix('"') {
        let mut out = Zeroizing::new(String::with_capacity(after_open.len()));
        let mut chars = after_open.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err(PlatformError::new(
                            ErrorCode::ConfigParseFailed,
                            "instance .env double-quoted value has an incomplete escape",
                        ));
                    };
                    match escaped {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        _ => {
                            return Err(PlatformError::new(
                                ErrorCode::ConfigParseFailed,
                                "instance .env double-quoted value has an unsupported escape sequence",
                            ));
                        }
                    }
                }
                '"' => {
                    closed = true;
                    break;
                }
                other => out.push(other),
            }
        }
        if !closed {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env double-quoted value has an unclosed quote",
            ));
        }
        let trailing = chars.as_str();
        if !trailing.chars().all(|c| c == ' ' || c == '\t') {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env double-quoted value has unexpected trailing characters",
            ));
        }
        return Ok(SecretString::new(std::mem::take(&mut *out)));
    }
    if let Some(after_open) = trimmed_start.strip_prefix('\'') {
        let Some((inner, trailing)) = after_open.split_once('\'') else {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env single-quoted value has an unclosed quote",
            ));
        };
        if !trailing.chars().all(|c| c == ' ' || c == '\t') {
            return Err(PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "instance .env single-quoted value has unexpected trailing characters",
            ));
        }
        return Ok(SecretString::new(inner.to_owned()));
    }
    let unquoted = trimmed_start.trim_end_matches([' ', '\t']);
    if unquoted.contains('"') || unquoted.contains('\'') {
        return Err(PlatformError::new(
            ErrorCode::ConfigParseFailed,
            "instance .env unquoted value must not contain quotes",
        ));
    }
    Ok(SecretString::new(unquoted.to_owned()))
}

#[cfg(unix)]
fn open_env_file_nofollow(
    canonical_parent: &Path,
    leaf: &std::ffi::OsStr,
) -> Result<File, PlatformError> {
    let parent_fd = open_absolute_dir_nofollow(canonical_parent).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "failed to open canonical instance .env parent",
        )
    })?;
    let fd = rustix::fs::openat(
        &parent_fd,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|err| {
        if err == rustix::io::Errno::LOOP {
            PlatformError::new(
                ErrorCode::SecretRefInvalid,
                "instance .env path must not be a symlink",
            )
        } else {
            PlatformError::new(
                ErrorCode::SecretRefInvalid,
                "instance .env file could not be opened without following links",
            )
        }
    })?;
    Ok(File::from(fd))
}

#[cfg(windows)]
fn open_env_file_nofollow(
    canonical_parent: &Path,
    leaf: &std::ffi::OsStr,
) -> Result<File, PlatformError> {
    let _parent = open_compute_host::open_dir_nofollow(canonical_parent).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "failed to open canonical instance .env parent",
        )
    })?;
    let target = canonical_parent.join(leaf);
    let meta = std::fs::symlink_metadata(&target).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file could not be opened without following links",
        )
    })?;
    if open_compute_host::is_reparse_point(&meta) {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env path must not be a symlink",
        ));
    }
    open_compute_host::open_regular_nofollow(&target, false, false, false).map_err(|_| {
        PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file could not be opened without following links",
        )
    })
}

#[cfg(unix)]
fn validate_env_file_permissions(
    _path: &Path,
    meta: &std::fs::Metadata,
    _scope: crate::instance_registry::ServiceScope,
) -> Result<(), PlatformError> {
    if meta.permissions().mode() & 0o777 != 0o600 {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file must have mode 0600",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_env_file_permissions(
    path: &Path,
    _meta: &std::fs::Metadata,
    scope: crate::instance_registry::ServiceScope,
) -> Result<(), PlatformError> {
    let is_private = if scope == crate::instance_registry::ServiceScope::System {
        match crate::service_manager::system_service_user() {
            Ok(user) => open_compute_host::is_private_service_permissions(path, &user.name),
            Err(_) => {
                return Err(PlatformError::new(
                    ErrorCode::SecretRefInvalid,
                    "instance .env file service account could not be resolved",
                ));
            }
        }
    } else {
        open_compute_host::is_private_permissions(path)
    }
    .unwrap_or(false);
    if !is_private {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "instance .env file must have private owner permissions",
        ));
    }
    Ok(())
}

pub(crate) fn validate_caddy_sources(gateway: &DaemonGatewayConfig) -> Result<(), PlatformError> {
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    for file in &gateway.caddy {
        let canonical = canonicalize_path(&file.caddy_file).map_err(|_| caddy_source_invalid())?;
        if !seen.insert(canonical.clone()) {
            return Err(caddy_source_invalid());
        }
        let metadata = open_compute_host::open_regular_nofollow(&canonical, false, false, false)
            .and_then(|file| file.metadata())
            .map_err(|_| caddy_source_invalid())?;
        if !metadata.is_file() || metadata.len() > MAX_CADDY_FILE_BYTES {
            return Err(caddy_source_invalid());
        }
        total += metadata.len();
        if total > MAX_CADDY_INPUT_BYTES {
            return Err(caddy_source_invalid());
        }
    }
    Ok(())
}

fn caddy_source_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigPathInvalid,
        "public gateway Caddyfile is missing, unreadable, duplicate, or too large",
    )
}

pub(crate) fn lexical_absolute(base: &Path, path: &Path) -> Result<PathBuf, PlatformError> {
    use std::path::Component;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(PlatformError::new(
                        ErrorCode::ConfigPathInvalid,
                        "bootstrap --config path escapes the filesystem root",
                    ));
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    if !normalized.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path did not resolve to an absolute path",
        ));
    }
    Ok(normalized)
}

/// Canonicalize `path` and strip Windows `\\?\` verbatim prefixes on disk and UNC paths.
pub(crate) fn canonicalize_path(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        Ok(strip_verbatim_prefix(canonical))
    }
    #[cfg(not(windows))]
    {
        Ok(canonical)
    }
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(disk) => {
                let mut raw = std::ffi::OsString::from(format!("{}:", char::from(disk)));
                let tail = components.as_path().as_os_str();
                if tail.is_empty() {
                    raw.push(r"\");
                } else {
                    raw.push(tail);
                }
                PathBuf::from(raw)
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut raw = std::ffi::OsString::from(r"\\");
                raw.push(server);
                raw.push(r"\");
                raw.push(share);
                raw.push(components.as_path().as_os_str());
                PathBuf::from(raw)
            }
            _ => path,
        },
        _ => path,
    }
}

#[cfg(unix)]
fn open_config_file_nofollow(
    config_base: &Path,
    leaf: &std::ffi::OsStr,
) -> Result<File, PlatformError> {
    let config_parent = open_absolute_dir_nofollow(config_base)?;
    open_regular_nofollow(&config_parent, leaf)
}

#[cfg(windows)]
fn open_config_file_nofollow(
    config_base: &Path,
    leaf: &std::ffi::OsStr,
) -> Result<File, PlatformError> {
    let _config_parent = open_compute_host::open_dir_nofollow(config_base).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "failed to open canonical bootstrap --config parent",
        )
    })?;
    let target = config_base.join(leaf);
    let meta = std::fs::symlink_metadata(&target).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "bootstrap --config path must be a regular file",
            )
        } else {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "failed to open bootstrap --config without following links",
            )
        }
    })?;
    if open_compute_host::is_reparse_point(&meta) {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must not be a symlink",
        ));
    }
    if !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must be a regular file",
        ));
    }
    open_compute_host::open_regular_nofollow(&target, false, false, false).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "bootstrap --config path must be a regular file",
            )
        } else {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "failed to open bootstrap --config without following links",
            )
        }
    })
}

#[cfg(unix)]
fn open_regular_nofollow(parent: &OwnedFd, leaf: &std::ffi::OsStr) -> Result<File, PlatformError> {
    let fd = rustix::fs::openat(
        parent,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|err| {
        if err == rustix::io::Errno::LOOP {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "bootstrap --config path must not be a symlink",
            )
        } else if err == rustix::io::Errno::NOENT {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "bootstrap --config path must be a regular file",
            )
        } else {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "failed to open bootstrap --config without following links",
            )
        }
    })?;
    Ok(File::from(fd))
}

#[cfg(unix)]
fn open_absolute_dir_nofollow(path: &Path) -> Result<OwnedFd, PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "canonical bootstrap --config parent must be absolute",
        ));
    }
    let mut directory = rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "failed to open filesystem root for bootstrap --config",
        )
    })?;
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        directory = rustix::fs::openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigPathInvalid,
                "failed to open canonical bootstrap --config parent",
            )
        })?;
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_compute_core::CaddyFileConfig;

    #[test]
    fn gateway_caddy_sources_require_distinct_readable_bounded_files() {
        let temporary = tempfile::tempdir().unwrap();
        let first = temporary.path().join("first.caddyfile");
        std::fs::write(&first, "example.com { respond ok }").unwrap();
        let mut gateway = DaemonGatewayConfig {
            ingress_ipv4: vec!["203.0.113.10".parse().unwrap()],
            ingress_ipv6: Vec::new(),
            https_listen: "127.0.0.1:8443".parse().unwrap(),
            challenge_dns_listen: "127.0.0.1:8053".parse().unwrap(),
            proxy_protocol_from: Vec::new(),
            caddy: vec![CaddyFileConfig {
                caddy_file: first.clone(),
            }],
        };
        validate_caddy_sources(&gateway).unwrap();

        let alternate = temporary.path().join("alternate");
        std::fs::create_dir(&alternate).unwrap();
        gateway.caddy.push(CaddyFileConfig {
            caddy_file: alternate.join("../first.caddyfile"),
        });
        assert!(validate_caddy_sources(&gateway).is_err());
        gateway.caddy.pop();

        gateway.caddy[0].caddy_file = temporary.path().join("missing.caddyfile");
        assert!(validate_caddy_sources(&gateway).is_err());
        gateway.caddy[0].caddy_file = alternate;
        assert!(validate_caddy_sources(&gateway).is_err());
        gateway.caddy[0].caddy_file = first.clone();

        std::fs::write(&first, vec![b'x'; (MAX_CADDY_FILE_BYTES + 1) as usize]).unwrap();
        assert!(validate_caddy_sources(&gateway).is_err());
        let full = vec![b'x'; MAX_CADDY_FILE_BYTES as usize];
        std::fs::write(&first, &full).unwrap();
        for index in 0..4 {
            let path = temporary.path().join(format!("{index}.caddyfile"));
            std::fs::write(&path, &full).unwrap();
            gateway.caddy.push(CaddyFileConfig { caddy_file: path });
        }
        assert!(validate_caddy_sources(&gateway).is_err());
    }

    fn write_private_env(path: &Path, body: &[u8]) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(path).unwrap();
    }

    fn write_minimal_config(dir: &Path, filename: &str, extra: &str) -> PathBuf {
        let data_dir = dir.join(format!("{filename}-data"));
        let path = dir.join(filename);
        let toml = format!(
            "[data]\npath = {:?}\nmaster_key_file = {:?}\n\n[storage]\nbackend = \"local\"\n\n{extra}",
            data_dir,
            data_dir.join("keys/master.key")
        );
        std::fs::write(&path, toml).unwrap();
        path
    }

    #[test]
    fn explicit_env_file_isolates_multiple_instances_without_mutating_process_env() {
        let dir = tempfile::tempdir().unwrap();
        let env_a = dir.path().join("instance-a.env");
        let env_b = dir.path().join("instance-b.env");
        write_private_env(
            &env_a,
            b"# Instance A secrets\nOPEN_COMPUTE_DEPLOYER_TOKEN=dep-secret-alpha-111\nOPEN_COMPUTE_READ_ONLY_TOKEN=\"ro-secret-alpha-222\"\nS3_ACCESS_KEY='ak-alpha-333'\nS3_SECRET_KEY=sk-alpha-444\n",
        );
        write_private_env(
            &env_b,
            b"OPEN_COMPUTE_DEPLOYER_TOKEN=dep-secret-beta-555\nOPEN_COMPUTE_READ_ONLY_TOKEN=ro-secret-beta-666\nS3_ACCESS_KEY=ak-beta-777\nS3_SECRET_KEY=\"sk-beta-888\"\n",
        );

        let cfg_a = write_minimal_config(
            dir.path(),
            "a.toml",
            "[instance]\nenv_file = \"./instance-a.env\"\n",
        );
        let cfg_b = write_minimal_config(
            dir.path(),
            "b.toml",
            &format!("[instance]\nenv_file = {env_b:?}\n"),
        );

        let loaded_a = load_platform_config_from(&cfg_a, dir.path()).unwrap();
        let loaded_b = load_platform_config_from(&cfg_b, dir.path()).unwrap();

        // Process environment must NEVER be mutated by loading `.env`.
        assert!(std::env::var_os("OPEN_COMPUTE_DEPLOYER_TOKEN").is_none());
        assert!(std::env::var_os("S3_ACCESS_KEY").is_none());
        assert!(std::env::var_os("S3_SECRET_KEY").is_none());

        // Debug output must never leak loaded secret values.
        let debug_a = format!("{loaded_a:?}");
        assert!(!debug_a.contains("dep-secret-alpha-111"));
        assert!(!debug_a.contains("sk-alpha-444"));

        // Bearer token resolution stays strictly isolated per instance.
        let dep_a = crate::auth::resolve_bearer_auth_with_env(
            &loaded_a.config.auth.deployer_auth,
            &loaded_a.env,
        )
        .unwrap();
        let dep_b = crate::auth::resolve_bearer_auth_with_env(
            &loaded_b.config.auth.deployer_auth,
            &loaded_b.env,
        )
        .unwrap();
        assert_eq!(dep_a.expose(), "dep-secret-alpha-111");
        assert_eq!(dep_b.expose(), "dep-secret-beta-555");

        // Production S3 credential resolution works through promoted CredentialEnv.
        let s3 = open_compute_core::S3Config {
            access_key_id_env: Some("S3_ACCESS_KEY".to_owned()),
            access_key_id_file: None,
            secret_access_key_env: Some("S3_SECRET_KEY".to_owned()),
            secret_access_key_file: None,
            ..open_compute_core::S3Config::default()
        };
        let creds_a =
            open_compute_artifacts::resolve_s3_credentials_with(&s3, &loaded_a.env).unwrap();
        let creds_b =
            open_compute_artifacts::resolve_s3_credentials_with(&s3, &loaded_b.env).unwrap();
        assert_eq!(creds_a.access_key_id().expose(), "ak-alpha-333");
        assert_eq!(creds_a.secret_access_key().expose(), "sk-alpha-444");
        assert_eq!(creds_b.access_key_id().expose(), "ak-beta-777");
        assert_eq!(creds_b.secret_access_key().expose(), "sk-beta-888");

        // Explicit --env-file override replaces instance.env_file without mutating process env.
        let cli = crate::cli::parse_from([
            "ocd",
            "--config",
            cfg_a.to_str().unwrap(),
            "--env-file",
            env_b.to_str().unwrap(),
            "config",
            "check",
        ])
        .unwrap();
        let overridden = load_platform_config_with_env_from(
            cli.config.as_deref().unwrap(),
            cli.env_file.as_deref(),
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            overridden
                .env
                .get("OPEN_COMPUTE_DEPLOYER_TOKEN")
                .unwrap()
                .expose(),
            "dep-secret-beta-555"
        );
    }

    #[test]
    fn ambient_dotenv_files_in_config_dir_or_cwd_are_never_auto_discovered() {
        let dir = tempfile::tempdir().unwrap();
        write_private_env(
            &dir.path().join(".env"),
            b"OPEN_COMPUTE_DEPLOYER_TOKEN=should-never-load\n",
        );
        let cfg = write_minimal_config(dir.path(), "compute.toml", "");
        let loaded = load_platform_config_from(&cfg, dir.path()).unwrap();
        assert!(loaded.env.is_empty());
        assert!(loaded.env.source().is_none());
    }

    #[test]
    fn env_file_rejects_symlinks_permissive_modes_oversized_and_malformed_syntax() {
        let dir = tempfile::tempdir().unwrap();

        #[cfg(unix)]
        {
            let world_readable = dir.path().join("exposed.env");
            std::fs::write(&world_readable, b"TOKEN=secret-exposed-value\n").unwrap();
            std::fs::set_permissions(&world_readable, std::fs::Permissions::from_mode(0o644))
                .unwrap();
            let err = load_instance_env_file(&world_readable, dir.path()).unwrap_err();
            assert_eq!(err.code(), ErrorCode::SecretRefInvalid);
            assert!(!err.message().contains("secret-exposed-value"));

            let target = dir.path().join("real.env");
            write_private_env(&target, b"TOKEN=secret-target-value\n");
            let link = dir.path().join("link.env");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = load_instance_env_file(&link, dir.path()).unwrap_err();
            assert_eq!(err.code(), ErrorCode::SecretRefInvalid);
            assert!(!err.message().contains("secret-target-value"));
        }

        let big = dir.path().join("big.env");
        write_private_env(&big, &vec![b'A'; (MAX_ENV_FILE_BYTES + 1) as usize]);
        assert_eq!(
            load_instance_env_file(&big, dir.path()).unwrap_err().code(),
            ErrorCode::SecretRefInvalid
        );

        let malformed_cases: &[&[u8]] = &[
            b"NOT_A_PAIR_SECRET_VALUE\n",
            b"export SECRET_KEY=secret-val\n",
            b"lowercase_key=secret-val\n",
            b"1BAD_KEY=secret-val\n",
            b"BAD_KEY =secret-val\n",
            b"UNCLOSED_DOUBLE=\"secret-val\n",
            b"UNCLOSED_SINGLE='secret-val\n",
            b"TRAILING=\"secret-val\" extra\n",
            b"BAD_ESCAPE=\"secret\\qval\"\n",
            b"UNQUOTED_QUOTE=sec\"ret\n",
            b"DUP_KEY=first-secret\nDUP_KEY=second-secret\n",
            b"NUL_KEY=sec\0ret\n",
            b"\xff\xfe=invalid-utf8\n",
        ];
        for (idx, body) in malformed_cases.iter().enumerate() {
            let path = dir.path().join(format!("bad-{idx}.env"));
            write_private_env(&path, body);
            let err = load_instance_env_file(&path, dir.path()).unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::ConfigParseFailed,
                "case {idx} should fail with ConfigParseFailed"
            );
            assert!(!err.message().contains("secret"));
        }
    }

    #[test]
    fn env_file_secrets_are_scrubbed_by_operator_log_redactor() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("instance.env");
        write_private_env(
            &env_path,
            b"OPEN_COMPUTE_DEPLOYER_TOKEN=env-secret-canary-xyz987\nEXTRA_API_KEY=\"quoted-secret\\nline2\"\n",
        );
        let env = load_instance_env_file(&env_path, dir.path()).unwrap();
        assert_eq!(env.len(), 2);
        assert_eq!(
            env.get("EXTRA_API_KEY").unwrap().expose(),
            "quoted-secret\nline2"
        );

        let redactor = std::sync::Arc::new(std::sync::RwLock::new(Redactor::new()));
        env.register_with_redactor(&mut redactor.write().unwrap());

        let log_path = dir.path().join("ocd.log");
        let subscriber = crate::operator_log::build_operator_subscriber(
            &open_compute_core::LoggingConfig::default(),
            Some(&log_path),
            false,
            redactor,
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                leaked = "env-secret-canary-xyz987",
                "startup event with env-secret-canary-xyz987"
            );
        });

        let log_contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(!log_contents.contains("env-secret-canary-xyz987"));
        assert!(log_contents.contains("[REDACTED]"));
    }

    #[test]
    fn register_secret_with_lines_matches_lf_split_single_trailing_cr_and_4_byte_floor() {
        let mut lf = Redactor::new();
        register_secret_with_lines(&mut lf, "alpha\nbeta1");
        assert_eq!(lf.redact("alpha"), "[REDACTED]");
        assert_eq!(lf.redact("beta1"), "[REDACTED]");
        assert_eq!(lf.redact("alpha\nbeta1"), "[REDACTED]");

        let mut crlf = Redactor::new();
        register_secret_with_lines(&mut crlf, "sec01\r\nsec02\r\n");
        assert_eq!(crlf.redact("sec01"), "[REDACTED]");
        assert_eq!(crlf.redact("sec02"), "[REDACTED]");
        assert_eq!(crlf.redact("sec01\nsec02\n"), "[REDACTED]");
        assert_eq!(crlf.redact("sec01\r\nsec02\r\n"), "[REDACTED]");

        // Strip only a single trailing \r per line; preserve embedded/extra \r.
        let mut double_cr = Redactor::new();
        register_secret_with_lines(&mut double_cr, "line1\r\r\nline2");
        assert_eq!(double_cr.redact("line1\r"), "[REDACTED]");
        assert_eq!(double_cr.redact("line1"), "line1");
        assert_eq!(double_cr.redact("line2"), "[REDACTED]");

        let mut embedded_cr = Redactor::new();
        register_secret_with_lines(&mut embedded_cr, "ab\rcd\nefghi");
        assert_eq!(embedded_cr.redact("ab\rcd"), "[REDACTED]");
        assert_eq!(embedded_cr.redact("abcd"), "abcd");
        assert_eq!(embedded_cr.redact("efghi"), "[REDACTED]");

        let mut single_embedded = Redactor::new();
        register_secret_with_lines(&mut single_embedded, "xy\rzw");
        assert_eq!(single_embedded.redact("xy\rzw"), "[REDACTED]");
        assert_eq!(single_embedded.redact("xyzw"), "xyzw");

        // Enforce 4-byte floor for standalone multiline segments.
        let mut short_seg = Redactor::new();
        register_secret_with_lines(&mut short_seg, "abc\nabcd");
        assert_eq!(short_seg.redact("abc"), "abc");
        assert_eq!(short_seg.redact("abcd"), "[REDACTED]");
        assert_eq!(short_seg.redact("abc\nabcd"), "[REDACTED]");
    }
}
