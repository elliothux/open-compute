//! Private provider handshake and immutable lease registration.

use open_compute_core::{
    ErrorCode, PlatformError, config::validate_container_socket, containers::ContainerResources,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SnapshotCaptureRequest {
    pub(super) start_identity: String,
    pub(super) max_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) directory: Option<open_compute_core::containers::ContainerDirectoryPath>,
}

/// Independently operated Broker settings; ordinary daemon startup never launches it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerConfig {
    /// Private mode-0600 endpoint shared with the daemon and workerd.
    pub socket: PathBuf,
    /// Operator-installed Docker socket, exposed only to this process.
    pub engine_socket: PathBuf,
    /// Unix user permitted to connect to the Broker.
    #[cfg(unix)]
    pub peer_uid: u32,
    /// Windows user SID permitted to connect to the Broker.
    #[cfg(windows)]
    pub peer_sid: String,
    /// Fixed, pre-materialized egress interceptor image configuration digest.
    pub sidecar_image: Option<String>,
    /// Pre-materialized local volume containing the immutable exec helper.
    pub exec_helper_volume: String,
    /// SHA-256 of the helper bytes in both the fixed sidecar image and helper volume.
    pub exec_helper_sha256: String,
    /// Pre-materialized Linux image containing `/bin/sh` and `dd`, used for resource qualification.
    pub qualification_image: String,
    /// Maximum retained lease identities, including uncertain operations and fenced tombstones.
    pub max_leases: u32,
    /// Provider-wide live reservation limit, independent of retained tombstones.
    pub max_instances: u32,
    /// Maximum simultaneous HTTP requests, including streaming exec sessions.
    pub max_requests: u32,
    /// Host Docker published-port address reachable from the shared Broker/workerd namespace.
    pub relay_host: std::net::IpAddr,
    /// Private operator-owned directory for bounded, unnamed import spools.
    pub spool_dir: PathBuf,
    /// Private persistent directory for exclusive ownership and uncertain-write fences.
    pub state_dir: PathBuf,
    /// Maximum materialization archive bytes, including decompressed layer transport.
    pub max_image_bytes: u64,
    /// Maximum total bytes in either direction of one exec stream.
    pub max_stream_bytes: u64,
    /// Application resource ceiling.
    pub resources: ContainerResources,
}

impl BrokerConfig {
    /// Reject unsafe endpoints and unbounded operator policy before engine I/O.
    pub fn validate(&self) -> Result<(), PlatformError> {
        validate_container_socket(&self.socket)?;
        #[cfg(unix)]
        validate_container_socket(&self.engine_socket)?;
        #[cfg(windows)]
        validate_windows_engine_pipe_and_peer(&self.socket, &self.engine_socket, &self.peer_sid)?;
        if self.socket == self.engine_socket
            || self
                .sidecar_image
                .as_deref()
                .is_some_and(|image| !image_id(image))
            || !image_id(&self.qualification_image)
            || !super::helper::volume_name(&self.exec_helper_volume)
            || !opaque(&self.exec_helper_sha256)
            || !(1..=100_000).contains(&self.max_leases)
            || !(1..=1_024).contains(&self.max_instances)
            || self.max_instances > self.max_leases
            || !(1..=1_024).contains(&self.max_requests)
            || !self.spool_dir.is_absolute()
            || !self.state_dir.is_absolute()
            || self.max_image_bytes == 0
            || self.max_image_bytes > 1 << 40
            || self.max_stream_bytes == 0
            || self.max_stream_bytes > 1 << 40
            || self.resources.pids > i32::MAX as u32
        {
            return Err(invalid());
        }
        self.relay_capacity()?;
        self.resources.validate(self.resources)
    }

