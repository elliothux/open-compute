//! Explicit `ocd.toml` instance registration.

use open_compute_core::{
    DaemonExternalIngressConfig, DaemonGatewayConfig, DaemonServerConfig, ErrorCode, InstanceId,
    InstanceSelector, LoggingConfig, ObjectStorageConfig, PlatformError,
};
use open_compute_storage::fs::ensure_dir_secure;
use open_compute_storage::inspect::{inspect_control_db, inspect_external_hostnames};
use serde::{Deserialize, Serialize};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

/// System-scoped OCD directory.
#[cfg(unix)]
pub const SYSTEM_REGISTRY_ROOT: &str = "/var/lib/open-compute";
const MANIFEST_NAME: &str = "ocd.toml";
const INSTANCES_DIR_NAME: &str = "instances";
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
mod manifest;
mod online;
mod restore;
mod user_home;
use manifest::{read_manifest, write_manifest};
pub(crate) use user_home::user_home_for_uid;

/// Whether one OCD daemon is managed as a system or user service.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceScope {
    /// systemd system unit / launch daemon.
    System,
    /// systemd user unit / launch agent.
    User,
}

impl ServiceScope {
    /// Stable token used in service identifiers.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

/// Non-secret object authority resolved from the current instance config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegisteredObjectAuthority {
    /// Local object bytes at `data.path/objects`.
    Local,
    /// External S3 authority, which purge always retains.
    S3 {
        /// Configured endpoint without credentials.
        endpoint: String,
        /// Configured bucket name.
        bucket: String,
        /// Internal platform key prefix.
        prefix: String,
        /// Tenant R2 key prefix.
        r2_prefix: String,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum RegisteredEntryInspection {
    Healthy(InstanceRecord),
    MissingData {
        config_path: PathBuf,
        name: Option<String>,
        data_path: PathBuf,
    },
    Invalid {
        config_path: PathBuf,
        error: PlatformError,
    },
}

/// One validated registered instance.
///
/// Only `config` and `autostart` are persisted. Every other field is a
/// current, derived view used by existing operator workflows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceRecord {
    /// Instance identity read from `control.sqlite`.
    pub instance_id: String,
    /// Optional mutable operator-facing name from `compute.toml`.
    pub name: Option<String>,
    /// Canonical absolute configuration path.
    pub canonical_config_path: String,
    /// Exact absolute data directory resolved from `[data].path`.
    pub data_path: String,
    /// Non-secret object authority resolved from the current config.
    pub object_authority: RegisteredObjectAuthority,
    /// Public base domain declared by this instance, when present.
    pub public_base_domain: Option<String>,
    /// Exact hostnames delegated to this instance for external proxy origins.
    pub external_hostnames: Vec<String>,
    /// OCD service scope.
    pub service_scope: ServiceScope,
    /// Instance authority creation time in Unix milliseconds.
    pub created_at: u64,
    /// Persistent startup intent from `ocd.toml`.
    pub autostart: bool,
}

impl InstanceRecord {
    /// Parse the identity read from instance storage.
    pub fn instance_id(&self) -> Result<InstanceId, PlatformError> {
        InstanceId::from_str(&self.instance_id)
    }

