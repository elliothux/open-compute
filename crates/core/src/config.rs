//! Strict P0.1 TOML configuration types and static validation.
//!
//! Parsing never reads `.env`, the current directory, `$HOME`, or secret
//! values. Secret references stay symbolic until a later crate resolves them.

use crate::InstanceName;
use crate::error::{ErrorCode, PlatformError};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

mod ai;
mod browser;
mod containers;
mod extensions;
mod external_ingress;
mod public_gateway;
mod scheduler;
pub use ai::{
    AiAuthConfig, AiBackendConfig, AiBackendProtocol, AiConfig, AiEmbeddingMetric,
    AiEmbeddingModelConfig, AiEmbeddingProfileConfig, AiGenerationCapability,
    AiGenerationModelConfig, AiRerankingModelConfig, AiSourceProviderConfig, AiTokenizer,
    AiTokenizerArtifactConfig, AiTokenizerConfig, AiVlmModelConfig, ResolvedEmbeddingModelContract,
    ResolvedTokenizerContract, ResolvedVlmModelContract,
};
pub use browser::{BrowserBackendConfig, BrowserConfig, validate_cdp_url};
pub use containers::{ContainersConfig, validate_container_socket};
pub use extensions::{
    LocalExtensionConfig, PrivateHttpGrant, PrivateHttpServiceConfig, validate_local_extension_name,
};
pub use external_ingress::{
    DaemonExternalIngressConfig, ExternalIngressConfig, ExternalOrigin, ExternalScheme,
    validate_external_hostname,
};
pub use public_gateway::{
    CaddyFileConfig, DaemonGatewayConfig, GatewayDnsRecord, GatewayDnsRecordKind,
    PublicDomainConfig, PublicGatewayConfig,
};
pub use scheduler::{SchedulerConfig, SchedulerPoolConfig, SchedulerPoolsConfig};

const DEFAULT_PUBLIC_BIND: &str = "127.0.0.1:8787";
#[cfg(not(windows))]
const DEFAULT_DATA_DIR: &str = "/var/lib/open-compute/instances/default/data";
#[cfg(not(windows))]
const DEFAULT_MASTER_KEY_FILE: &str =
    "/var/lib/open-compute/instances/default/data/keys/master.key";
#[cfg(windows)]
const DEFAULT_DATA_DIR: &str = r"C:\ProgramData\OpenCompute\instances\default\data";
#[cfg(windows)]
const DEFAULT_MASTER_KEY_FILE: &str =
    r"C:\ProgramData\OpenCompute\instances\default\data\keys\master.key";
const DEFAULT_S3_ENDPOINT: &str = "https://s3.example.com";
const DEFAULT_S3_REGION: &str = "auto";
const DEFAULT_S3_BUCKET: &str = "open-compute";
const DEFAULT_OBJECT_PREFIX: &str = "system/";
const DEFAULT_R2_OBJECT_PREFIX: &str = "tenant/r2/";
const DATA_LOCK_FILE_NAME: &str = "platform.lock";

/// Listener addresses owned once by the OCD daemon, not by an instance.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct DaemonServerConfig {
    /// Shared public Worker and control-plane listener.
    pub public_bind: String,
    /// Optional separate shared admin listener.
    pub admin_bind: Option<String>,
    /// The one admin credential for this OCD scope.
    pub admin_auth: SecretReference,
}

impl Default for DaemonServerConfig {
    fn default() -> Self {
        Self {
            public_bind: DEFAULT_PUBLIC_BIND.to_owned(),
            admin_bind: None,
            admin_auth: SecretReference {
                env: Some("OPEN_COMPUTE_ADMIN_TOKEN".to_owned()),
                file: None,
            },
        }
    }
}

impl DaemonServerConfig {
    /// Validate both shared listener addresses.
    pub fn validate(&self) -> Result<(), PlatformError> {
        let _ = self.public_addr()?;
        let _ = self.admin_addr()?;
        self.admin_auth.validate("server.admin_auth")?;
        Ok(())
    }

    /// Resolve a relative admin token file against the OCD directory.
    pub fn resolve_paths(&mut self, ocd_root: &Path) -> Result<(), PlatformError> {
        resolve_secret_path(ocd_root, &mut self.admin_auth)
    }

