//! Immutable `WorkerCode` descriptor and loader key grammar.

use crate::assets::{
    AssetManifestV1, AssetRoutingConfigV1, ValidatedAssetManifest, ValidatedAssetRoutingConfig,
};
use crate::bundle::{ModuleManifest, WorkerBundleManifest};
use crate::environment::validate_env_name;
use open_compute_core::{
    BindingId, BindingKind, CanonicalBindingConfig, CanonicalPermissions, ErrorCode, InstanceId,
    PlatformError, ResourceId, VersionId, WorkerId,
};
use open_compute_storage::services::ServiceTarget;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

/// Namespace reserved for platform-owned internal extension modules.
pub const SYSTEM_MODULE_PREFIX: &str = "cloudflare-internal:";
/// Canonical schema version for decoupled `WorkerCodeDescriptor` digests.
pub const CURRENT_DESCRIPTOR_SCHEMA_VERSION: u32 = 2;

/// Immutable asset identity and routing included in the version descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssetDescriptorV1 {
    /// Canonical manifest artifact digest.
    pub manifest_sha256: String,
    /// Canonical manifest byte length.
    pub manifest_size: u64,
    /// Frozen route and optional binding configuration.
    pub routing: AssetRoutingConfigV1,
}

#[cfg(test)]
mod source_tests;

mod containers;
mod legacy;
mod secrets;

pub use legacy::{LegacyDescriptorSource, LegacyLoaderFormat, system_worker_manifest_sha256};
pub use secrets::ciphertext_sha256;

/// Secret identity included without plaintext.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretDescriptor {
    /// Env name.
    pub name: String,
    /// Immutable random revision.
    pub revision_id: String,
    /// Digest of nonce plus ciphertext.
    pub ciphertext_sha256: String,
}

/// Canonical immutable descriptor for one version resource binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BindingDescriptorV1 {
    /// Descriptor schema version. P0.3 supports exactly one.
    pub schema_version: u32,
    /// Immutable binding identity.
    pub binding_id: BindingId,
    /// Tenant environment name.
    pub name: String,
    /// Static adapter and resource kind.
    pub kind: BindingKind,
    /// Frozen logical resource identity.
    pub resource_id: ResourceId,
    /// Frozen binding-breaking resource generation.
    pub resource_spec_generation: u64,
    /// Static adapter capability version.
    pub capability_version: u32,
    /// Canonical method permissions.
    pub permissions: CanonicalPermissions,
    /// Canonical product configuration.
    pub config: CanonicalBindingConfig,
}

/// Canonical immutable declaration for one dynamic cross-Worker Service binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceDescriptor {
    /// Descriptor schema version.
    pub schema_version: u32,
    /// Tenant environment binding name.
    pub name: String,
    /// Frozen logical Worker or local-extension target.
    pub target: ServiceTarget,
    /// Optional named `WorkerEntrypoint` export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Immutable deployer-authenticated properties delivered as `ctx.props`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub props: Option<serde_json::Value>,
    /// Invocation policy schema enforced by the trusted controller.
    pub policy_version: u32,
}

/// Immutable automatic response-cache policy for one version.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CachePolicyDescriptorV1 {
    /// Default export policy.
    pub enabled: bool,
    /// Share automatic entries across version versions.
    pub cross_version_cache: bool,
    /// Named entrypoint overrides, sorted by entrypoint name.
    #[serde(default)]
    pub entrypoints: BTreeMap<String, CacheEntrypointPolicyV1>,
}

/// Immutable automatic-cache override for one named Worker entrypoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CacheEntrypointPolicyV1 {
    /// Whether automatic response caching is enabled for the entrypoint.
    pub enabled: bool,
    /// Share automatic entries across version versions.
    pub cross_version_cache: bool,
}

impl CachePolicyDescriptorV1 {
    /// Validate the complete version cache policy.
    pub fn validate(&self) -> Result<(), PlatformError> {
        for name in self.entrypoints.keys() {
            if name == "default"
                || name.len() > 128
                || !name
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'))
                || name
                    .bytes()
                    .any(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'$'))
            {
                return Err(PlatformError::new(
                    ErrorCode::EntrypointNotFound,
                    "cache policy entrypoint is invalid",
                ));
            }
        }
        Ok(())
    }
}

