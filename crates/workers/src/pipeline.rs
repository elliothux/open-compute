//! Immutable version creation pipeline.

#[path = "pipeline/bindings.rs"]
mod binding_preparation;
#[path = "pipeline/products.rs"]
mod products;
#[path = "pipeline/runtime_features.rs"]
mod runtime_features;
#[path = "pipeline/validation.rs"]
mod validation;
use binding_preparation::PreparedBindings;
use validation::{invariant, request_fingerprint};
pub(crate) use validation::{
    stable_validation_code, validate_binding_set, validate_idempotency_key,
    validate_injection_module_collisions, validate_secret_set, validate_service_set,
};

pub(crate) use open_compute_storage::worker_repository::idempotency_ref_id;
use products::{prepare_cron_config, validate_product_counts};
use runtime_features::{
    map_asset_store_error, prepare_runtime_features, validate_asset_content, validate_compatibility,
};

use crate::assets::{RunWorkerFirst, VersionAssets};
use crate::bundle::{
    BundleLimits, CanonicalBundle, StagedBundle, WORKER_BUNDLE_SCHEMA_VERSION, WorkerBundleManifest,
};
use crate::descriptor::{
    BindingDescriptorV1, BuiltinBindingDescriptorKindV1, BuiltinBindingDescriptorV1,
    CacheEntrypointPolicyV1, CachePolicyDescriptorV1, QueueProducerBindingDescriptorV1,
    SYSTEM_MODULE_PREFIX, SecretDescriptor, ServiceDescriptor, WorkerCodeDescriptor,
    ciphertext_sha256,
};
use crate::environment::{MAX_VARIABLE_BYTES, MAX_VARIABLES, canonicalize_vars, validate_env_name};
use crate::worker_loader::{version_has_worker_loader, worker_loader_generation_prefix};
use bytes::Bytes;
use futures::stream;
use open_compute_artifacts::ArtifactStore;
use open_compute_core::{
    BindingId, BindingKind, CanonicalBindingConfig, CanonicalPermissions, CronActivationId,
    CronSchedule, ErrorCode, InstanceId, PlatformError, QueueConsumerId, QueueId, RequestId,
    ResourceId, ResourceState, SecretBytes, SecretString, StartupId, VersionId, WorkerId,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::assets::{NewVersionAssets, NewVersionObjectRef, VersionObjectKind};
use open_compute_storage::bindings::{BindingRepository, NewVersionBinding};
use open_compute_storage::cron::{CRON_PARSER_VERSION, NewCronConfig, NewCronDeclaration};
use open_compute_storage::durable_objects::{DurableObjectMigrationPlan, DurableObjectRepository};
use open_compute_storage::queue_consumers::{
    NewQueueConsumerDeclaration, QueueConsumerConfig, QueueConsumerRepository,
};
use open_compute_storage::queues::{
    NewQueueProducerBinding, QueueAvailability, QueueRepository, QueueState,
};
use open_compute_storage::resources::ResourceRepository;
use open_compute_storage::runtime_features::{
    BuiltinBindingKind, VersionBuiltinBindingRecord, VersionCachePolicyRecord,
};
use open_compute_storage::services::NewVersionService;
use open_compute_storage::worker_repository::{
    DeploymentRecord, DeploymentSource, EffectiveResourceLimits, IdempotencyReservation,
    NewVersion, StoredVersionSecret, VersionContentKind, VersionRecord, VersionState,
    WorkerObservabilityPatch, WorkerRepository,
};
use open_compute_storage::workflows::{
    WorkflowDefinitionReservation, WorkflowRepository, WorkflowTarget,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;
use zeroize::Zeroize;

const MAX_BINDINGS: usize = 64;
const IDEMPOTENCY_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const DEFAULT_MAX_QUEUE_CONSUMER_CONCURRENCY: u32 = 32;
const MAX_QUEUE_CONSUMERS_PER_VERSION: usize = 64;
const MAX_CRONS_PER_VERSION: usize = 100;

/// Control-plane request for one immutable version resource binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionBindingInput {
    /// Static product kind expected by the adapter.
    #[serde(rename = "type")]
    pub kind: BindingKind,
    /// Existing ready resource identity. Display names are never accepted.
    pub id: ResourceId,
    /// Method capability set; defaults to read/write for product compatibility.
    #[serde(default)]
    pub permissions: CanonicalPermissions,
    /// Capability-version-one product configuration.
    #[serde(default)]
    pub config: CanonicalBindingConfig,
}

/// Control-plane declaration for one dynamic same-instance Service binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionServiceInput {
    /// Existing logical Worker or configured local-extension target.
    pub target: open_compute_storage::services::ServiceTarget,
    /// Optional named `WorkerEntrypoint` export.
    #[serde(default)]
    pub entrypoint: Option<String>,
    /// Optional deployer-authenticated JSON object delivered to the target as `ctx.props`.
    #[serde(default)]
    pub props: Option<serde_json::Value>,
}