    pub(super) fn relay_capacity(&self) -> Result<usize, PlatformError> {
        // Profile v2 maintains sixteen idle reverse callback channels per live lease.
        usize::try_from(self.max_instances)
            .ok()
            .and_then(|instances| instances.checked_mul(16))
            .and_then(|idle| {
                usize::try_from(self.max_requests)
                    .ok()
                    .and_then(|active| idle.checked_add(active))
            })
            .ok_or_else(invalid)
    }
}

/// Secret-free result of active provider qualification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderContract {
    /// Version of the private schema and framing contract.
    pub version: u32,
    /// Engine product; no host endpoint or credential is included.
    pub runtime: String,
    /// Exact engine version inspected at qualification.
    pub engine_version: String,
    /// Docker architecture, normalized to OCI `amd64` or `arm64`.
    pub architecture: String,
    /// Inspected isolation implementation.
    pub isolation: String,
    /// Whether CPU, memory, disk, PID and file limits passed active checks.
    pub qualified: bool,
    /// Whether pause/export/unpause, process continuity and volatile `/run` exclusion passed.
    pub snapshots: bool,
    /// Immutable interceptor image configuration digest.
    pub sidecar_image: Option<String>,
    /// Immutable exec helper bytes verified against the fixed sidecar image and mounted volume.
    pub exec_helper_sha256: String,
    /// Qualified per-application upper bounds.
    pub resources: ContainerResources,
    /// Provider-wide admission ceiling, including unknown owned identities.
    pub max_instances: u32,
    /// Maximum offline materialization archive bytes.
    pub max_image_bytes: u64,
    /// Maximum bidirectional bytes per exec stream.
    pub max_stream_bytes: u64,
}

impl ProviderContract {
    /// Current required lease schema, including trusted scheduling policy.
    pub const VERSION: u32 = 4;

    /// Digest the canonical contract bytes without private host topology.
    pub fn sha256(&self) -> Result<String, PlatformError> {
        let bytes = serde_json::to_vec(self).map_err(|_| invalid())?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }
}

/// Exact bounded tar selected by the daemon's retained directory-backup authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrokerDirectoryArchive {
    /// Digest of the original uncompressed directory tar, not its OCI transport.
    pub sha256: String,
    /// Exact uncompressed tar bytes, including headers and padding.
    pub bytes: u64,
}

/// Immutable destination and optional backup for one execution-owned directory clone.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrokerDirectoryRestore {
    /// Canonical absolute destination inside the Container.
    pub mount_point: open_compute_core::containers::ContainerDirectoryPath,
    /// Verified directory archive, or none for a new empty directory.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub archive: Option<BrokerDirectoryArchive>,
}