/// Kind of immutable platform-provided version binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinBindingDescriptorKindV1 {
    /// Native namespace-scoped Dynamic Worker Loader capability.
    WorkerLoader,
    /// Workers AI binding limited to Markdown Conversion.
    Ai,
    /// Local Images transformation capability.
    Images,
    /// Browser Run session capability.
    Browser,
    /// Frozen version Version Metadata object.
    VersionMetadata,
    /// Service-worker WebAssembly module global.
    WasmModule,
    /// Service-worker UTF-8 text global.
    TextBlob,
    /// Service-worker byte global.
    DataBlob,
}

/// Canonical descriptor for an Images or Version Metadata binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuiltinBindingDescriptorV1 {
    /// Descriptor schema version.
    pub schema_version: u32,
    /// Tenant environment name.
    pub name: String,
    /// Platform-provided binding kind.
    pub kind: BuiltinBindingDescriptorKindV1,
    /// Optional immutable version tag, only for Version Metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

impl BuiltinBindingDescriptorV1 {
    /// Validate and construct one immutable platform binding descriptor.
    pub fn new(
        name: String,
        kind: BuiltinBindingDescriptorKindV1,
        tag: Option<String>,
    ) -> Result<Self, PlatformError> {
        validate_env_name(&name)?;
        let tag_allowed = matches!(
            kind,
            BuiltinBindingDescriptorKindV1::VersionMetadata
                | BuiltinBindingDescriptorKindV1::WasmModule
                | BuiltinBindingDescriptorKindV1::TextBlob
                | BuiltinBindingDescriptorKindV1::DataBlob
        );
        if name.len() > 64
            || !tag_allowed && tag.is_some()
            || tag.as_deref().is_some_and(|value| {
                value.is_empty()
                    || value.len() > 1_024
                    || value.bytes().any(|byte| byte.is_ascii_control())
            })
        {
            return Err(binding_invariant());
        }
        Ok(Self {
            schema_version: 1,
            name,
            kind,
            tag,
        })
    }

    /// Validate descriptor fields without serializing JSON.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.schema_version != 1 {
            return Err(binding_invariant());
        }
        Ok(())
    }

    /// Canonical typed JSON bytes persisted and hashed at staging.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| binding_invariant())
    }

    /// SHA-256 of canonical descriptor bytes.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

impl ServiceDescriptor {
    /// Validate and build the first Service invocation policy.
    pub fn new(
        name: String,
        target: ServiceTarget,
        entrypoint: Option<String>,
        props: Option<serde_json::Value>,
    ) -> Result<Self, PlatformError> {
        validate_env_name(&name)?;
        if name.len() > 64 {
            return Err(binding_invariant());
        }
        if let ServiceTarget::Extension {
            name,
            policy_revision,
        } = &target
        {
            open_compute_core::validate_local_extension_name(name)
                .map_err(|_| binding_invariant())?;
            if policy_revision.len() != 64
                || policy_revision
                    .bytes()
                    .any(|byte| !byte.is_ascii_hexdigit() || byte.is_ascii_uppercase())
            {
                return Err(binding_invariant());
            }
        }
        if entrypoint.as_deref().is_some_and(|value| {
            value.is_empty()
                || value.len() > 128
                || !value
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'))
                || value
                    .bytes()
                    .any(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'$'))
        }) {
            return Err(PlatformError::new(
                ErrorCode::ServiceEntrypointNotFound,
                "Service entrypoint name is invalid",
            ));
        }
        let props = props.map(canonical_service_props).transpose()?;
        Ok(Self {
            schema_version: 2,
            name,
            target,
            entrypoint,
            props,
            policy_version: 1,
        })
    }

    /// Validate schema/policy versions and props canonicalization without serializing the outer descriptor.
    pub fn validate(&self) -> Result<(), PlatformError> {
        if self.schema_version != 2 || self.policy_version != 1 {
            return Err(binding_invariant());
        }
        if let Some(props) = &self.props
            && canonical_service_props(props.clone())? != *props
        {
            return Err(binding_invariant());
        }
        Ok(())
    }

    /// Canonical typed JSON bytes persisted and hashed at staging.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| binding_invariant())
    }

    /// SHA-256 of canonical descriptor bytes.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