/// Automatic response-cache policy on the default or a named Worker entrypoint.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionCachePolicyInput {
    /// Whether automatic response caching is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Whether automatic entries are shared across version versions.
    #[serde(default)]
    pub cross_version_cache: bool,
}

/// Version-wide automatic-cache configuration and named-entrypoint overrides.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionCacheInput {
    /// Default export policy.
    #[serde(flatten)]
    pub default: VersionCachePolicyInput,
    /// Named Worker entrypoint policy overrides.
    #[serde(default)]
    pub entrypoints: BTreeMap<String, VersionCachePolicyInput>,
}

/// One platform-provided Images binding declaration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionImagesInput {
    /// Tenant environment binding name.
    pub binding: String,
}

/// One standard Workers AI binding declaration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionAiInput {
    /// Tenant environment binding name.
    pub binding: String,
}

/// One immutable version Version Metadata binding declaration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionVersionMetadataInput {
    /// Tenant environment binding name.
    pub binding: String,
    /// Optional application-supplied immutable release tag.
    #[serde(default)]
    pub tag: Option<String>,
}

/// Service-worker global backed by one immutable multipart module part.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionModuleBindingInput {
    /// Exact canonical bundle module name.
    pub module: String,
    /// Exact global representation emitted by fixed Wrangler.
    pub kind: ModuleBindingKind,
}

/// Supported service-worker multipart global representations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleBindingKind {
    /// Compile bytes as a `WebAssembly.Module`.
    WasmModule,
    /// Decode bytes as UTF-8 text.
    TextBlob,
    /// Expose bytes as an `ArrayBuffer`.
    DataBlob,
}

/// Platform-provided runtime capabilities frozen with one version.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionRuntimeFeatures {
    /// Immutable compatibility date passed to the tenant isolate.
    #[serde(default = "default_compatibility_date")]
    pub compatibility_date: String,
    /// Immutable compatibility flags passed to the tenant isolate.
    #[serde(default)]
    pub compatibility_flags: Vec<String>,
    /// Validated, fully materialized Standard resource limits.
    #[serde(default = "EffectiveResourceLimits::standard_defaults")]
    pub limits: EffectiveResourceLimits,
    /// Immutable closed Cloudflare Version annotations.
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    /// Automatic response-cache policy.
    #[serde(default)]
    pub cache: VersionCacheInput,
    /// Native Dynamic Worker Loader binding names, frozen with this version.
    #[serde(default)]
    pub worker_loaders: Vec<String>,
    /// Browser Run binding names frozen with this version.
    #[serde(default)]
    pub browsers: Vec<String>,
    /// Immutable Container namespace declarations.
    #[serde(default)]
    pub containers: Vec<open_compute_storage::containers::VersionContainerDeclaration>,
    /// Optional Workers AI binding exposing the Markdown Conversion subset.
    #[serde(default)]
    pub ai: Option<VersionAiInput>,
    /// Optional local Images binding.
    #[serde(default)]
    pub images: Option<VersionImagesInput>,
    /// Optional frozen Version Metadata binding.
    #[serde(default)]
    pub version_metadata: Option<VersionVersionMetadataInput>,
    /// Service-worker module globals keyed by tenant binding name.
    #[serde(default)]
    pub module_bindings: BTreeMap<String, VersionModuleBindingInput>,
}

impl Default for VersionRuntimeFeatures {
    fn default() -> Self {
        Self {
            compatibility_date: default_compatibility_date(),
            compatibility_flags: Vec::new(),
            limits: EffectiveResourceLimits::standard_defaults(),
            annotations: BTreeMap::new(),
            cache: VersionCacheInput::default(),
            worker_loaders: Vec::new(),
            browsers: Vec::new(),
            containers: Vec::new(),
            ai: None,
            images: None,
            version_metadata: None,
            module_bindings: BTreeMap::new(),
        }
    }
}