    /// Parsed public listener address.
    pub fn public_addr(&self) -> Result<SocketAddr, PlatformError> {
        parse_bind(&self.public_bind, "server.public_bind")
    }

    /// Parsed separate admin listener, when configured.
    pub fn admin_addr(&self) -> Result<Option<SocketAddr>, PlatformError> {
        self.admin_bind
            .as_deref()
            .filter(|bind| !bind.is_empty())
            .map(|bind| parse_bind(bind, "server.admin_bind"))
            .transpose()
    }
}

/// Top-level platform configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlatformConfig {
    /// Optional operator-facing name; never used as durable identity.
    #[serde(default)]
    pub instance: InstanceMetadataConfig,
    /// Instance-scoped operator and deployment credentials.
    #[serde(default)]
    pub auth: InstanceAuthConfig,
    /// Data directory, keys, and database bounds.
    #[serde(rename = "data")]
    pub data: DataConfig,
    /// Object storage authority.
    #[serde(rename = "storage")]
    pub object_storage: ObjectStorageConfig,
    /// Embedded workerd supervisor budgets.
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// Local artifact cache.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Workers Cache and Cache API authority limits.
    #[serde(default)]
    pub response_cache: ResponseCacheConfig,
    /// Native Images binding execution limits.
    #[serde(default)]
    pub images: ImagesConfig,
    /// Isolated document parser and Markdown Conversion limits.
    #[serde(default)]
    pub document_parser: DocumentParserConfig,
    /// Operator-owned model providers and immutable AI model catalog.
    #[serde(default)]
    pub ai: AiConfig,
    /// Optional instance-owned Browser Run backend and explicit limits.
    #[serde(default)]
    pub browser: Option<BrowserConfig>,
    /// Optional independently operated Container Broker and admission policy.
    #[serde(default)]
    pub containers: Option<ContainersConfig>,
    /// Bounded metrics export.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// Operator-facing structured logger level, format, and bounded rotation.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Workers Logs persistence, query, and realtime-tail capacity.
    #[serde(default)]
    pub observability: ObservabilityConfig,
    /// P1 platform-wide admission, resource-count, snapshot, and recovery limits.
    #[serde(default)]
    pub hardening: HardeningConfig,
    /// Worker ingress, deletion, and artifact retention policy.
    #[serde(default)]
    pub workers: WorkersConfig,
    /// Workers KV local database, connection, and stream limits.
    #[serde(default)]
    pub kv: KvConfig,
    /// Workers R2 object, staging, and concurrency limits.
    #[serde(default)]
    pub r2: R2Config,
    /// Workers D1 SQLite, result, and concurrency limits.
    #[serde(default)]
    pub d1: D1Config,
    /// Cloudflare Artifacts public origin and bounded Git capacity.
    #[serde(default)]
    pub artifacts: ArtifactsConfig,
    /// Queue producer backlog and request-admission limits.
    #[serde(default)]
    pub queues: QueuesConfig,
    /// Workflow sequential execution, leases, and local retained-state capacity.
    #[serde(default)]
    pub workflows: crate::WorkflowsConfig,
    /// Durable Object identity, dispatch, RPC, and local-disk policy.
    #[serde(default)]
    pub durable_objects: DurableObjectsConfig,
    /// Durable Object alarm scheduler policy.
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// Optional operator dashboard settings.
    #[serde(default)]
    pub dashboard: DashboardConfig,
    /// Optional public base domain assigned to this instance.
    #[serde(default)]
    pub public_gateway: Option<PublicDomainConfig>,
    /// Optional exact hostnames delegated to this instance for external proxy origins.
    #[serde(default)]
    pub external_ingress: Option<ExternalIngressConfig>,
    /// Statically configured local native extensions keyed by service name.
    #[serde(default)]
    pub extensions: std::collections::BTreeMap<String, LocalExtensionConfig>,
    /// Operator-owned private HTTP targets keyed by Service Binding name.
    #[serde(default)]
    pub private_services: std::collections::BTreeMap<String, PrivateHttpServiceConfig>,
}