    /// Canonical config path as [`Path`].
    #[must_use]
    pub fn config_path(&self) -> &Path {
        Path::new(&self.canonical_config_path)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OcdManifest {
    #[serde(default)]
    server: DaemonServerConfig,
    #[serde(default)]
    gateway: Option<DaemonGatewayConfig>,
    #[serde(default)]
    external_ingress: Option<DaemonExternalIngressConfig>,
    #[serde(default)]
    artifacts: DaemonArtifactsConfig,
    #[serde(default)]
    metrics: DaemonMetricsConfig,
    #[serde(default)]
    logging: LoggingConfig,
    #[serde(default)]
    instances: Vec<InstanceRegistration>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct DaemonArtifactsConfig {
    pub(crate) max_concurrent_requests: u32,
}

impl Default for DaemonArtifactsConfig {
    fn default() -> Self {
        Self {
            max_concurrent_requests: 16,
        }
    }
}

impl DaemonArtifactsConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        if !(1..=1024).contains(&self.max_concurrent_requests) {
            return Err(manifest_invalid(
                "artifacts.max_concurrent_requests must be between 1 and 1024",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct DaemonMetricsConfig {
    pub(crate) max_series: u64,
}

impl Default for DaemonMetricsConfig {
    fn default() -> Self {
        Self { max_series: 1024 }
    }
}

impl DaemonMetricsConfig {
    fn validate(&self) -> Result<(), PlatformError> {
        if self.max_series < crate::metrics::REQUIRED_SERIES {
            return Err(manifest_invalid(
                "metrics.max_series cannot contain the required fixed series set",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InstanceRegistration {
    config: PathBuf,
    autostart: bool,
}

/// Read/write view over the user and system `ocd.toml` manifests.
#[derive(Clone, Debug)]
pub struct InstanceRegistry {
    system_root: PathBuf,
    user_root: PathBuf,
}

impl InstanceRegistry {
    /// Production OCD roots for the current process.
    pub fn production() -> Result<Self, PlatformError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(root) = std::env::var_os("OPEN_COMPUTE_TEST_OCD_ROOT") {
            let root = PathBuf::from(root);
            if !root.is_absolute() {
                return Err(manifest_invalid("test OCD root must be absolute"));
            }
            return Ok(Self::with_roots(root.join("system"), root.join("user")));
        }
        #[cfg(unix)]
        {
            Ok(Self {
                system_root: PathBuf::from(SYSTEM_REGISTRY_ROOT),
                user_root: default_user_ocd_root()?,
            })
        }
        #[cfg(windows)]
        {
            let system_root = open_compute_host::system_data_root()
                .map_err(|_| manifest_invalid("system OCD_DIR environment root is unavailable"))?;
            let user_root = open_compute_host::user_data_root()
                .map_err(|_| manifest_invalid("user OCD_DIR environment root is unavailable"))?;
            Ok(Self {
                system_root,
                user_root,
            })
        }
    }

    /// Test or fixture registry with explicit OCD roots.
    #[must_use]
    pub fn with_roots(system_root: PathBuf, user_root: PathBuf) -> Self {
        Self {
            system_root,
            user_root,
        }
    }

    /// OCD root directory for `scope`.
    #[must_use]
    pub fn root_for(&self, scope: ServiceScope) -> &Path {
        match scope {
            ServiceScope::System => &self.system_root,
            ServiceScope::User => &self.user_root,
        }
    }

    /// Read the one shared listener configuration for this OCD scope.
    pub fn server_config(&self, scope: ServiceScope) -> Result<DaemonServerConfig, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.server)
    }

    /// Read the one optional shared public gateway configuration.
    pub fn gateway_config(
        &self,
        scope: ServiceScope,
    ) -> Result<Option<DaemonGatewayConfig>, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.gateway)
    }

    /// Read the one optional shared external ingress listener configuration.
    pub fn external_ingress_config(
        &self,
        scope: ServiceScope,
    ) -> Result<Option<DaemonExternalIngressConfig>, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.external_ingress)
    }

    pub(crate) fn artifacts_config(
        &self,
        scope: ServiceScope,
    ) -> Result<DaemonArtifactsConfig, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.artifacts)
    }

    pub(crate) fn metrics_config(
        &self,
        scope: ServiceScope,
    ) -> Result<DaemonMetricsConfig, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.metrics)
    }

    /// Read the operator-facing logging contract for this OCD scope.
    pub fn logging_config(&self, scope: ServiceScope) -> Result<LoggingConfig, PlatformError> {
        Ok(read_manifest(self.root_for(scope))?.logging)
    }

    /// List only the instances explicitly registered in one OCD scope.
    pub fn list_scope(&self, scope: ServiceScope) -> Result<Vec<InstanceRecord>, PlatformError> {
        let root = self.root_for(scope);
        let manifest = read_manifest(root)?;
        if manifest.instances.is_empty() {
            return Ok(Vec::new());
        }
        let mut records = Vec::with_capacity(manifest.instances.len());
        for registration in manifest.instances {
            let config = resolve_registered_config(root, &registration.config)?;
            records.push(load_record(root, &config, scope, registration.autostart)?);
        }
        validate_unique_records(&records)?;
        records.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
        Ok(records)
    }

    /// Resolve one instance only within the explicitly selected OCD scope.
    pub(crate) fn get_scope(
        &self,
        scope: ServiceScope,
        selector: &InstanceSelector,
    ) -> Result<InstanceRecord, PlatformError> {
        self.list_scope(scope)?
            .into_iter()
            .find(|record| {
                record.instance_id == selector.as_str()
                    || record.name.as_deref() == Some(selector.as_str())
            })
            .ok_or_else(|| {
                PlatformError::new(ErrorCode::InstanceNotFound, "instance is not registered")
            })
    }