fn canonical_service_props(value: serde_json::Value) -> Result<serde_json::Value, PlatformError> {
    if !value.is_object() {
        return Err(PlatformError::new(
            ErrorCode::BundleInvalid,
            "Service binding props must be a JSON object",
        ));
    }
    let canonical = canonical_service_json(value, 0)?;
    if serde_json::to_vec(&canonical)
        .map_err(|_| binding_invariant())?
        .len()
        > 64 * 1024
    {
        return Err(PlatformError::new(
            ErrorCode::ResourceLimitExceeded,
            "Service binding props exceed the supported size",
        ));
    }
    Ok(canonical)
}

fn canonical_service_json(
    value: serde_json::Value,
    depth: usize,
) -> Result<serde_json::Value, PlatformError> {
    if depth > 32 {
        return Err(PlatformError::new(
            ErrorCode::ResourceLimitExceeded,
            "Service binding props exceed the supported depth",
        ));
    }
    match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(|item| canonical_service_json(item, depth + 1))
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (key, value) in map {
                sorted.insert(key, canonical_service_json(value, depth + 1)?);
            }
            let mut canonical = serde_json::Map::new();
            for (key, value) in sorted {
                canonical.insert(key, value);
            }
            Ok(serde_json::Value::Object(canonical))
        }
        scalar => Ok(scalar),
    }
}

impl BindingDescriptorV1 {
    /// Validate and build the P0.3 capability version implemented by the static registry.
    pub fn new(
        binding_id: BindingId,
        name: String,
        kind: BindingKind,
        resource_id: ResourceId,
        resource_spec_generation: u64,
        capability_version: u32,
        permissions: CanonicalPermissions,
        config: CanonicalBindingConfig,
    ) -> Result<Self, PlatformError> {
        validate_env_name(&name)?;
        if name.len() > 64
            || resource_spec_generation == 0
            || matches!(kind, BindingKind::QueueProducer | BindingKind::Workflow)
        {
            return Err(binding_invariant());
        }
        if capability_version != 1 {
            return Err(PlatformError::new(
                ErrorCode::BindingCapabilityUnsupported,
                "binding capability version is not supported",
            ));
        }
        Ok(Self {
            schema_version: 1,
            binding_id,
            name,
            kind,
            resource_id,
            resource_spec_generation,
            capability_version,
            permissions,
            config,
        })
    }

    /// Canonical typed JSON bytes persisted and hashed at staging.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        if self.schema_version != 1 || self.capability_version != 1 {
            return Err(binding_invariant());
        }
        serde_json::to_vec(self).map_err(|_| binding_invariant())
    }

    /// SHA-256 of canonical descriptor bytes.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

/// Canonical immutable descriptor for one Queue producer binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueProducerBindingDescriptorV1 {
    /// Descriptor schema version.
    pub schema_version: u32,
    /// Immutable binding identity.
    pub binding_id: BindingId,
    /// Tenant environment name.
    pub name: String,
    /// Fixed runtime binding kind.
    pub kind: BindingKind,
    /// Frozen Queue identity.
    pub queue_id: open_compute_core::QueueId,
    /// Frozen Queue lifecycle generation.
    pub queue_lifecycle_generation: u64,
    /// Static producer capability version.
    pub capability_version: u32,
}