fn platform_toml_error(source: &str) -> PlatformError {
    if let Ok(table) = toml::from_str::<toml::Table>(source) {
        if let Some(workers) = table.get("workers").and_then(toml::Value::as_table)
            && workers.contains_key("max_bundle_bytes")
        {
            return PlatformError::new(
                ErrorCode::ConfigParseFailed,
                "[workers] max_bundle_bytes was removed; delete it to use the official 64 MiB default or set workers.max_total_module_bytes (1..=67108864 bytes)",
            );
        }
        if let Some(durable_objects) = table.get("durable_objects").and_then(toml::Value::as_table)
        {
            let migration = match (
                durable_objects.contains_key("disk_stop_writes_percent"),
                durable_objects.contains_key("disk_high_watermark_percent"),
            ) {
                (true, true) => Some(
                    "[durable_objects] replace disk_stop_writes_percent with disk_stop_writes_free_bytes and disk_high_watermark_percent with disk_degraded_free_bytes in bytes",
                ),
                (true, false) => Some(
                    "[durable_objects] replace disk_stop_writes_percent with disk_stop_writes_free_bytes in bytes",
                ),
                (false, true) => Some(
                    "[durable_objects] replace disk_high_watermark_percent with disk_degraded_free_bytes in bytes",
                ),
                (false, false) => None,
            };
            if let Some(message) = migration {
                return PlatformError::new(ErrorCode::ConfigParseFailed, message);
            }
        }
    }
    PlatformError::new(ErrorCode::ConfigParseFailed, "invalid platform config TOML")
}

impl PlatformConfig {
    /// Deserialize the embedded default config template before replacing platform paths.
    ///
    /// External inputs must use [`Self::from_toml_str`] or [`Self::from_toml_str_at`].
    /// Callers must replace host paths and call [`Self::validate`] before using the result.
    pub fn parse_default_template_draft(toml: &str) -> Result<Self, PlatformError> {
        let mut config: Self = toml::from_str(toml).map_err(|_| platform_toml_error(toml))?;
        if let Some(gateway) = &mut config.public_gateway {
            gateway.normalize()?;
        }
        config.set_local_object_root();
        config.object_storage.normalize_implicit_env_defaults();
        Ok(config)
    }

    /// Parse TOML without resolving secrets or reading the environment.
    pub fn from_toml_str(toml: &str) -> Result<Self, PlatformError> {
        let mut config: Self = toml::from_str(toml).map_err(|_| platform_toml_error(toml))?;
        #[cfg(windows)]
        if data_master_key_file_omitted(toml) {
            config.data.master_key_file = config.data.path.join("keys").join("master.key");
        }
        if let Some(gateway) = &mut config.public_gateway {
            gateway.normalize()?;
        }
        config.set_local_object_root();
        config.object_storage.normalize_implicit_env_defaults();
        config.validate()?;
        Ok(config)
    }

    /// Parse TOML, resolve every host path against `config_base`, then validate.
    pub fn from_toml_str_at(toml: &str, config_base: &Path) -> Result<Self, PlatformError> {
        require_absolute(config_base, "config_base")?;
        let mut config: Self = toml::from_str(toml).map_err(|_| platform_toml_error(toml))?;
        if let Some(gateway) = &mut config.public_gateway {
            gateway.normalize()?;
        }
        #[cfg(windows)]
        let derive_master_key = data_master_key_file_omitted(toml);
        #[cfg(not(windows))]
        let derive_master_key = false;
        config.resolve_paths(config_base, derive_master_key)?;
        config.object_storage.normalize_implicit_env_defaults();
        config.validate()?;
        Ok(config)
    }