    /// Look up a configuration only in the explicitly selected OCD scope.
    pub(crate) fn get_by_config_scope(
        &self,
        scope: ServiceScope,
        config: &Path,
    ) -> Result<InstanceRecord, PlatformError> {
        self.list_scope(scope)?
            .into_iter()
            .find(|record| record.config_path() == config)
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::InstanceNotFound,
                    "instance configuration is not registered in this OCD scope",
                )
            })
    }

    /// Resolve the registration scope without opening instance storage.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn scope_for_config(&self, config: &Path) -> Result<ServiceScope, PlatformError> {
        let mut matched = None;
        for scope in [ServiceScope::System, ServiceScope::User] {
            let root = self.root_for(scope);
            for registration in read_manifest(root)?.instances {
                if resolve_registered_config(root, &registration.config)? != config {
                    continue;
                }
                if matched.replace(scope).is_some() {
                    return Err(manifest_invalid(
                        "multiple instance registrations reference the active configuration",
                    ));
                }
            }
        }
        matched.ok_or_else(|| {
            PlatformError::new(
                ErrorCode::InstanceNotFound,
                "active instance configuration is not registered in ocd.toml",
            )
        })
    }

    /// Register an initialized instance with autostart enabled.
    pub fn register(
        &self,
        canonical_config_path: &Path,
        scope: ServiceScope,
        now: SystemTime,
    ) -> Result<InstanceRecord, PlatformError> {
        self.register_inner(canonical_config_path, scope, None, true, now)
    }

    /// Register the first instance while writing its shared listener to the new OCD manifest.
    pub(crate) fn register_first_with_server(
        &self,
        canonical_config_path: &Path,
        scope: ServiceScope,
        server: DaemonServerConfig,
        now: SystemTime,
    ) -> Result<InstanceRecord, PlatformError> {
        self.register_inner(canonical_config_path, scope, Some(server), true, now)
    }

    fn register_inner(
        &self,
        canonical_config_path: &Path,
        scope: ServiceScope,
        server: Option<DaemonServerConfig>,
        autostart: bool,
        _now: SystemTime,
    ) -> Result<InstanceRecord, PlatformError> {
        let root = self.root_for(scope);
        if let Some(server) = &server {
            server.validate()?;
            match fs::symlink_metadata(root.join(MANIFEST_NAME)) {
                Ok(_) => {
                    return Err(manifest_invalid(
                        "first setup refuses to overwrite ocd.toml",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(manifest_invalid("failed to inspect ocd.toml")),
            }
        }
        let allow_unmapped_service_account = server.is_some();
        ensure_ocd_root(root, scope, allow_unmapped_service_account)?;
        let canonical_root = canonical_existing_dir(root)?;
        let record = load_record(&canonical_root, canonical_config_path, scope, autostart)?;
        let mut manifest = read_manifest(&canonical_root)?;
        if let Some(server) = server {
            manifest.server = server;
        }
        if manifest.instances.iter().any(|entry| {
            resolve_registered_config(&canonical_root, &entry.config)
                .is_ok_and(|path| path == record.config_path())
        }) {
            return Err(manifest_invalid(
                "instance configuration is already registered",
            ));
        }
        let mut records = self.list_scope(scope)?;
        records.push(record.clone());
        validate_unique_records(&records)?;
        manifest.instances.push(InstanceRegistration {
            config: record.config_path().to_owned(),
            autostart,
        });
        write_manifest(
            &canonical_root,
            scope,
            &manifest,
            allow_unmapped_service_account,
        )?;
        Ok(record)
    }

    /// Remove the exact manifest entry represented by an already validated record.
    pub(crate) fn remove_record(&self, record: &InstanceRecord) -> Result<(), PlatformError> {
        self.remove_config_path(record.service_scope, record.config_path())
    }

    /// Inspect every manifest entry in `scope` without letting one missing-data entry mask others.
    pub(crate) fn inspect_scope_entries(
        &self,
        scope: ServiceScope,
    ) -> Result<Vec<RegisteredEntryInspection>, PlatformError> {
        let root = self.root_for(scope);
        let manifest = read_manifest(root)?;
        let mut entries = Vec::with_capacity(manifest.instances.len());
        for registration in manifest.instances {
            let config_path = match resolve_registered_config(root, &registration.config) {
                Ok(path) => path,
                Err(error) => {
                    entries.push(RegisteredEntryInspection::Invalid {
                        config_path: registration.config,
                        error,
                    });
                    continue;
                }
            };
            match load_record(root, &config_path, scope, registration.autostart) {
                Ok(record) => entries.push(RegisteredEntryInspection::Healthy(record)),
                Err(error) => {
                    if let Ok(loaded) = crate::config_load::load_platform_config_from(
                        &config_path,
                        config_base_dir(&config_path, root),
                    ) && let Ok(data_path) =
                        validate_instance_data_path(root, &loaded.config.data.path)
                        && (matches!(
                            fs::symlink_metadata(&data_path),
                            Err(io) if io.kind() == std::io::ErrorKind::NotFound
                        ) || matches!(
                            fs::symlink_metadata(data_path.join("control.sqlite")),
                            Err(io) if io.kind() == std::io::ErrorKind::NotFound
                        ))
                    {
                        entries.push(RegisteredEntryInspection::MissingData {
                            config_path: loaded.path,
                            name: loaded.config.instance.name.map(|name| name.to_string()),
                            data_path,
                        });
                    } else {
                        entries.push(RegisteredEntryInspection::Invalid { config_path, error });
                    }
                }
            }
        }
        Ok(entries)
    }

    /// Remove the exact manifest entry resolved to `exact_config_path` without reading instance storage.
    pub(crate) fn remove_config_path(
        &self,
        scope: ServiceScope,
        exact_config_path: &Path,
    ) -> Result<(), PlatformError> {
        let root = self.root_for(scope);
        let canonical_root = canonical_existing_dir(root)?;
        let mut manifest = read_manifest(&canonical_root)?;
        let before = manifest.instances.len();
        manifest.instances.retain(|entry| {
            resolve_registered_config(&canonical_root, &entry.config)
                .map_or(true, |path| path != exact_config_path)
        });
        if manifest.instances.len() == before {
            return Err(PlatformError::new(
                ErrorCode::InstanceNotFound,
                "requested instance is not registered",
            ));
        }
        write_manifest(&canonical_root, scope, &manifest, false)?;
        Ok(())
    }

    /// Reload and validate the registered config and its storage identity.
    pub fn validate_registered_config(&self, record: &InstanceRecord) -> Result<(), PlatformError> {
        let refreshed = load_record(
            self.root_for(record.service_scope),
            record.config_path(),
            record.service_scope,
            record.autostart,
        )?;
        if refreshed.instance_id != record.instance_id {
            return Err(PlatformError::new(
                ErrorCode::InstanceRegistryInvalid,
                "registered instance storage identity changed",
            ));
        }
        Ok(())
    }

    /// Validate one config's resolved data root against its OCD root.
    pub fn validate_config_data_path(
        &self,
        scope: ServiceScope,
        canonical_config_path: &Path,
    ) -> Result<PathBuf, PlatformError> {
        let loaded = crate::config_load::load_platform_config_from(
            canonical_config_path,
            config_base_dir(canonical_config_path, self.root_for(scope)),
        )?;
        validate_instance_data_path(self.root_for(scope), &loaded.config.data.path)
    }
}

fn load_record(
    ocd_root: &Path,
    config_path: &Path,
    scope: ServiceScope,
    autostart: bool,
) -> Result<InstanceRecord, PlatformError> {
    if !config_path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::ConfigPathInvalid,
            "instance configuration path must be absolute",
        ));
    }
    let loaded = crate::config_load::load_platform_config_for_scope_from(
        config_path,
        config_base_dir(config_path, ocd_root),
        scope,
    )
    .map_err(|_| manifest_invalid("registered instance config is unavailable or invalid"))?;
    let data_path = validate_instance_data_path(ocd_root, &loaded.config.data.path)?;
    let (_, identity) = inspect_control_db(
        &data_path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
    )
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "registered instance data is not initialized or its identity is invalid",
        )
    })?;
    let external_hostnames = loaded
        .config
        .external_ingress
        .map_or_default(|external| external.hostnames);
    let bound = inspect_external_hostnames(
        &data_path.join("control.sqlite"),
        loaded.config.data.sqlite_busy_timeout_ms,
    )?;
    if bound
        .iter()
        .any(|hostname| !external_hostnames.contains(hostname))
    {
        return Err(manifest_invalid(
            "revoke the external Worker origin before removing its hostname authorization",
        ));
    }
    let instance_id = identity.instance_id;
    let object_authority = match &loaded.config.object_storage {
        ObjectStorageConfig::Local(_) => RegisteredObjectAuthority::Local,
        ObjectStorageConfig::S3(s3) => RegisteredObjectAuthority::S3 {
            endpoint: s3.endpoint.to_string(),
            bucket: s3.bucket.clone(),
            prefix: s3.prefix.clone(),
            r2_prefix: s3.r2_prefix.clone(),
        },
    };
    let created_at = u64::try_from(identity.created_at_ms).map_err(|_| {
        PlatformError::new(
            ErrorCode::InstanceRegistryInvalid,
            "stored instance creation time is invalid",
        )
    })?;
    Ok(InstanceRecord {
        instance_id: instance_id.to_string(),
        name: loaded.config.instance.name.map(|name| name.to_string()),
        canonical_config_path: loaded.path.to_string_lossy().into_owned(),
        data_path: data_path.to_string_lossy().into_owned(),
        object_authority,
        public_base_domain: loaded
            .config
            .public_gateway
            .map(|gateway| gateway.base_domain),
        external_hostnames,
        service_scope: scope,
        created_at,
        autostart,
    })
}

