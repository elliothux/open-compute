//! Offline authentication of pre-R6 legacy v1 Worker descriptors.
//!
//! Legacy deployments (`loader_schema_version` 1, 2, 3, and 4) folded the platform build
//! manifest digest and loader schema version into `worker_code_sha256`. These helpers
//! verify legacy records against their exact source format during offline takeover
//! without keeping a second runtime loader path.

use super::*;

/// Historical pre-R6 loader formats whose `worker_code_sha256` included platform build inputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyLoaderFormat {
    /// v0.2.2 / pre-V16 format (`loader_schema_version = 1`, omits `containerDeclarations`).
    V1PreContainers,
    /// v0.4.0 format (`loader_schema_version = 2`, includes `containerDeclarations`).
    V2Containers,
    /// v0.4.1 format (`loader_schema_version = 3`, R27 system Worker manifest).
    V3SystemManifest,
    /// v0.5.0 format (`loader_schema_version = 4`, R28 system Worker manifest).
    V4SystemManifest,
}

impl LegacyLoaderFormat {
    /// Numeric `worker_versions.loader_schema_version` stored by this legacy format.
    #[must_use]
    pub const fn loader_schema_version(self) -> u32 {
        match self {
            Self::V1PreContainers => 1,
            Self::V2Containers => 2,
            Self::V3SystemManifest => 3,
            Self::V4SystemManifest => 4,
        }
    }

    /// Map a stored legacy `loader_schema_version` to its historical wire format.
    #[must_use]
    pub const fn from_schema_version(version: u32) -> Option<Self> {
        match version {
            1 => Some(Self::V1PreContainers),
            2 => Some(Self::V2Containers),
            3 => Some(Self::V3SystemManifest),
            4 => Some(Self::V4SystemManifest),
            _ => None,
        }
    }
}

/// Source-release inputs required to authenticate one legacy v1 deployment descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyDescriptorSource {
    /// Historical loader format of the source installation.
    pub format: LegacyLoaderFormat,
    /// Lowercase 64-hex SHA-256 of the source release's `packages/runtime/dist/manifest.json`.
    pub system_worker_sources_sha256: String,
}

impl LegacyDescriptorSource {
    /// Validate and construct a legacy descriptor source specification.
    pub fn new(
        format: LegacyLoaderFormat,
        system_worker_sources_sha256: String,
    ) -> Result<Self, PlatformError> {
        let source = Self {
            format,
            system_worker_sources_sha256,
        };
        source.validate()?;
        Ok(source)
    }

    /// Derive a legacy descriptor source directly from a source release's `manifest.json` bytes.
    #[must_use]
    pub fn from_manifest_bytes(format: LegacyLoaderFormat, manifest_bytes: &[u8]) -> Self {
        Self {
            format,
            system_worker_sources_sha256: system_worker_manifest_sha256(manifest_bytes),
        }
    }

    /// Validate that the source manifest digest is canonical lowercase hex SHA-256.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.system_worker_sources_sha256.len() != 64
            || !self
                .system_worker_sources_sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(binding_invariant());
        }
        Ok(())
    }
}

/// Compute the historical `systemWorkerSourcesSha256` field from a source `manifest.json`.
#[must_use]
pub fn system_worker_manifest_sha256(manifest_bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(manifest_bytes))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyDescriptorV1Wire<'a> {
    schema_version: u32,
    loader_key: &'a str,
    created_at_ms: i64,
    compatibility_date: &'a str,
    compatibility_flags: &'a [String],
    resource_limits: &'a open_compute_storage::worker_repository::EffectiveResourceLimits,
    content_kind: open_compute_storage::worker_repository::VersionContentKind,
    artifact_sha256: Option<&'a str>,
    artifact_schema_version: Option<u32>,
    main_module: Option<&'a str>,
    ordered_modules: &'a [ModuleManifest],
    assets: Option<&'a AssetDescriptorV1>,
    canonical_vars: &'a BTreeMap<String, serde_json::Value>,
    secret_revisions: &'a [SecretDescriptor],
    binding_descriptors: &'a [BindingDescriptorV1],
    queue_binding_descriptors: &'a [QueueProducerBindingDescriptorV1],
    workflow_binding_descriptors:
        &'a [open_compute_storage::workflows::WorkflowBindingDescriptor],
    service_descriptors: &'a [ServiceDescriptor],
    cache_policy: &'a CachePolicyDescriptorV1,
    builtin_binding_descriptors: &'a [BuiltinBindingDescriptorV1],
    #[serde(skip_serializing_if = "Option::is_none")]
    container_declarations:
        Option<&'a [open_compute_storage::containers::VersionContainerDeclaration]>,
    system_worker_sources_sha256: &'a str,
    loader_schema_version: u32,
}

impl WorkerCodeDescriptor {
    /// Reconstruct the exact pre-R6 legacy v1 canonical JSON bytes for offline verification.
    pub fn legacy_canonical_bytes(
        &self,
        source: &LegacyDescriptorSource,
    ) -> Result<Vec<u8>, PlatformError> {
        source.validate()?;
        if self.schema_version != CURRENT_DESCRIPTOR_SCHEMA_VERSION {
            return Err(binding_invariant());
        }
        let container_declarations = match source.format {
            LegacyLoaderFormat::V1PreContainers => {
                if !self.container_declarations.is_empty() {
                    return Err(binding_invariant());
                }
                None
            }
            LegacyLoaderFormat::V2Containers
            | LegacyLoaderFormat::V3SystemManifest
            | LegacyLoaderFormat::V4SystemManifest => Some(self.container_declarations.as_slice()),
        };
        let wire = LegacyDescriptorV1Wire {
            schema_version: 1,
            loader_key: &self.loader_key,
            created_at_ms: self.created_at_ms,
            compatibility_date: &self.compatibility_date,
            compatibility_flags: &self.compatibility_flags,
            resource_limits: &self.resource_limits,
            content_kind: self.content_kind,
            artifact_sha256: self.artifact_sha256.as_deref(),
            artifact_schema_version: self.artifact_schema_version,
            main_module: self.main_module.as_deref(),
            ordered_modules: &self.ordered_modules,
            assets: self.assets.as_ref(),
            canonical_vars: &self.canonical_vars,
            secret_revisions: &self.secret_revisions,
            binding_descriptors: &self.binding_descriptors,
            queue_binding_descriptors: &self.queue_binding_descriptors,
            workflow_binding_descriptors: &self.workflow_binding_descriptors,
            service_descriptors: &self.service_descriptors,
            cache_policy: &self.cache_policy,
            builtin_binding_descriptors: &self.builtin_binding_descriptors,
            container_declarations,
            system_worker_sources_sha256: &source.system_worker_sources_sha256,
            loader_schema_version: source.format.loader_schema_version(),
        };
        serde_json::to_vec(&wire).map_err(|_| {
            PlatformError::new(
                ErrorCode::VersionInvariantViolation,
                "legacy WorkerCode descriptor could not be canonicalized",
            )
        })
    }

    /// Reconstruct the exact pre-R6 legacy v1 `worker_code_sha256` digest for offline verification.
    pub fn legacy_sha256(
        &self,
        source: &LegacyDescriptorSource,
    ) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.legacy_canonical_bytes(source)?).into())
    }
}