    /// Static validation. Does not touch the filesystem or environment.
    pub fn validate(&self) -> Result<(), PlatformError> {
        self.instance.validate()?;
        self.auth.validate()?;
        self.data.validate()?;
        self.object_storage.validate()?;
        if let Some(local) = self.object_storage.as_local() {
            validate_local_object_root(&self.data, local)?;
        }
        self.runtime.validate()?;
        self.cache.validate()?;
        self.response_cache.validate()?;
        self.images.validate()?;
        self.document_parser.validate()?;
        self.ai.validate()?;
        if let Some(browser) = &self.browser {
            browser.validate()?;
        }
        if let Some(containers) = &self.containers {
            containers.validate()?;
        }
        self.metrics.validate()?;
        self.logging.validate()?;
        self.observability.validate()?;
        self.hardening.validate()?;
        if self.hardening.emergency_reserve_bytes >= self.data.free_space_hard_bytes {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "hardening.emergency_reserve_bytes must be below the storage hard reserve",
            ));
        }
        self.workers.validate()?;
        self.kv.validate()?;
        self.r2.validate()?;
        self.d1.validate()?;
        self.artifacts.validate()?;
        self.queues.validate()?;
        self.workflows.validate()?;
        self.durable_objects.validate()?;
        self.scheduler.validate()?;
        self.dashboard.validate();
        if let Some(gateway) = &self.public_gateway {
            gateway.validate()?;
        }
        if let Some(external) = &self.external_ingress {
            external.validate()?;
            if let Some(gateway) = &self.public_gateway
                && external.hostnames.iter().any(|hostname| {
                    hostname == &gateway.base_domain
                        || hostname.ends_with(&format!(".{}", gateway.base_domain))
                })
            {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "external hostnames cannot use the managed public base domain",
                ));
            }
        }
        if self.extensions.len() > 64 {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "at most 64 local extensions may be configured",
            ));
        }
        for (name, extension) in &self.extensions {
            validate_local_extension_name(name)?;
            extension.validate()?;
        }
        for (name, service) in &self.private_services {
            validate_local_extension_name(name)?;
            if self.extensions.contains_key(name) {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "private Service target collides with a local extension",
                ));
            }
            service.validate()?;
        }
        Ok(())
    }

    fn resolve_paths(&mut self, base: &Path, derive_master_key: bool) -> Result<(), PlatformError> {
        if let Some(env_file) = &mut self.instance.env_file {
            reject_ambient_env_file_syntax(env_file)?;
            *env_file = resolve_host_path(base, env_file)?;
        }
        self.data.path = resolve_host_path(base, &self.data.path)?;
        if derive_master_key {
            self.data.master_key_file = self.data.path.join("keys").join("master.key");
        } else {
            self.data.master_key_file = resolve_host_path(base, &self.data.master_key_file)?;
        }
        resolve_secret_path(base, &mut self.auth.deployer_auth)?;
        resolve_secret_path(base, &mut self.auth.read_only_auth)?;
        self.object_storage.resolve_paths(base)?;
        self.set_local_object_root();
        self.ai.resolve_paths(base)?;
        if let Some(browser) = &mut self.browser {
            browser.resolve_paths(base)?;
        }
        for extension in self.extensions.values_mut() {
            extension.path = resolve_host_path(base, &extension.path)?;
        }
        for service in self.private_services.values_mut() {
            if let Some(secret) = &mut service.credential {
                resolve_secret_path(base, secret)?;
            }
        }
        Ok(())
    }

    fn set_local_object_root(&mut self) {
        if let ObjectStorageConfig::Local(local) = &mut self.object_storage {
            local.path = self.data.path.join("objects");
        }
    }

    /// Explicit local fixture used only by repository tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn local_test_config() -> Self {
        Self {
            instance: InstanceMetadataConfig::default(),
            auth: InstanceAuthConfig::default(),
            data: DataConfig::default(),
            object_storage: ObjectStorageConfig::Local(LocalObjectStorageConfig::default()),
            runtime: RuntimeConfig::default(),
            cache: CacheConfig::default(),
            response_cache: ResponseCacheConfig::default(),
            images: ImagesConfig::default(),
            document_parser: DocumentParserConfig::default(),
            ai: AiConfig::default(),
            browser: None,
            containers: None,
            metrics: MetricsConfig::default(),
            logging: LoggingConfig::default(),
            observability: ObservabilityConfig::default(),
            hardening: HardeningConfig::default(),
            workers: WorkersConfig::default(),
            kv: KvConfig::default(),
            r2: R2Config::default(),
            d1: D1Config::default(),
            artifacts: ArtifactsConfig::default(),
            queues: QueuesConfig::default(),
            workflows: crate::WorkflowsConfig::default(),
            durable_objects: DurableObjectsConfig::default(),
            scheduler: SchedulerConfig::default(),
            dashboard: DashboardConfig::default(),
            public_gateway: None,
            external_ingress: None,
            extensions: std::collections::BTreeMap::new(),
            private_services: std::collections::BTreeMap::new(),
        }
    }
}