fn resolve_registered_config(root: &Path, path: &Path) -> Result<PathBuf, PlatformError> {
    let candidate = if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    };
    let parent = candidate
        .parent()
        .ok_or_else(|| manifest_invalid("registered config path has no parent"))?;
    let parent = crate::config_load::canonicalize_path(parent)
        .map_err(|_| manifest_invalid("registered config parent is unavailable"))?;
    let leaf = candidate
        .file_name()
        .ok_or_else(|| manifest_invalid("registered config path is invalid"))?;
    Ok(parent.join(leaf))
}

pub(crate) fn validate_unique_records(records: &[InstanceRecord]) -> Result<(), PlatformError> {
    for (index, left) in records.iter().enumerate() {
        for right in &records[index + 1..] {
            if paths_equal_or_alias(left.config_path(), right.config_path(), false) {
                return Err(manifest_invalid(
                    "ocd.toml contains the same instance config more than once",
                ));
            }
            if left.instance_id == right.instance_id {
                return Err(manifest_invalid(
                    "different instance configs expose the same stored identity",
                ));
            }
            if left.name.is_some() && left.name == right.name {
                return Err(manifest_invalid(
                    "registered instance names must be unique within OCD_DIR",
                ));
            }
            if let (Some(left_domain), Some(right_domain)) =
                (&left.public_base_domain, &right.public_base_domain)
                && public_domains_overlap(left_domain, right_domain)
            {
                return Err(manifest_invalid(
                    "registered public gateway base domains overlap",
                ));
            }
            if left
                .external_hostnames
                .iter()
                .any(|hostname| right.external_hostnames.contains(hostname))
            {
                return Err(manifest_invalid(
                    "an external hostname is authorized for more than one instance",
                ));
            }
            for (record, other) in [(left, right), (right, left)] {
                if let Some(domain) = &other.public_base_domain
                    && record
                        .external_hostnames
                        .iter()
                        .any(|hostname| public_domains_overlap(hostname, domain))
                {
                    return Err(manifest_invalid(
                        "an external hostname uses a managed public base domain",
                    ));
                }
            }
            if let (
                RegisteredObjectAuthority::S3 {
                    endpoint: left_endpoint,
                    bucket: left_bucket,
                    prefix: left_prefix,
                    r2_prefix: left_r2,
                },
                RegisteredObjectAuthority::S3 {
                    endpoint: right_endpoint,
                    bucket: right_bucket,
                    prefix: right_prefix,
                    r2_prefix: right_r2,
                },
            ) = (&left.object_authority, &right.object_authority)
                && left_endpoint == right_endpoint
                && left_bucket == right_bucket
                && [left_prefix, left_r2].into_iter().any(|left_prefix| {
                    [right_prefix, right_r2].into_iter().any(|right_prefix| {
                        left_prefix.starts_with(right_prefix)
                            || right_prefix.starts_with(left_prefix)
                    })
                })
            {
                return Err(manifest_invalid(
                    "registered S3 object key prefixes overlap",
                ));
            }
            let left_data = Path::new(&left.data_path);
            let right_data = Path::new(&right.data_path);
            if paths_equal_or_alias(left_data, right_data, true)
                || paths_overlap(left_data, right_data)
            {
                return Err(manifest_invalid(
                    "registered instance data directories overlap",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn public_domains_overlap(left: &str, right: &str) -> bool {
    left == right || left.ends_with(&format!(".{right}")) || right.ends_with(&format!(".{left}"))
}

/// Validate and normalize an instance data root against its OCD root.
pub fn validate_instance_data_path(
    ocd_root: &Path,
    data_path: &Path,
) -> Result<PathBuf, PlatformError> {
    if !ocd_root.is_absolute() || !data_path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "OCD and instance data paths must be absolute",
        ));
    }
    let normalized_ocd = normalize_real_path(ocd_root)?;
    let normalized_data = normalize_real_path(data_path)?;
    if path_has_prefix(&normalized_data, &normalized_ocd) {
        let instances = normalized_ocd.join(INSTANCES_DIR_NAME);
        if path_equal(&normalized_data, &instances)
            || !path_has_prefix(&normalized_data, &instances)
        {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "instance data inside OCD_DIR must be a strict child of OCD_DIR/instances",
            ));
        }
    } else if path_has_prefix(&normalized_ocd, &normalized_data) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "instance data directory must not contain OCD_DIR",
        ));
    }
    Ok(normalized_data)
}