impl QueueProducerBindingDescriptorV1 {
    /// Validate and build the P2.2 Queue producer descriptor.
    pub fn new(
        binding_id: BindingId,
        name: String,
        queue_id: open_compute_core::QueueId,
        queue_lifecycle_generation: u64,
        capability_version: u32,
    ) -> Result<Self, PlatformError> {
        validate_env_name(&name)?;
        if name.len() > 64 || queue_lifecycle_generation == 0 {
            return Err(binding_invariant());
        }
        if capability_version != 1 {
            return Err(PlatformError::new(
                ErrorCode::BindingCapabilityUnsupported,
                "Queue binding capability version is not supported",
            ));
        }
        Ok(Self {
            schema_version: 1,
            binding_id,
            name,
            kind: BindingKind::QueueProducer,
            queue_id,
            queue_lifecycle_generation,
            capability_version,
        })
    }

    /// Canonical typed JSON bytes persisted and hashed at staging.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        if self.schema_version != 1
            || self.kind != BindingKind::QueueProducer
            || self.capability_version != 1
            || self.queue_lifecycle_generation == 0
        {
            return Err(binding_invariant());
        }
        serde_json::to_vec(self).map_err(|_| binding_invariant())
    }

    /// SHA-256 of canonical descriptor bytes.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

/// Canonical hash input for every immutable deployment content and configuration field.
///
/// Platform build manifests (`bun.lock`, build scripts, generated system Workers) and
/// Loader format versions are intentionally excluded so platform upgrades do not
/// invalidate already-deployed Workers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerCodeDescriptor {
    /// Descriptor schema (`CURRENT_DESCRIPTOR_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Canonical three-segment loader key.
    pub loader_key: String,
    /// Immutable version creation timestamp used by Version Metadata.
    pub created_at_ms: i64,
    /// Immutable compatibility date used to compile the tenant isolate.
    pub compatibility_date: String,
    /// Immutable compatibility flags in submitted order used to compile the tenant isolate.
    pub compatibility_flags: Vec<String>,
    /// Immutable Standard resource limits materialized with the Version.
    pub resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits,
    /// Explicit version content union discriminator.
    pub content_kind: open_compute_storage::worker_repository::VersionContentKind,
    /// Canonical artifact digest.
    pub artifact_sha256: Option<String>,
    /// Artifact schema.
    pub artifact_schema_version: Option<u32>,
    /// Main module.
    pub main_module: Option<String>,
    /// Ordered module descriptors.
    pub ordered_modules: Vec<ModuleManifest>,
    /// Optional immutable static-asset descriptor.
    pub assets: Option<AssetDescriptorV1>,
    /// Canonical JSON vars.
    pub canonical_vars: BTreeMap<String, serde_json::Value>,
    /// Sorted secret revision descriptors.
    pub secret_revisions: Vec<SecretDescriptor>,
    /// Canonically sorted immutable resource binding descriptors.
    pub binding_descriptors: Vec<BindingDescriptorV1>,
    /// Canonically sorted immutable Queue producer binding descriptors.
    pub queue_binding_descriptors: Vec<QueueProducerBindingDescriptorV1>,
    /// Canonically sorted immutable Workflow binding descriptors.
    pub workflow_binding_descriptors:
        Vec<open_compute_storage::workflows::WorkflowBindingDescriptor>,
    /// Canonically sorted dynamic Service declarations.
    pub service_descriptors: Vec<ServiceDescriptor>,
    /// Immutable automatic response-cache policy.
    pub cache_policy: CachePolicyDescriptorV1,
    /// Canonically sorted platform-provided environment bindings.
    pub builtin_binding_descriptors: Vec<BuiltinBindingDescriptorV1>,
    /// Immutable Container namespace and application associations.
    pub container_declarations: Vec<open_compute_storage::containers::VersionContainerDeclaration>,
}

enum DescriptorAssets<'a> {
    Raw(&'a AssetManifestV1, &'a AssetRoutingConfigV1),
    Validated(&'a ValidatedAssetManifest, &'a ValidatedAssetRoutingConfig),
}