/// Display metadata and explicit `.env` input for one instance; storage identity remains independent.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InstanceMetadataConfig {
    /// Optional mutable name for CLI selection.
    pub name: Option<InstanceName>,
    /// Optional explicit path to an instance `.env` file.
    ///
    /// Relative paths resolve against the configuration file directory; `ocd` never
    /// discovers `.env` files from the current working directory or `$HOME`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<PathBuf>,
}

impl InstanceMetadataConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        if let Some(env_file) = &self.env_file {
            reject_ambient_env_file_syntax(env_file)?;
            require_absolute(env_file, "instance.env_file")?;
        }
        Ok(())
    }
}

/// Minimum bytes allowed for [`LoggingConfig::max_file_bytes`].
pub const MIN_LOG_FILE_BYTES: u64 = 1024;
/// Default active operator log file size before atomic rotation (10 MiB).
pub const DEFAULT_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum bytes allowed for [`LoggingConfig::max_file_bytes`] (256 MiB).
pub const MAX_LOG_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Default count of rotated operator log backups retained on disk.
pub const DEFAULT_LOG_ROTATED_FILES: u32 = 5;
/// Maximum count of rotated operator log backups retained on disk.
pub const MAX_LOG_ROTATED_FILES: u32 = 50;

/// Operator log verbosity level.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    /// Unrecoverable errors and operator-actionable failures only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Standard operator lifecycle events (default).
    #[default]
    Info,
    /// Detailed diagnostic events.
    Debug,
    /// Verbose trace diagnostics.
    Trace,
}

impl LogLevel {
    /// Canonical lowercase level name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// Operator log wire encoding.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// Structured single-line JSON (default).
    #[default]
    Json,
    /// Compact human-readable plain text.
    Text,
}

/// Operator-facing logger contract: level, format, and bounded file rotation.
///
/// Operator logs record process, daemon, and instance lifecycle events only;
/// tenant request payloads and Worker console output belong to `[observability]`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct LoggingConfig {
    /// Minimum operator log severity emitted (`error`, `warn`, `info`, `debug`, `trace`).
    pub level: LogLevel,
    /// Structured output encoding (`json` or `text`).
    pub format: LogFormat,
    /// Maximum bytes written to active `ocd.log` before atomic rotation.
    pub max_file_bytes: u64,
    /// Maximum rotated backup files (`ocd.log.1`..`ocd.log.<N>`) retained on disk.
    pub max_rotated_files: u32,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
            format: LogFormat::Json,
            max_file_bytes: DEFAULT_LOG_FILE_BYTES,
            max_rotated_files: DEFAULT_LOG_ROTATED_FILES,
        }
    }
}

impl LoggingConfig {
    /// Validate operator logger bounds.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.max_file_bytes < MIN_LOG_FILE_BYTES || self.max_file_bytes > MAX_LOG_FILE_BYTES {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "logging.max_file_bytes must be between 1024 and 268435456 bytes",
            ));
        }
        if self.max_rotated_files > MAX_LOG_ROTATED_FILES {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "logging.max_rotated_files must be <= 50",
            ));
        }
        Ok(())
    }
}

/// P1 platform-wide limits that protect a single-node host.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct HardeningConfig {
    /// Maximum live Workers in this instance.
    pub max_workers: u32,
    /// Maximum live routes in this instance.
    pub max_routes: u32,
    /// Maximum retained versions owned by one Worker.
    pub max_versions_per_worker: u32,
    /// Maximum live resources of one product kind in this instance.
    pub max_resources_per_kind: u32,
    /// Bytes retained exclusively for delete, cleanup, and bounded diagnostics.
    pub emergency_reserve_bytes: u64,
    /// Maximum files accepted in one platform snapshot.
    pub max_snapshot_files: u32,
    /// Maximum bytes accepted for one snapshot file.
    pub max_snapshot_file_bytes: u64,
    /// Maximum aggregate bytes accepted in one snapshot.
    pub max_snapshot_total_bytes: u64,
    /// Maximum canonical manifest bytes accepted from object storage.
    pub max_snapshot_manifest_bytes: u64,
    /// Additional local headroom required while staging a snapshot or restore.
    pub snapshot_staging_margin_bytes: u64,
    /// Age before an owned incomplete snapshot prefix may be reclaimed.
    pub incomplete_snapshot_grace_ms: u64,
    /// Age after which the most recent committed snapshot degrades operator health.
    pub snapshot_stale_after_ms: u64,
    /// Maximum bytes written to one local support bundle.
    pub max_support_bundle_bytes: u64,
}