impl BrokerDirectoryRestore {
    pub(crate) fn validate_mount_point(
        path: &open_compute_core::containers::ContainerDirectoryPath,
    ) -> Result<(), PlatformError> {
        let path = path.as_str();
        if path == "/"
            || path == super::helper::DIRECTORY
            || path
                .strip_prefix(super::helper::DIRECTORY)
                .is_some_and(|tail| tail.starts_with('/'))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Ocd-authorized immutable execution policy, registered before native create/start.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrokerLease {
    /// Frozen directory clones; native create JSON cannot alter their destinations or inputs.
    pub directory_snapshots: Vec<BrokerDirectoryRestore>,
    /// Opaque, non-reusable engine key from persisted authority.
    pub lease_key: String,
    /// Stable object owner hashed from the persisted instance, namespace and object identity.
    pub owner_key: String,
    /// Immutable startup options decrypted and validated by the daemon authority.
    pub startup: super::startup::BrokerStartOptions,
    /// Persisted application policy; native requests cannot select process capabilities.
    pub scheduling_policy: open_compute_storage::containers::ContainerSchedulingPolicy,
    /// Registered nonce authenticated in engine labels; process identity is observed separately.
    pub start_identity: String,
    /// Immutable OCI manifest identity.
    pub manifest_sha256: String,
    /// Verified Docker image configuration ID; tags and registries are prohibited.
    pub image: String,
    /// Ordered rootfs diff IDs verified against the admitted image graph.
    pub diff_ids: Vec<String>,
    /// Digest of the provider contract admitted into the application target.
    pub provider_contract_sha256: String,
    /// Effective limits injected by the Broker, independent of native request JSON.
    pub resources: ContainerResources,
    /// Owning application identity from the persisted namespace authority.
    pub application_id: open_compute_core::ResourceId,
    /// Current application capacity ceiling, checked again at Broker admission.
    pub max_instances: u32,
    /// Whether bounded rotating app container stdout/stderr log collection is enabled.
    #[serde(default)]
    pub observability_logs: bool,
}

/// Demultiplexed Docker container log stream channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrokerLogStream {
    /// Application main-process standard output (Docker stream type 1).
    Stdout,
    /// Application main-process standard error (Docker stream type 2).
    Stderr,
}

impl BrokerLogStream {
    /// Stable lowercase stream name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// One demultiplexed line from an application container's main-process stdout/stderr.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrokerContainerLogEntry {
    /// Multiplexed source stream (`stdout` or `stderr`).
    pub stream: BrokerLogStream,
    /// Parsed RFC 3339 Docker timestamp in Unix milliseconds, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    /// Sub-millisecond nanoseconds (`0..1_000_000`) for exact watermark deduplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_sub_ms_ns: Option<u32>,
    /// Raw decoded log line without trailing newline.
    pub message: String,
    /// Whether this line was truncated at the Broker per-line byte bound.
    pub truncated: bool,
}

/// Bounded response returned by the private Broker container logs endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrokerContainerLogs {
    /// Ordered demultiplexed stdout/stderr lines.
    pub entries: Vec<BrokerContainerLogEntry>,
    /// Whether output was truncated by byte, line, or per-line bounds.
    pub truncated: bool,
}

/// Bounded query parameters for reading an application container's logs from the Broker.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrokerLogsQuery {
    /// Optional Unix timestamp in seconds (`>= 0`) to fetch logs since.
    pub since: Option<i64>,
    /// Optional nanosecond fraction (`0..=999_999_999`) paired with `since`.
    pub since_ns: Option<u32>,
    /// Optional maximum trailing lines (`1..=1024`).
    pub tail: Option<u32>,
    /// Optional raw response byte cap (`1..=524288`).
    pub max_bytes: Option<usize>,
    /// Optional decoded line cap (`1..=1024`).
    pub max_lines: Option<usize>,
}

impl BrokerLogsQuery {
    /// Validate bounded query limits before Broker or engine I/O.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.since.is_some_and(|value| value < 0)
            || self
                .since_ns
                .is_some_and(|value| value >= 1_000_000_000 || self.since.is_none())
            || self
                .tail
                .is_some_and(|value| value == 0 || value as usize > super::logs::MAX_LOG_LINES)
            || self
                .max_bytes
                .is_some_and(|value| value == 0 || value > super::logs::MAX_LOG_BYTES)
            || self
                .max_lines
                .is_some_and(|value| value == 0 || value > super::logs::MAX_LOG_LINES)
        {
            return Err(invalid());
        }
        Ok(())
    }
}

impl BrokerLease {
    /// Bind a registration to a qualified contract and its exact resource limits.
    pub fn validate(&self, contract: &ProviderContract) -> Result<(), PlatformError> {
        if contract.version != ProviderContract::VERSION
            || !contract.qualified
            || !opaque(&contract.exec_helper_sha256)
            || !opaque(&self.lease_key)
            || !opaque(&self.owner_key)
            || !opaque(&self.start_identity)
            || !opaque(&self.manifest_sha256)
            || !image_id(&self.image)
            || self.diff_ids.len() > 128
            || self.diff_ids.iter().any(|id| !image_id(id))
            || self.provider_contract_sha256 != contract.sha256()?
            || self.max_instances == 0
            || self.max_instances > contract.max_instances
        {
            return Err(invalid());
        }
        let mut paths = std::collections::BTreeSet::new();
        let mut archive_bytes = 0_u64;
        for directory in &self.directory_snapshots {
            let path = directory.mount_point.as_str();
            BrokerDirectoryRestore::validate_mount_point(&directory.mount_point)?;
            if !paths.insert(path) {
                return Err(invalid());
            }
            if let Some(archive) = &directory.archive {
                if !opaque(&archive.sha256) || archive.bytes == 0 {
                    return Err(invalid());
                }
                archive_bytes = archive_bytes
                    .checked_add(archive.bytes)
                    .filter(|bytes| *bytes <= contract.max_image_bytes)
                    .ok_or_else(invalid)?;
            }
        }
        self.startup.validate()?;
        self.resources.validate(contract.resources)
    }
}