fn default_compatibility_date() -> String {
    String::new()
}

/// Immutable Queue push-consumer declaration supplied with a version.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueConsumerInput {
    /// Existing ready source Queue identity.
    pub queue: QueueId,
    /// Optional named `WorkerEntrypoint` export.
    #[serde(default)]
    pub entrypoint: Option<String>,
    /// Delivery and retry policy.
    #[serde(flatten)]
    pub config: QueueConsumerConfig,
    /// Optional ready dead-letter Queue in the same instance.
    #[serde(default)]
    pub dead_letter_queue: Option<QueueId>,
}

/// Candidate identity passed to the real runtime validator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationCandidate {
    /// Instance identity.
    pub instance_id: InstanceId,
    /// Worker identity.
    pub worker_id: WorkerId,
    /// Immutable version identity.
    pub version_id: VersionId,
    /// Stored descriptor digest expected before loader get.
    pub worker_code_sha256: [u8; 32],
}

/// Generation proof and optional runtime work lease held across deployment commit.
pub struct DeploymentAdmission {
    startup_id: StartupId,
    _lease: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for DeploymentAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeploymentAdmission")
            .field("startup_id", &self.startup_id)
            .field("has_lease", &self._lease.is_some())
            .finish()
    }
}

impl DeploymentAdmission {
    /// Construct an admission token retaining a generation-scoped work lease.
    #[must_use]
    pub fn new(startup_id: StartupId, lease: Box<dyn std::any::Any + Send + Sync>) -> Self {
        Self {
            startup_id,
            _lease: Some(lease),
        }
    }

    /// Construct an unleased admission token for stateless/mock validators.
    #[must_use]
    pub const fn without_lease(startup_id: StartupId) -> Self {
        Self {
            startup_id,
            _lease: None,
        }
    }

    /// Running runtime generation observed during admission.
    #[must_use]
    pub const fn startup_id(&self) -> StartupId {
        self.startup_id
    }
}