impl Default for HardeningConfig {
    fn default() -> Self {
        Self {
            max_workers: 1_000,
            max_routes: 10_000,
            max_versions_per_worker: 1_000,
            max_resources_per_kind: 1_000,
            emergency_reserve_bytes: 64 * 1024 * 1024,
            max_snapshot_files: 1_000_000,
            max_snapshot_file_bytes: 64 * 1024 * 1024 * 1024,
            max_snapshot_total_bytes: 1024 * 1024 * 1024 * 1024,
            max_snapshot_manifest_bytes: 8 * 1024 * 1024,
            snapshot_staging_margin_bytes: 64 * 1024 * 1024,
            incomplete_snapshot_grace_ms: 24 * 60 * 60 * 1_000,
            snapshot_stale_after_ms: 7 * 24 * 60 * 60 * 1_000,
            max_support_bundle_bytes: 32 * 1024 * 1024,
        }
    }
}

impl HardeningConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        if self.max_workers == 0
            || self.max_workers > 1_000_000
            || self.max_routes == 0
            || self.max_routes > 10_000_000
            || self.max_versions_per_worker == 0
            || self.max_versions_per_worker > 1_000_000
            || self.max_resources_per_kind == 0
            || self.max_resources_per_kind > 1_000_000
            || self.emergency_reserve_bytes == 0
            || self.max_snapshot_files == 0
            || self.max_snapshot_files > 10_000_000
            || self.max_snapshot_file_bytes == 0
            || self.max_snapshot_total_bytes < self.max_snapshot_file_bytes
            || self.max_snapshot_manifest_bytes == 0
            || self.max_snapshot_manifest_bytes > 64 * 1024 * 1024
            || self.snapshot_staging_margin_bytes == 0
            || self.incomplete_snapshot_grace_ms == 0
            || self.snapshot_stale_after_ms == 0
            || self.max_support_bundle_bytes == 0
        {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "P1 hardening policy is outside the platform bounds",
            ));
        }
        Ok(())
    }
}

/// Validate the operator-supplied `--config` bootstrap path before resolution.
pub fn validate_bootstrap_config_path(path: &Path) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "bootstrap --config path must not be empty",
        ));
    }
    Ok(())
}

/// Validate an operator-supplied `--env-file` path before resolution.
pub fn validate_bootstrap_env_file_path(path: &Path) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "explicit --env-file path must not be empty",
        ));
    }
    reject_ambient_env_file_syntax(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "explicit --env-file path must not use home-directory shorthands or NUL bytes",
        )
    })
}

fn reject_ambient_env_file_syntax(path: &Path) -> Result<(), PlatformError> {
    let invalid = || {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "instance.env_file must be an explicit path without home-directory shorthands",
        )
    };
    if path.as_os_str().is_empty() {
        return Err(invalid());
    }
    if let Some(raw) = path.to_str()
        && (raw.contains('\0')
            || raw == "~"
            || raw.starts_with("~/")
            || raw.starts_with("~\\")
            || raw.contains("$HOME")
            || raw.contains("${HOME}")
            || raw.to_ascii_uppercase().contains("%USERPROFILE%")
            || raw.to_ascii_uppercase().contains("%HOME%"))
    {
        return Err(invalid());
    }
    Ok(())
}

/// Operator dashboard settings.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct DashboardConfig {
    /// Whether the static dashboard is served at `/operator/`.
    pub enabled: bool,
}

impl DashboardConfig {
    fn validate(&self) {}
}

/// Authentication references owned by one instance.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct InstanceAuthConfig {
    /// Required Worker/resource deployment token reference.
    pub deployer_auth: SecretReference,
    /// Required read-only catalog and status token reference.
    pub read_only_auth: SecretReference,
}

impl Default for InstanceAuthConfig {
    fn default() -> Self {
        Self {
            deployer_auth: SecretReference {
                env: Some("OPEN_COMPUTE_DEPLOYER_TOKEN".to_string()),
                file: None,
            },
            read_only_auth: SecretReference {
                env: Some("OPEN_COMPUTE_READ_ONLY_TOKEN".to_string()),
                file: None,
            },
        }
    }
}