/// Closed image proof supplied by the daemon's verified immutable image authority.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ImageProof {
    pub image: String,
    pub diff_ids: Vec<String>,
}

impl ImageProof {
    pub(super) fn validate(&self) -> Result<(), PlatformError> {
        if !image_id(&self.image)
            || self.diff_ids.len() > 128
            || self.diff_ids.iter().any(|id| !image_id(id))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Actual engine size of an image whose immutable configuration and ordered rootfs were verified.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImageSize {
    pub size: u64,
}

/// Verified provider observation; absence alone never proves cleanup or terminal state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderLeaseObservation {
    /// Frozen directory volumes are prepared; this is not a process admission grant.
    pub directories_prepared: bool,
    /// Hash of the verified Docker ID and process start timestamp, empty before observation.
    pub start_identity: String,
    /// Verified engine configuration image digest.
    pub image: String,
    /// Admitted immutable OCI graph identity.
    pub manifest_sha256: String,
    /// Matched provider contract.
    pub provider_contract_sha256: String,
    /// Positive observation of the same main process running.
    pub running: bool,
    /// Main process termination proved by the explicit termination protocol.
    pub terminated: bool,
    /// Both application and proxy removals positively confirmed.
    pub cleanup_complete: bool,
    /// Non-reusable lease tombstone prevents subsequent mutations.
    pub late_operations_fenced: bool,
}

pub(super) fn opaque(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn image_id(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(opaque)
}

pub(super) fn invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "Container provider contract rejected",
    )
}

#[cfg(windows)]
pub(super) fn validate_windows_engine_pipe(path: &std::path::Path) -> Result<(), PlatformError> {
    let raw = path.to_str().ok_or_else(invalid)?;
    open_compute_host::validate_pipe_name(raw).map_err(|_| invalid())?;
    if raw
        .to_ascii_lowercase()
        .starts_with(r"\\.\pipe\open-compute-broker-")
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn is_valid_windows_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 184
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(windows)]
fn validate_windows_engine_pipe_and_peer(
    broker_socket: &std::path::Path,
    engine_socket: &std::path::Path,
    peer_sid: &str,
) -> Result<(), PlatformError> {
    validate_windows_engine_pipe(engine_socket)?;
    let broker_raw = broker_socket.to_str().ok_or_else(invalid)?;
    let engine_raw = engine_socket.to_str().ok_or_else(invalid)?;
    if broker_raw.eq_ignore_ascii_case(engine_raw) || !is_valid_windows_sid(peer_sid) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn process_identity(
    value: &serde_json::Value,
) -> Result<(String, String), PlatformError> {
    Ok((
        value
            .get("Id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| opaque(id))
            .ok_or_else(invalid)?
            .to_owned(),
        value
            .pointer("/State/StartedAt")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 64)
            .ok_or_else(invalid)?
            .to_owned(),
    ))
}

pub(super) fn process_start_identity(key: &str, identity: &(String, String)) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"dev.open-compute.container.process.v1\0");
    hasher.update(key.as_bytes());
    hasher.update(identity.0.as_bytes());
    hasher.update(identity.1.as_bytes());
    hex::encode(hasher.finalize())
}
