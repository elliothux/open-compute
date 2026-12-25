//! Secure absolute-path config load with no-follow semantics.

use crate::ai_tokenizer::AiTokenizerRegistry;
use open_compute_core::config::validate_bootstrap_config_path;
use open_compute_core::{DaemonGatewayConfig, ErrorCode, PlatformConfig, PlatformError};
#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Conservative TOML size bound.
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_CADDY_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CADDY_INPUT_BYTES: u64 = 4 * MAX_CADDY_FILE_BYTES;

/// Config loaded from an exact path. Secrets are not resolved.
#[derive(Clone, Debug)]
pub struct LoadedConfig {
    /// Canonical absolute path of the exact opened configuration file.
    pub path: PathBuf,
    /// Parsed and statically validated configuration.
    pub config: PlatformConfig,
}

/// Open `path` without following links, require a regular UTF-8 file, parse strictly.
pub fn load_platform_config(path: &Path) -> Result<LoadedConfig, PlatformError> {
    validate_bootstrap_config_path(path)?;
    let startup_cwd = std::env::current_dir().map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "startup working directory is unavailable",
        )
    })?;
    load_platform_config_from(path, &startup_cwd)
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
    validate_bootstrap_config_path(path)?;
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
    Ok(LoadedConfig {
        path: opened_path,
        config,
    })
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
}