impl InstanceAuthConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        self.deployer_auth.validate("auth.deployer_auth")?;
        self.read_only_auth.validate("auth.read_only_auth")?;
        Ok(())
    }
}

/// Local platform data, key path, control database, and free-space settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DataConfig {
    /// Absolute data root.
    pub path: PathBuf,
    /// Absolute master key file path.
    #[serde(default = "default_master_key_file")]
    pub master_key_file: PathBuf,
    /// Optional env name that may also supply the master key.
    #[serde(default)]
    pub master_key_env: Option<String>,
    /// Control database `busy_timeout` in milliseconds.
    #[serde(default = "default_sqlite_busy_timeout_ms")]
    pub sqlite_busy_timeout_ms: u64,
    /// Soft free-space threshold in bytes; below this, status is degraded.
    #[serde(default = "default_free_space_soft_bytes")]
    pub free_space_soft_bytes: u64,
    /// Hard free-space threshold in bytes; below this, mutations are refused.
    #[serde(default = "default_free_space_hard_bytes")]
    pub free_space_hard_bytes: u64,
}

fn default_master_key_file() -> PathBuf {
    PathBuf::from(DEFAULT_MASTER_KEY_FILE)
}

const fn default_sqlite_busy_timeout_ms() -> u64 {
    5_000
}

const fn default_free_space_soft_bytes() -> u64 {
    1_073_741_824
}

const fn default_free_space_hard_bytes() -> u64 {
    268_435_456
}

impl Default for DataConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from(DEFAULT_DATA_DIR),
            master_key_file: default_master_key_file(),
            master_key_env: None,
            sqlite_busy_timeout_ms: default_sqlite_busy_timeout_ms(),
            free_space_soft_bytes: default_free_space_soft_bytes(),
            free_space_hard_bytes: default_free_space_hard_bytes(),
        }
    }
}

impl DataConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        require_absolute(&self.path, "data.path")?;
        require_absolute(&self.master_key_file, "data.master_key_file")?;
        if let Some(env) = &self.master_key_env {
            require_env_name(env, "data.master_key_env")?;
        }
        require_nonzero(self.sqlite_busy_timeout_ms, "data.sqlite_busy_timeout_ms")?;
        require_nonzero(self.free_space_soft_bytes, "data.free_space_soft_bytes")?;
        require_nonzero(self.free_space_hard_bytes, "data.free_space_hard_bytes")?;
        if self.free_space_hard_bytes > self.free_space_soft_bytes {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "data.free_space_hard_bytes must be <= data.free_space_soft_bytes",
            ));
        }
        Ok(())
    }

    /// Data-directory advisory lock path: `<data_dir>/platform.lock`.
    #[must_use]
    pub fn data_lock_path(&self) -> PathBuf {
        self.path.join(DATA_LOCK_FILE_NAME)
    }
}

mod object_storage;
mod product_limits;
mod runtime_products;

pub use object_storage::*;
pub use product_limits::*;
pub use runtime_products::*;

/// Env and/or absolute-file secret reference. Values are not loaded here.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SecretReference {
    /// Environment variable name.
    #[serde(default)]
    pub env: Option<String>,
    /// Absolute file path.
    #[serde(default)]
    pub file: Option<PathBuf>,
}

impl SecretReference {
    pub(super) fn validate(&self, field: &'static str) -> Result<(), PlatformError> {
        validate_secret_pair(self.env.as_deref(), self.file.as_deref(), field)
    }
}

fn resolve_secret_path(base: &Path, secret: &mut SecretReference) -> Result<(), PlatformError> {
    resolve_optional_path(base, &mut secret.file)
}

fn resolve_optional_path(base: &Path, path: &mut Option<PathBuf>) -> Result<(), PlatformError> {
    if let Some(value) = path {
        *value = resolve_host_path(base, value)?;
    }
    Ok(())
}

