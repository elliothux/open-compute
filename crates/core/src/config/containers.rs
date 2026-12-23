//! Operator-owned Container provider configuration.

use crate::{ErrorCode, PlatformError, containers::ContainerResources};
use serde::{Deserialize, Serialize};
#[cfg(not(windows))]
use std::path::Component;
use std::path::{Path, PathBuf};

#[cfg(windows)]
const WINDOWS_BROKER_PIPE_PREFIX: &str = r"\\.\pipe\open-compute-broker-";
#[cfg(windows)]
const WINDOWS_PIPE_MAX_CHARS: usize = 256;

/// Instance admission limits and the independently operated Broker endpoint.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContainersConfig {
    /// Absolute private Unix socket path or Windows Broker named pipe; never a Docker engine endpoint.
    pub broker_socket: PathBuf,
    /// Expected digest of the qualified, secret-free provider contract.
    pub provider_contract_sha256: String,
    /// Maximum live reservations, including uncertain and stopping leases.
    pub max_instances: u32,
    /// Maximum retained snapshots, including pending captures and incomplete retirement.
    pub max_snapshots: u32,
    /// Maximum retained or reserved snapshot artifact bytes.
    pub max_snapshot_bytes: u64,
    /// Ceiling applied to each admitted application target.
    pub resources: ContainerResources,
}

impl ContainersConfig {
    /// Validate syntax and bounds without touching the provider or filesystem.
    pub fn validate(&self) -> Result<(), PlatformError> {
        validate_container_socket(&self.broker_socket)?;
        if !valid_digest(&self.provider_contract_sha256)
            || !(1..=1_024).contains(&self.max_instances)
            || !(1..=100_000).contains(&self.max_snapshots)
            || !(1..=i64::MAX as u64).contains(&self.max_snapshot_bytes)
        {
            return Err(invalid());
        }
        self.resources.validate(self.resources)
    }
}

/// Reject relative, ambiguous, or overlong Unix socket paths before bind/connect.
#[cfg(not(windows))]
pub fn validate_container_socket(path: &Path) -> Result<(), PlatformError> {
    if !path.is_absolute()
        || path.as_os_str().as_encoded_bytes().len() > 103
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path.file_name().is_none()
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(invalid());
    }
    Ok(())
}

/// Accept only explicit local Windows Broker named pipes (`\\.\pipe\open-compute-broker-<slug>`).
#[cfg(windows)]
pub fn validate_container_socket(path: &Path) -> Result<(), PlatformError> {
    let Some(raw) = path.to_str() else {
        return Err(invalid());
    };
    if raw.chars().count() > WINDOWS_PIPE_MAX_CHARS
        || raw.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid());
    }
    let prefix_len = WINDOWS_BROKER_PIPE_PREFIX.len();
    if raw.len() <= prefix_len || !raw.is_char_boundary(prefix_len) {
        return Err(invalid());
    }
    if !raw[..prefix_len].eq_ignore_ascii_case(WINDOWS_BROKER_PIPE_PREFIX) {
        return Err(invalid());
    }
    let slug = &raw[prefix_len..];
    let bytes = slug.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(invalid());
    }
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "invalid Container provider configuration",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    const TEST_BROKER_SOCKET: &str = "/tmp/container-broker.sock";
    #[cfg(windows)]
    const TEST_BROKER_SOCKET: &str = r"\\.\pipe\open-compute-broker-prod";

    #[test]
    fn container_config_rejects_untrusted_endpoint_and_unbounded_policy() {
        let valid = ContainersConfig {
            broker_socket: PathBuf::from(TEST_BROKER_SOCKET),
            provider_contract_sha256: "a".repeat(64),
            max_instances: 4,
            max_snapshots: 32,
            max_snapshot_bytes: 8 << 30,
            resources: ContainerResources {
                cpu_nanos: 62_500_000,
                memory_bytes: 256 << 20,
                disk_bytes: 2_000_000_000,
                pids: 128,
                open_files: 1_024,
            },
        };
        valid.validate().unwrap();
        #[cfg(not(windows))]
        for path in [
            "relative.sock".to_owned(),
            "/tmp/../socket".to_owned(),
            format!("/{}", "x".repeat(103)),
            "/".to_owned(),
            "/tmp/a\0b".to_owned(),
        ] {
            assert!(validate_container_socket(Path::new(&path)).is_err());
        }
        #[cfg(windows)]
        {
            assert!(
                validate_container_socket(Path::new(r"\\.\PIPE\OPEN-COMPUTE-BROKER-Prod_1-a"))
                    .is_ok()
            );
            let max_len = format!(
                "{WINDOWS_BROKER_PIPE_PREFIX}{}",
                "a".repeat(WINDOWS_PIPE_MAX_CHARS - WINDOWS_BROKER_PIPE_PREFIX.len())
            );
            assert_eq!(max_len.chars().count(), WINDOWS_PIPE_MAX_CHARS);
            assert!(validate_container_socket(Path::new(&max_len)).is_ok());

            let over_len = format!("{max_len}a");
            for path in [
                "relative.sock".to_owned(),
                r"\\host\pipe\open-compute-broker-prod".to_owned(),
                r"\\.\pipe\other".to_owned(),
                r"\\.\pipe\docker_engine".to_owned(),
                WINDOWS_BROKER_PIPE_PREFIX.to_owned(),
                r"\\.\pipe\open-compute-broker-a\b".to_owned(),
                r"\\.\pipe\open-compute-broker-a/b".to_owned(),
                r"\\.\pipe\open-compute-broker-.".to_owned(),
                r"\\.\pipe\open-compute-broker-..".to_owned(),
                r"\\.\pipe\open-compute-broker--bad".to_owned(),
                r"\\.\pipe\open-compute-broker-_bad".to_owned(),
                "//./pipe/open-compute-broker-prod".to_owned(),
                r"\\.\pipe\open-compute-broker-生产".to_owned(),
                format!("{WINDOWS_BROKER_PIPE_PREFIX}prod\0"),
                format!("{WINDOWS_BROKER_PIPE_PREFIX}prod\n"),
                over_len,
            ] {
                assert!(
                    validate_container_socket(Path::new(&path)).is_err(),
                    "expected rejection for {path:?}"
                );
            }
        }
        for maximum in [0, 1_025] {
            let mut config = valid.clone();
            config.max_instances = maximum;
            assert!(config.validate().is_err());
        }
        for maximum in [0, 100_001] {
            let mut config = valid.clone();
            config.max_snapshots = maximum;
            assert!(config.validate().is_err());
        }
        for maximum in [0, u64::MAX] {
            let mut config = valid.clone();
            config.max_snapshot_bytes = maximum;
            assert!(config.validate().is_err());
        }
        for digest in ["A".repeat(64), "a".repeat(63)] {
            let mut config = valid.clone();
            config.provider_contract_sha256 = digest;
            assert!(config.validate().is_err());
        }
        let mut config = valid.clone();
        config.resources.pids = 0;
        assert!(config.validate().is_err());
        let mut value = serde_json::to_value(valid).unwrap();
        value["docker_socket"] = "ignored".into();
        assert!(serde_json::from_value::<ContainersConfig>(value).is_err());
    }
}