pub(crate) fn normalize_real_path(path: &Path) -> Result<PathBuf, PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "instance path must be absolute",
        ));
    }
    let mut normalized = PathBuf::new();
    let mut missing = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if missing || !normalized.pop() {
                    return Err(PlatformError::new(
                        ErrorCode::PathInvalid,
                        "instance path contains invalid parent traversal",
                    ));
                }
            }
            Component::Normal(value) => {
                normalized.push(value);
                if missing {
                    continue;
                }
                match fs::symlink_metadata(&normalized) {
                    Ok(metadata) if open_compute_host::is_reparse_point(&metadata) => {
                        normalized =
                            crate::config_load::canonicalize_path(&normalized).map_err(|_| {
                                PlatformError::new(
                                    ErrorCode::PathInvalid,
                                    "failed to resolve instance path",
                                )
                            })?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => missing = true,
                    Err(_) => {
                        return Err(PlatformError::new(
                            ErrorCode::PathInvalid,
                            "failed to inspect instance path",
                        ));
                    }
                }
            }
        }
    }
    Ok(normalized)
}

fn ensure_ocd_root(
    root: &Path,
    scope: ServiceScope,
    allow_unmapped_service_account: bool,
) -> Result<(), PlatformError> {
    #[cfg(unix)]
    let _ = allow_unmapped_service_account;
    if !root.is_absolute() {
        return Err(manifest_invalid("OCD_DIR must be absolute"));
    }
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| manifest_invalid("failed to create OCD_DIR parent"))?;
    }
    #[cfg(windows)]
    let root_existed = match fs::symlink_metadata(root) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return Err(manifest_invalid("failed to inspect OCD_DIR")),
    };
    ensure_dir_secure(root).map_err(|_| manifest_invalid("failed to secure OCD_DIR"))?;
    #[cfg(windows)]
    if !root_existed && scope == ServiceScope::System {
        apply_system_service_acl(
            root,
            true,
            allow_unmapped_service_account,
            "failed to secure OCD_DIR",
        )?;
    }
    let instances = root.join(INSTANCES_DIR_NAME);
    match fs::symlink_metadata(&instances) {
        Ok(meta) => {
            if open_compute_host::is_reparse_point(&meta) || !meta.is_dir() {
                return Err(manifest_invalid("OCD_DIR/instances must be a directory"));
            }
            #[cfg(unix)]
            {
                let _ = scope;
                set_private_dir_perms(&instances)
                    .map_err(|_| manifest_invalid("failed to secure OCD_DIR/instances"))?;
            }
            #[cfg(windows)]
            match scope {
                ServiceScope::System => {
                    // Leave an existing system-scope `instances` ACL untouched
                    // to preserve service-account and admin ACEs during offline
                    // manifest updates without risking non-elevated ACL-rewrite errors.
                }
                ServiceScope::User => {
                    set_private_dir_perms(&instances)
                        .map_err(|_| manifest_invalid("failed to secure OCD_DIR/instances"))?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure_dir_secure(&instances)
                .map_err(|_| manifest_invalid("failed to secure OCD_DIR/instances"))?;
            #[cfg(windows)]
            if scope == ServiceScope::System {
                apply_system_service_acl(
                    &instances,
                    true,
                    allow_unmapped_service_account,
                    "failed to secure OCD_DIR/instances",
                )?;
            }
        }
        Err(_) => return Err(manifest_invalid("failed to inspect OCD_DIR/instances")),
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn apply_system_service_acl(
    path: &Path,
    is_dir: bool,
    allow_unmapped_service_account: bool,
    err_msg: &'static str,
) -> Result<bool, PlatformError> {
    match open_compute_host::set_service_account_permissions(
        path,
        r"NT SERVICE\OpenCompute",
        is_dir,
    ) {
        Ok(()) => Ok(true),
        // Before `manager.install` registers the service (or in unprivileged
        // unit tests), `NT SERVICE\OpenCompute` is not yet mapped. `windows-acl 0.3.0`
        // reports unmapped lookup failures as `error 0`, so match `NotFound` plus the message.
        Err(error)
            if allow_unmapped_service_account
                && error.kind() == std::io::ErrorKind::NotFound
                && error.to_string().contains("failed to resolve SID") =>
        {
            Ok(false)
        }
        Err(_) => Err(manifest_invalid(err_msg)),
    }
}

fn set_private_dir_perms(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        open_compute_host::set_private_dir_permissions(path)
    }
}

fn config_base_dir<'a>(config_path: &'a Path, fallback: &'a Path) -> &'a Path {
    #[cfg(unix)]
    {
        let _ = (config_path, fallback);
        Path::new("/")
    }
    #[cfg(windows)]
    {
        config_path.parent().unwrap_or(fallback)
    }
}

fn path_equal(left: &Path, right: &Path) -> bool {
    path_has_prefix(left, right) && path_has_prefix(right, left)
}

pub(crate) fn paths_overlap(left: &Path, right: &Path) -> bool {
    path_has_prefix(left, right) || path_has_prefix(right, left)
}

pub(crate) fn path_has_prefix(path: &Path, prefix: &Path) -> bool {
    if let Some((_, prefix_id, prefix_tail)) = split_existing(prefix)
        && let Some((path_existing, path_id, path_tail)) = split_existing(path)
    {
        let mut current = path_existing.as_path();
        let mut current_id = Some(path_id);
        let mut between_rev = Vec::new();
        loop {
            if let Some(id) = current_id
                && id == prefix_id
            {
                if prefix_tail.is_empty() {
                    return true;
                }
                between_rev.reverse();
                let mut remaining = between_rev;
                remaining.extend(path_tail);
                let case_insensitive = anchor_is_case_insensitive(current, id);
                return components_start_with(&remaining, &prefix_tail, case_insensitive);
            }
            let Some(parent) = current.parent() else {
                break;
            };
            if parent == current {
                break;
            }
            let Some(last) = current.components().next_back() else {
                break;
            };
            between_rev.push(last);
            current = parent;
            current_id = path_identity(current);
        }
        return false;
    }
    let path_parts = path.components().collect::<Vec<_>>();
    let prefix_parts = prefix.components().collect::<Vec<_>>();
    components_start_with(&path_parts, &prefix_parts, cfg!(windows))
}

fn split_existing(path: &Path) -> Option<(PathBuf, (u64, u64), Vec<Component<'_>>)> {
    let mut current = path;
    let mut tail_rev = Vec::new();
    loop {
        if let Some(id) = path_identity(current) {
            tail_rev.reverse();
            return Some((current.to_owned(), id, tail_rev));
        }
        let parent = current.parent()?;
        if parent == current {
            return None;
        }
        tail_rev.push(current.components().next_back()?);
        current = parent;
    }
}

fn path_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if open_compute_host::is_reparse_point(&meta) {
        return None;
    }
    let file = if meta.is_dir() {
        open_compute_host::open_dir_nofollow(path).ok()?
    } else if meta.is_file() {
        open_compute_host::open_regular_nofollow(path, false, false, false).ok()?
    } else {
        return None;
    };
    open_compute_host::file_identity(&file).ok()
}

fn anchor_is_case_insensitive(anchor: &Path, anchor_id: (u64, u64)) -> bool {
    if let Ok(entries) = fs::read_dir(anchor) {
        for entry in entries.take(32).flatten() {
            let name = entry.file_name();
            let Some(flipped_name) = flip_first_ascii_case(&name) else {
                continue;
            };
            let child_path = entry.path();
            let Some(child_id) = path_identity(&child_path) else {
                continue;
            };
            return path_identity(&anchor.join(flipped_name)) == Some(child_id);
        }
    }

    let mut current = anchor;
    let mut current_id = anchor_id;
    while let Some(parent) = current.parent() {
        if parent == current {
            break;
        }
        let Some(parent_id) = path_identity(parent) else {
            break;
        };
        if parent_id.0 != anchor_id.0 {
            break;
        }
        if let Some(name) = current.file_name()
            && let Some(flipped_name) = flip_first_ascii_case(name)
        {
            return path_identity(&parent.join(flipped_name)) == Some(current_id);
        }
        current = parent;
        current_id = parent_id;
    }

    cfg!(windows)
}

fn flip_first_ascii_case(name: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut bytes = name.as_bytes().to_vec();
        let idx = bytes.iter().position(u8::is_ascii_alphabetic)?;
        bytes[idx] ^= 0x20;
        Some(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut units = name.encode_wide().collect::<Vec<_>>();
        let idx = units
            .iter()
            .position(|&unit| matches!(unit, 0x41..=0x5A | 0x61..=0x7A))?;
        units[idx] ^= 0x20;
        Some(std::ffi::OsString::from_wide(&units))
    }
}

fn components_start_with(
    path: &[Component<'_>],
    prefix: &[Component<'_>],
    case_insensitive: bool,
) -> bool {
    path.len() >= prefix.len()
        && path
            .iter()
            .zip(prefix.iter())
            .all(|(left, right)| component_eq(*left, *right, case_insensitive))
}

fn component_eq(left: Component<'_>, right: Component<'_>, case_insensitive: bool) -> bool {
    if case_insensitive {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

fn paths_equal_or_alias(left: &Path, right: &Path, is_dir: bool) -> bool {
    if path_equal(left, right) {
        return true;
    }
    let open = |path: &Path| {
        if is_dir {
            open_compute_host::open_dir_nofollow(path)
        } else {
            open_compute_host::open_regular_nofollow(path, false, false, false)
        }
    };
    if let (Ok(left_file), Ok(right_file)) = (open(left), open(right))
        && let (Ok(left_id), Ok(right_id)) = (
            open_compute_host::file_identity(&left_file),
            open_compute_host::file_identity(&right_file),
        )
    {
        return left_id == right_id;
    }
    false
}

fn canonical_existing_dir(path: &Path) -> Result<PathBuf, PlatformError> {
    crate::config_load::canonicalize_path(path)
        .map_err(|_| manifest_invalid("OCD_DIR is unavailable"))
}

pub(crate) fn current_binary_path() -> Result<PathBuf, PlatformError> {
    let path = std::env::current_exe().map_err(|_| {
        PlatformError::new(
            ErrorCode::PlatformUnavailable,
            "failed to resolve the current ocd executable path",
        )
    })?;
    Ok(crate::config_load::canonicalize_path(&path).unwrap_or(path))
}

#[cfg(unix)]
fn default_user_ocd_root() -> Result<PathBuf, PlatformError> {
    Ok(user_home_for_uid()?.join(".open-compute"))
}

fn manifest_invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::InstanceRegistryInvalid, message)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::process::Command;

    fn run_icacls(args: &[&std::ffi::OsStr]) -> String {
        let output = Command::new("icacls").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "icacls failed: status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn grant_authenticated_users(path: &Path) {
        let _ = run_icacls(&[
            path.as_os_str(),
            std::ffi::OsStr::new("/grant"),
            std::ffi::OsStr::new("*S-1-5-11:(OI)(CI)(M)"),
        ]);
    }

    fn dir_is_case_insensitive(base: &Path) -> bool {
        let probe = base.join("CaseProbe");
        fs::create_dir(&probe).unwrap();
        let probe_file = open_compute_host::open_dir_nofollow(&probe).unwrap();
        let probe_id = open_compute_host::file_identity(&probe_file).unwrap();
        open_compute_host::open_dir_nofollow(&base.join("caseprobe"))
            .and_then(|file| open_compute_host::file_identity(&file))
            .is_ok_and(|id| id == probe_id)
    }

    #[test]
    fn ensure_ocd_root_preserves_existing_system_instances_acl_and_secures_user_scope() {
        let temp = tempfile::tempdir().unwrap();
        let sys_root = temp.path().join("system");
        let user_root = temp.path().join("user");
        let registry = InstanceRegistry::with_roots(sys_root.clone(), user_root.clone());

        let sys_instances = sys_root.join(INSTANCES_DIR_NAME);
        let inst_a = sys_instances.join("a");
        let inst_b = sys_instances.join("b");
        fs::create_dir_all(&inst_a).unwrap();
        fs::create_dir_all(&inst_b).unwrap();
        let config_a = canonical_existing_dir(&inst_a)
            .unwrap()
            .join("compute.toml");
        let config_b = canonical_existing_dir(&inst_b)
            .unwrap()
            .join("compute.toml");
        let manifest = OcdManifest {
            instances: vec![
                InstanceRegistration {
                    config: config_a.clone(),
                    autostart: true,
                },
                InstanceRegistration {
                    config: config_b,
                    autostart: true,
                },
            ],
            ..Default::default()
        };
        fs::write(
            sys_root.join(MANIFEST_NAME),
            toml::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let original_manifest = fs::read(sys_root.join(MANIFEST_NAME)).unwrap();
        grant_authenticated_users(&sys_instances);
        assert!(!open_compute_host::is_private_permissions(&sys_instances).unwrap());
        let before_acl = run_icacls(&[sys_instances.as_os_str()]);

        ensure_ocd_root(&sys_root, ServiceScope::System, false).unwrap();
        assert_eq!(run_icacls(&[sys_instances.as_os_str()]), before_acl);

        let service_account_unmapped = matches!(
            open_compute_host::is_private_service_permissions(
                &sys_instances,
                r"NT SERVICE\OpenCompute",
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        if service_account_unmapped {
            let err = registry
                .remove_config_path(ServiceScope::System, &config_a)
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::InstanceRegistryInvalid);
            assert_eq!(
                fs::read(sys_root.join(MANIFEST_NAME)).unwrap(),
                original_manifest
            );
            assert!(
                fs::read_dir(&sys_root)
                    .unwrap()
                    .flatten()
                    .all(|entry| !entry.file_name().to_string_lossy().starts_with(".tmp-"))
            );
            assert_eq!(run_icacls(&[sys_instances.as_os_str()]), before_acl);

            write_manifest(&sys_root, ServiceScope::System, &manifest, true).unwrap();
            assert!(
                open_compute_host::is_private_permissions(&sys_root.join(MANIFEST_NAME)).unwrap()
            );
            assert_eq!(run_icacls(&[sys_instances.as_os_str()]), before_acl);
        } else {
            registry
                .remove_config_path(ServiceScope::System, &config_a)
                .unwrap();
            assert_eq!(run_icacls(&[sys_instances.as_os_str()]), before_acl);
        }

        assert!(!open_compute_host::is_private_permissions(&sys_instances).unwrap());

        let user_instances = user_root.join(INSTANCES_DIR_NAME);
        fs::create_dir_all(&user_instances).unwrap();
        grant_authenticated_users(&user_instances);
        assert!(!open_compute_host::is_private_permissions(&user_instances).unwrap());
        ensure_ocd_root(&user_root, ServiceScope::User, false).unwrap();
        assert!(open_compute_host::is_private_permissions(&user_instances).unwrap());
    }

    #[test]
    fn validate_unique_records_respects_volume_case_sensitivity() {
        let temp = tempfile::tempdir().unwrap();
        let base = canonical_existing_dir(temp.path()).unwrap();
        let case_insensitive = dir_is_case_insensitive(&base);

        let upper = base.join("Data");
        fs::create_dir(&upper).unwrap();
        let lower = base.join("data");
        if !case_insensitive {
            fs::create_dir(&lower).unwrap();
        }
        assert_eq!(
            paths_overlap(&upper, &lower.join("nested")),
            case_insensitive
        );
        assert_eq!(
            paths_overlap(&base.join("MissingCafé"), &base.join("missingcafé/nested")),
            case_insensitive
        );

        let make_record = |id: &str, config: &str, data: &Path| InstanceRecord {
            instance_id: id.to_owned(),
            name: None,
            canonical_config_path: base.join(config).to_string_lossy().into_owned(),
            data_path: data.to_string_lossy().into_owned(),
            object_authority: RegisteredObjectAuthority::Local,
            public_base_domain: None,
            external_hostnames: Vec::new(),
            service_scope: ServiceScope::User,
            created_at: 1,
            autostart: true,
        };
        let left = make_record("inst-a", "a.toml", &upper);
        let right = make_record("inst-b", "b.toml", &lower);
        if case_insensitive {
            assert_eq!(
                validate_unique_records(&[left, right]).unwrap_err().code(),
                ErrorCode::InstanceRegistryInvalid
            );
        } else {
            assert!(validate_unique_records(&[left, right]).is_ok());
        }
    }
}