impl<'a> DescriptorAssets<'a> {
    fn into_descriptor(self) -> Result<AssetDescriptorV1, PlatformError> {
        match self {
            Self::Raw(manifest, routing) => {
                routing.validate()?;
                let (canonical_bytes, sha256, _) = manifest.validate_canonical()?;
                Ok(AssetDescriptorV1 {
                    manifest_sha256: hex::encode(sha256),
                    manifest_size: u64::try_from(canonical_bytes.len())
                        .map_err(|_| binding_invariant())?,
                    routing: routing.clone(),
                })
            }
            Self::Validated(manifest, routing) => Ok(AssetDescriptorV1 {
                manifest_sha256: hex::encode(manifest.sha256()),
                manifest_size: u64::try_from(manifest.canonical_bytes().len())
                    .map_err(|_| binding_invariant())?,
                routing: routing.routing().clone(),
            }),
        }
    }
}

impl WorkerCodeDescriptor {
    /// Build and validate the canonical descriptor with every current product binding kind.
    pub fn new(
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        created_at_ms: i64,
        compatibility_date: String,
        compatibility_flags: Vec<String>,
        resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits,
        artifact: Option<([u8; 32], &WorkerBundleManifest)>,
        assets: Option<(&AssetManifestV1, &AssetRoutingConfigV1)>,
        canonical_vars: BTreeMap<String, serde_json::Value>,
        secret_revisions: Vec<SecretDescriptor>,
        binding_descriptors: Vec<BindingDescriptorV1>,
        queue_binding_descriptors: Vec<QueueProducerBindingDescriptorV1>,
        workflow_binding_descriptors: Vec<
            open_compute_storage::workflows::WorkflowBindingDescriptor,
        >,
        service_descriptors: Vec<ServiceDescriptor>,
        cache_policy: CachePolicyDescriptorV1,
        builtin_binding_descriptors: Vec<BuiltinBindingDescriptorV1>,
    ) -> Result<Self, PlatformError> {
        Self::build(
            instance_id,
            worker_id,
            version_id,
            created_at_ms,
            compatibility_date,
            compatibility_flags,
            resource_limits,
            artifact,
            assets.map(|(manifest, routing)| DescriptorAssets::Raw(manifest, routing)),
            canonical_vars,
            secret_revisions,
            binding_descriptors,
            queue_binding_descriptors,
            workflow_binding_descriptors,
            service_descriptors,
            cache_policy,
            builtin_binding_descriptors,
        )
    }

    /// Build the canonical descriptor reusing already-validated single-pass asset manifest bytes.
    pub(crate) fn new_with_validated_assets(
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        created_at_ms: i64,
        compatibility_date: String,
        compatibility_flags: Vec<String>,
        resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits,
        artifact: Option<([u8; 32], &WorkerBundleManifest)>,
        assets: Option<(&ValidatedAssetManifest, &ValidatedAssetRoutingConfig)>,
        canonical_vars: BTreeMap<String, serde_json::Value>,
        secret_revisions: Vec<SecretDescriptor>,
        binding_descriptors: Vec<BindingDescriptorV1>,
        queue_binding_descriptors: Vec<QueueProducerBindingDescriptorV1>,
        workflow_binding_descriptors: Vec<
            open_compute_storage::workflows::WorkflowBindingDescriptor,
        >,
        service_descriptors: Vec<ServiceDescriptor>,
        cache_policy: CachePolicyDescriptorV1,
        builtin_binding_descriptors: Vec<BuiltinBindingDescriptorV1>,
    ) -> Result<Self, PlatformError> {
        Self::build(
            instance_id,
            worker_id,
            version_id,
            created_at_ms,
            compatibility_date,
            compatibility_flags,
            resource_limits,
            artifact,
            assets.map(|(manifest, routing)| DescriptorAssets::Validated(manifest, routing)),
            canonical_vars,
            secret_revisions,
            binding_descriptors,
            queue_binding_descriptors,
            workflow_binding_descriptors,
            service_descriptors,
            cache_policy,
            builtin_binding_descriptors,
        )
    }