fn resolve_host_path(base: &Path, configured: &Path) -> Result<PathBuf, PlatformError> {
    if configured.as_os_str().is_empty() || !base.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured filesystem path is invalid",
        ));
    }
    #[cfg(windows)]
    {
        validate_windows_path(base, false)?;
        validate_windows_path(configured, true)?;
    }
    let candidate = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        base.join(configured)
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
                        ErrorCode::PathInvalid,
                        "configured filesystem path escapes the filesystem root",
                    ));
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    if !normalized.is_absolute() || normalized.as_os_str().is_empty() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured filesystem path did not resolve to an absolute path",
        ));
    }
    #[cfg(windows)]
    validate_windows_path(&normalized, false)?;
    Ok(normalized)
}

#[cfg(windows)]
fn data_master_key_file_omitted(source: &str) -> bool {
    toml::from_str::<toml::Table>(source)
        .ok()
        .is_some_and(|table| {
            table
                .get("data")
                .and_then(toml::Value::as_table)
                .is_some_and(|data| !data.contains_key("master_key_file"))
        })
}

#[cfg(windows)]
fn validate_windows_path(path: &Path, allow_relative: bool) -> Result<(), PlatformError> {
    let invalid = || {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "configured filesystem path is invalid",
        )
    };
    let Some(raw) = path.to_str() else {
        return Err(invalid());
    };
    if raw.is_empty() || raw.contains('\0') {
        return Err(invalid());
    }
    if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") || has_percent_env_ref(raw) {
        return Err(invalid());
    }
    let bytes = raw.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let rest = if has_drive_prefix {
        // Reject drive-relative paths (`C:foo`) and alternate data streams after the drive prefix.
        if bytes.len() < 3 || !matches!(bytes[2], b'\\' | b'/') {
            return Err(invalid());
        }
        &raw[3..]
    } else {
        // Reject root-relative (`\foo`, `/foo`), device namespaces (`\\.\`, `\\?\`), UNC paths,
        // and any colon (alternate data streams or invalid drive syntax).
        if matches!(bytes[0], b'\\' | b'/') || raw.contains(':') || !allow_relative {
            return Err(invalid());
        }
        raw
    };
    if rest.contains(':') {
        return Err(invalid());
    }
    for component in path.components() {
        if let Component::Prefix(prefix) = component
            && !matches!(prefix.kind(), std::path::Prefix::Disk(letter) if letter.is_ascii_alphabetic())
        {
            return Err(invalid());
        }
    }
    for segment in rest.split(['\\', '/']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        if segment.ends_with(['.', ' '])
            || segment
                .chars()
                .any(|ch| ch.is_ascii_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_name(segment)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn has_percent_env_ref(raw: &str) -> bool {
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            return false;
        };
        let name = &after_start[..end];
        if !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return true;
        }
        rest = &after_start[end..];
    }
    false
}

#[cfg(windows)]
fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ');
    let bytes = stem.as_bytes();
    match bytes.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(bytes[3], b'1'..=b'9')
        }
        _ => false,
    }
}

fn validate_secret_pair(
    env: Option<&str>,
    file: Option<&Path>,
    field: &'static str,
) -> Result<(), PlatformError> {
    match (env, file) {
        (None, None) => Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "secret reference requires env, file, or both",
        )),
        (Some(name), None) => require_env_name(name, field),
        (None, Some(path)) => require_absolute(path, field),
        (Some(name), Some(path)) => {
            require_env_name(name, field)?;
            require_absolute(path, field)
        }
    }
}

fn require_env_name(name: &str, _field: &'static str) -> Result<(), PlatformError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        || name.starts_with(|c: char| c.is_ascii_digit())
    {
        return Err(PlatformError::new(
            ErrorCode::SecretRefInvalid,
            "secret env name is invalid",
        ));
    }
    Ok(())
}

fn require_absolute(path: &Path, _field: &'static str) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured path must be non-empty",
        ));
    }
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured path must be an absolute path",
        ));
    }
    if has_parent_dir(path) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "configured path must not contain '..'",
        ));
    }
    #[cfg(windows)]
    validate_windows_path(path, false)?;
    Ok(())
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn require_nonzero(value: u64, _field: &'static str) -> Result<(), PlatformError> {
    if value == 0 {
        return Err(PlatformError::new(
            ErrorCode::LimitInvalid,
            "configured limit must be greater than zero",
        ));
    }
    Ok(())
}

fn parse_bind(value: &str, _field: &'static str) -> Result<SocketAddr, PlatformError> {
    value.parse::<SocketAddr>().map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "bind address is not a valid socket address",
        )
    })
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