/// Runtime validation boundary implemented by the workerd transport.
pub trait RuntimeValidator: Send + Sync + 'static {
    /// Parse/link/initialize the candidate without invoking tenant fetch.
    fn validate(
        &self,
        candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>>;

    /// Revalidate a deployment candidate and return the exact running generation proof.
    fn validate_deployment(
        &self,
        candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<StartupId, PlatformError>> + Send + '_>>;

    /// Revalidate a deployment candidate while retaining a runtime work lease through commit.
    fn validate_deployment_guarded(
        &self,
        candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<DeploymentAdmission, PlatformError>> + Send + '_>> {
        Box::pin(async move {
            self.validate_deployment(candidate)
                .await
                .map(DeploymentAdmission::without_lease)
        })
    }

    /// Current running generation, when the production validator is generation-aware.
    fn current_generation(&self) -> Option<StartupId>;

    /// Fence one Worker or route-generation prefix in the native Loader factory.
    fn revoke_worker_loader_prefix(
        &self,
        _prefix: String,
        _expected_generation: StartupId,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async {
            Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "native Worker Loader revocation is unavailable",
            ))
        })
    }

    /// Restart the runtime after a failed commit leaves an irreversible native Loader fence.
    fn recover_worker_loader_revocation(
        &self,
        _generation: StartupId,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async {
            Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "native Worker Loader recovery is unavailable",
            ))
        })
    }

    /// Probe a named export without invoking the tenant handler.
    fn validate_entrypoint(
        &self,
        _candidate: ValidationCandidate,
        _entrypoint: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async {
            Err(PlatformError::new(
                ErrorCode::EntrypointNotFound,
                "runtime validator cannot prove the named entrypoint",
            ))
        })
    }

    /// Prove that a candidate exports a constructible Durable Object class.
    fn validate_durable_object_class(
        &self,
        _candidate: ValidationCandidate,
        _class_name: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async {
            Err(PlatformError::new(
                ErrorCode::DoClassNotFound,
                "runtime validator cannot prove the Durable Object class",
            ))
        })
    }

    /// Prove that a frozen Workflow target exports a constructible Workflow class.
    fn validate_workflow(
        &self,
        _target: WorkflowTarget,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async {
            Err(PlatformError::new(
                ErrorCode::WorkflowRuntimeUnavailable,
                "runtime validator cannot prove the Workflow class",
            ))
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "pipeline/test_validator.rs"]
mod test_validator;

/// Secret-safe version request. Debug redacts secret values.
#[derive(Clone, Debug)]
pub struct CreateVersionRequest {
    /// Instance boundary.
    pub instance_id: InstanceId,
    /// Parent Worker.
    pub worker_id: WorkerId,
    /// Required control idempotency key.
    pub idempotency_key: String,
    /// Explicit Worker/Assets version content union.
    pub content: VersionContent,
    /// JSON-compatible vars.
    pub vars: BTreeMap<String, serde_json::Value>,
    /// Write-only UTF-8 secrets.
    pub secrets: BTreeMap<String, SecretString>,
    /// Immutable resource bindings keyed by tenant environment name.
    pub bindings: BTreeMap<String, VersionBindingInput>,
    /// Immutable Service declarations keyed by tenant environment name.
    pub services: BTreeMap<String, VersionServiceInput>,
    /// Platform-provided runtime capabilities.
    pub runtime_features: VersionRuntimeFeatures,
    /// Immutable Queue push-consumer declarations.
    pub queue_consumers: Vec<QueueConsumerInput>,
    /// Exact Cron set for the Worker's scheduled handler.
    pub crons: Vec<String>,
    /// Create a 100-percent Deployment only after runtime validation succeeds.
    pub deployment_source: Option<DeploymentSource>,
    /// Script-level observability fields committed only when this request deploys.
    pub observability: Option<WorkerObservabilityPatch>,
    /// Audit request identity.
    pub request_id: RequestId,
    /// Current wall-clock milliseconds.
    pub now_ms: i64,
}

/// Canonical version artifact supplied in memory, already validated, or as a verified staging file.
#[derive(Clone, Debug)]
pub enum VersionBundle {
    /// Bounded convenience input used by library callers and small tests; parsed and verified.
    Bytes(Vec<u8>),
    /// Already-constructed canonical bundle handed directly from the upload parser.
    Canonical(CanonicalBundle),
    /// Incrementally verified private staging file used by the HTTP upload path.
    Staged(StagedBundle),
}

/// Authoritative version content; assets-only never fabricates a Worker bundle.
#[derive(Clone, Debug)]
pub enum VersionContent {
    /// Executable Worker with optional static assets.
    Worker {
        /// Canonical Worker bundle.
        bundle: VersionBundle,
        /// Optional static assets frozen with the code.
        assets: Option<VersionAssets>,
    },
    /// Static assets without executable tenant code.
    AssetsOnly {
        /// Required immutable static assets.
        assets: VersionAssets,
    },
}

impl From<Vec<u8>> for VersionBundle {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl From<CanonicalBundle> for VersionBundle {
    fn from(value: CanonicalBundle) -> Self {
        Self::Canonical(value)
    }
}

#[derive(Clone, Debug)]
enum PreparedBundle {
    Memory(CanonicalBundle),
    Staged(StagedBundle),
}

#[derive(Clone, Debug)]
pub(super) struct PreparedAssets {
    pub(super) manifest: crate::assets::ValidatedAssetManifest,
    pub(super) routing: crate::assets::ValidatedAssetRoutingConfig,
}

impl PreparedAssets {
    fn prepare(assets: VersionAssets) -> Result<Self, PlatformError> {
        let manifest = assets.manifest.into_validated()?;
        let routing = assets.routing.into_validated()?;
        Ok(Self { manifest, routing })
    }
}

#[derive(Clone, Debug)]
enum PreparedContent {
    Worker {
        bundle: PreparedBundle,
        assets: Option<PreparedAssets>,
    },
    AssetsOnly {
        assets: PreparedAssets,
    },
}

impl PreparedContent {
    #[cfg(test)]
    fn prepare(input: &VersionContent, limits: BundleLimits) -> Result<Self, PlatformError> {
        Self::prepare_owned(input.clone(), limits)
    }

    fn prepare_owned(input: VersionContent, limits: BundleLimits) -> Result<Self, PlatformError> {
        match input {
            VersionContent::Worker { bundle, assets } => Ok(Self::Worker {
                bundle: PreparedBundle::prepare_owned(bundle, limits)?,
                assets: assets.map(PreparedAssets::prepare).transpose()?,
            }),
            VersionContent::AssetsOnly { assets } => Ok(Self::AssetsOnly {
                assets: PreparedAssets::prepare(assets)?,
            }),
        }
    }

    const fn kind(&self) -> VersionContentKind {
        match self {
            Self::Worker { .. } => VersionContentKind::Worker,
            Self::AssetsOnly { .. } => VersionContentKind::AssetsOnly,
        }
    }

    const fn bundle(&self) -> Option<&PreparedBundle> {
        match self {
            Self::Worker { bundle, .. } => Some(bundle),
            Self::AssetsOnly { .. } => None,
        }
    }

    const fn assets(&self) -> Option<&PreparedAssets> {
        match self {
            Self::Worker { assets, .. } => assets.as_ref(),
            Self::AssetsOnly { assets } => Some(assets),
        }
    }

    fn take_assets(&mut self) -> Option<PreparedAssets> {
        match self {
            Self::Worker { assets, .. } => assets.take(),
            Self::AssetsOnly { assets } => Some(assets.clone()),
        }
    }

    fn admission_bytes(&self) -> Result<u64, PlatformError> {
        let manifest_size = self
            .assets()
            .map_or(0, |assets| assets.manifest.canonical_bytes().len() as u64);
        self.bundle()
            .map(PreparedBundle::admission_bytes)
            .transpose()?
            .unwrap_or(64 * 1024)
            .checked_add(manifest_size)
            .ok_or_else(invariant)
    }
}

impl PreparedBundle {
    #[cfg(test)]
    fn prepare(input: &VersionBundle, limits: BundleLimits) -> Result<Self, PlatformError> {
        Self::prepare_owned(input.clone(), limits)
    }

    fn prepare_owned(input: VersionBundle, limits: BundleLimits) -> Result<Self, PlatformError> {
        match input {
            VersionBundle::Bytes(bytes) => CanonicalBundle::parse(bytes, limits).map(Self::Memory),
            VersionBundle::Canonical(bundle) => {
                bundle.validate_limits(limits)?;
                Ok(Self::Memory(bundle))
            }
            VersionBundle::Staged(bundle) => Ok(Self::Staged(bundle)),
        }
    }

    fn admission_bytes(&self) -> Result<u64, PlatformError> {
        match self {
            Self::Memory(_) => self.size()?.checked_add(64 * 1024).ok_or_else(invariant),
            Self::Staged(_) => Ok(64 * 1024),
        }
    }

    fn manifest(&self) -> &WorkerBundleManifest {
        match self {
            Self::Memory(bundle) => bundle.manifest(),
            Self::Staged(bundle) => bundle.manifest(),
        }
    }

    fn sha256(&self) -> [u8; 32] {
        match self {
            Self::Memory(bundle) => bundle.sha256(),
            Self::Staged(bundle) => bundle.sha256(),
        }
    }

    fn size(&self) -> Result<u64, PlatformError> {
        match self {
            Self::Memory(bundle) => u64::try_from(bundle.bytes().len()).map_err(|_| {
                PlatformError::new(ErrorCode::BundleTooLarge, "bundle size exceeds u64")
            }),
            Self::Staged(bundle) => Ok(bundle.size()),
        }
    }

    async fn store(
        &self,
        artifacts: &ArtifactStore,
    ) -> Result<open_compute_artifacts::ArtifactRef, PlatformError> {
        let digest = hex::encode(self.sha256());
        let size = self.size()?;
        match self {
            Self::Memory(bundle) => {
                let body = bundle.bytes_shared();
                artifacts
                    .put_verified(
                        stream::once(async move { Ok::<Bytes, std::io::Error>(body) }),
                        &digest,
                        size,
                    )
                    .await
            }
            Self::Staged(bundle) => {
                artifacts
                    .put_verified_file(bundle.path(), &digest, size)
                    .await
            }
        }
    }
}

/// Successful creation response persisted for idempotent replay.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateVersionResult {
    /// Created version.
    pub version: VersionRecord,
    /// Deployment created by the same operation, if requested.
    pub deployment: Option<DeploymentRecord>,
}

/// New result or exact persisted response bytes for replay.
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the enum owns one bounded request without an extra allocation"
)]
pub enum CreateVersionOutcome {
    /// Pipeline ran and produced a new immutable version.
    Applied(CreateVersionResult),
    /// Same idempotency fingerprint already completed.
    Replay(Vec<u8>),
}

mod controller;

pub use controller::VersionController;

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