    fn build(
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        created_at_ms: i64,
        compatibility_date: String,
        compatibility_flags: Vec<String>,
        resource_limits: open_compute_storage::worker_repository::EffectiveResourceLimits,
        artifact: Option<([u8; 32], &WorkerBundleManifest)>,
        assets: Option<DescriptorAssets<'_>>,
        canonical_vars: BTreeMap<String, serde_json::Value>,
        mut secret_revisions: Vec<SecretDescriptor>,
        mut binding_descriptors: Vec<BindingDescriptorV1>,
        mut queue_binding_descriptors: Vec<QueueProducerBindingDescriptorV1>,
        mut workflow_binding_descriptors: Vec<
            open_compute_storage::workflows::WorkflowBindingDescriptor,
        >,
        mut service_descriptors: Vec<ServiceDescriptor>,
        cache_policy: CachePolicyDescriptorV1,
        mut builtin_binding_descriptors: Vec<BuiltinBindingDescriptorV1>,
    ) -> Result<Self, PlatformError> {
        if created_at_ms < 0 {
            return Err(binding_invariant());
        }
        let content_kind = if artifact.is_some() {
            open_compute_storage::worker_repository::VersionContentKind::Worker
        } else {
            open_compute_storage::worker_repository::VersionContentKind::AssetsOnly
        };
        if artifact.is_none() && assets.is_none() {
            return Err(binding_invariant());
        }
        secret_revisions.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        if secret_revisions
            .windows(2)
            .any(|pair| pair[0].name == pair[1].name)
        {
            return Err(PlatformError::new(
                ErrorCode::SecretInvalid,
                "version contains duplicate secret names",
            ));
        }
        let mut env_names: BTreeSet<&str> = canonical_vars.keys().map(String::as_str).collect();
        for secret in &secret_revisions {
            validate_env_name(&secret.name)?;
            if !env_names.insert(&secret.name) {
                return Err(PlatformError::new(
                    ErrorCode::SecretInvalid,
                    "a version env name is used by both a var and a secret",
                ));
            }
            if secret.revision_id.is_empty()
                || secret.ciphertext_sha256.len() != 64
                || !secret
                    .ciphertext_sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
            {
                return Err(PlatformError::new(
                    ErrorCode::SecretInvalid,
                    "secret revision descriptor is invalid",
                ));
            }
        }
        binding_descriptors.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        for binding in &binding_descriptors {
            if binding.schema_version != 1
                || binding.capability_version != 1
                || binding.resource_spec_generation == 0
            {
                return Err(binding_invariant());
            }
            validate_env_name(&binding.name)?;
            if binding.name.len() > 64 || !env_names.insert(&binding.name) {
                return Err(PlatformError::new(
                    ErrorCode::BindingTypeMismatch,
                    "version binding names are duplicate or conflict with env",
                ));
            }
        }
        queue_binding_descriptors.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        for binding in &queue_binding_descriptors {
            if binding.schema_version != 1
                || binding.kind != BindingKind::QueueProducer
                || binding.capability_version != 1
                || binding.queue_lifecycle_generation == 0
            {
                return Err(binding_invariant());
            }
            validate_env_name(&binding.name)?;
            if binding.name.len() > 64 || !env_names.insert(&binding.name) {
                return Err(PlatformError::new(
                    ErrorCode::BindingTypeMismatch,
                    "Queue binding names are duplicate or conflict with env",
                ));
            }
        }
        workflow_binding_descriptors.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        for binding in &workflow_binding_descriptors {
            binding.validate()?;
            if !env_names.insert(&binding.name) {
                return Err(binding_invariant());
            }
        }
        service_descriptors.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        for service in &service_descriptors {
            service.validate()?;
            validate_env_name(&service.name)?;
            if !env_names.insert(&service.name) {
                return Err(PlatformError::new(
                    ErrorCode::BindingTypeMismatch,
                    "Service binding name conflicts with version env",
                ));
            }
        }
        cache_policy.validate()?;
        builtin_binding_descriptors.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        for binding in &builtin_binding_descriptors {
            binding.validate()?;
            if !env_names.insert(&binding.name) {
                return Err(PlatformError::new(
                    ErrorCode::BindingTypeMismatch,
                    "platform binding name conflicts with version env",
                ));
            }
        }
        let assets = assets.map(DescriptorAssets::into_descriptor).transpose()?;
        if let Some(asset_descriptor) = &assets
            && let Some(binding) = asset_descriptor.routing.binding.as_deref()
            && !env_names.insert(binding)
        {
            return Err(PlatformError::new(
                ErrorCode::BindingTypeMismatch,
                "asset binding name conflicts with version env",
            ));
        }
        if content_kind == open_compute_storage::worker_repository::VersionContentKind::AssetsOnly
            && (!canonical_vars.is_empty()
                || !secret_revisions.is_empty()
                || !binding_descriptors.is_empty()
                || !queue_binding_descriptors.is_empty()
                || !workflow_binding_descriptors.is_empty()
                || !service_descriptors.is_empty()
                || cache_policy.enabled
                || !cache_policy.entrypoints.is_empty()
                || !builtin_binding_descriptors.is_empty()
                || matches!(
                    assets.as_ref().map(|asset| &asset.routing.run_worker_first),
                    Some(
                        crate::assets::RunWorkerFirst::All(true)
                            | crate::assets::RunWorkerFirst::Rules(_)
                    )
                ))
        {
            return Err(PlatformError::new(
                ErrorCode::AssetConfigUnsupported,
                "assets-only versions cannot declare an execution environment",
            ));
        }
        let (artifact_sha256, artifact_schema_version, main_module, ordered_modules) = artifact
            .map_or((None, None, None, Vec::new()), |(digest, manifest)| {
                (
                    Some(hex::encode(digest)),
                    Some(manifest.schema_version),
                    Some(manifest.main_module.clone()),
                    manifest.modules.clone(),
                )
            });
        Ok(Self {
            schema_version: CURRENT_DESCRIPTOR_SCHEMA_VERSION,
            loader_key: loader_key(instance_id, worker_id, version_id),
            created_at_ms,
            compatibility_date,
            compatibility_flags,
            resource_limits,
            content_kind,
            artifact_sha256,
            artifact_schema_version,
            main_module,
            ordered_modules,
            assets,
            canonical_vars,
            secret_revisions,
            binding_descriptors,
            queue_binding_descriptors,
            workflow_binding_descriptors,
            service_descriptors,
            cache_policy,
            builtin_binding_descriptors,
            container_declarations: Vec::new(),
        })
    }

    /// Canonical JSON bytes used as the hash input.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        if self.schema_version != CURRENT_DESCRIPTOR_SCHEMA_VERSION {
            return Err(binding_invariant());
        }
        serde_json::to_vec(self).map_err(|_| {
            PlatformError::new(
                ErrorCode::VersionInvariantViolation,
                "WorkerCode descriptor could not be canonicalized",
            )
        })
    }

    /// SHA-256 of the canonical descriptor.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

/// Construct the immutable logical loader key.
#[must_use]
pub fn loader_key(instance_id: InstanceId, worker_id: WorkerId, version_id: VersionId) -> String {
    format!("{instance_id}/{worker_id}/{version_id}")
}

/// Strictly parse a loader key without percent decoding or alternate forms.
pub fn parse_loader_key(key: &str) -> Result<(InstanceId, WorkerId, VersionId), PlatformError> {
    let mut parts = key.split('/');
    let instance = parts.next().ok_or_else(invalid_key)?;
    let worker = parts.next().ok_or_else(invalid_key)?;
    let version = parts.next().ok_or_else(invalid_key)?;
    if parts.next().is_some() || key.contains('%') {
        return Err(invalid_key());
    }
    Ok((
        InstanceId::from_str(instance).map_err(|_| invalid_key())?,
        WorkerId::from_str(worker).map_err(|_| invalid_key())?,
        VersionId::from_str(version).map_err(|_| invalid_key())?,
    ))
}

fn invalid_key() -> PlatformError {
    PlatformError::new(
        ErrorCode::VersionInvariantViolation,
        "loader key is not the canonical three-ID form",
    )
}

fn binding_invariant() -> PlatformError {
    PlatformError::new(
        ErrorCode::VersionInvariantViolation,
        "binding descriptor invariant failed",
    )
}
