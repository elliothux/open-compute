//! P0.2 Workers control/data-plane contracts.

pub mod ai_search;
pub mod assets;
pub mod bundle;
pub mod d1;
pub mod descriptor;
pub mod durable_objects;
pub mod environment;
pub mod kv;
pub mod pins;
pub mod pipeline;
pub mod python_artifact;
pub mod queue_lifecycle;
mod r2;
pub mod resource_lifecycle;
pub mod resource_pins;
pub mod runtime_source;
pub mod upgrade;
pub mod vectorize;
pub mod workflows;
pub use workflows::{
    WorkflowController, WorkflowCreateInput, WorkflowEventInput, WorkflowReconcileCursor,
    WorkflowStatus,
};

pub use ai_search::{
    AiSearchInstanceResourceDriver, AiSearchInstanceSpec, AiSearchManualSourceSpec,
    AiSearchNamespaceResourceDriver, AiSearchR2SourceSpec,
};
pub use assets::{
    AssetEntryV1, AssetHeaderOperation, AssetHeaderRule, AssetManifestV1, AssetRedirectRule,
    AssetRequest, AssetResponsePlan, AssetRoutingConfigV1, HtmlHandling, MAX_ASSET_FILE_BYTES,
    MAX_ASSET_FILES, MAX_ASSET_MANIFEST_BYTES, MAX_ASSET_ROUTING_RULES, MAX_ASSET_TOTAL_BYTES,
    NotFoundHandling, RunWorkerFirst, ValidatedAssetManifest, ValidatedAssetRoutingConfig,
    VersionAssets, plan_asset_response, plan_asset_response_validated, validate_asset_path,
};

pub use bundle::{
    BundleLimits, CanonicalBundle, ModuleInput, ModuleManifest, ModuleType, StagedBundle,
    WorkerBundleManifest,
};
pub use d1::D1ResourceDriver;
pub use descriptor::{
    AssetDescriptorV1, BindingDescriptorV1, BuiltinBindingDescriptorKindV1,
    BuiltinBindingDescriptorV1, CURRENT_DESCRIPTOR_SCHEMA_VERSION, CacheEntrypointPolicyV1,
    CachePolicyDescriptorV1, LegacyDescriptorSource, LegacyLoaderFormat,
    QueueProducerBindingDescriptorV1, SYSTEM_MODULE_PREFIX, SecretDescriptor, ServiceDescriptor,
    WorkerCodeDescriptor, ciphertext_sha256, loader_key, parse_loader_key,
    system_worker_manifest_sha256,
};
pub use durable_objects::DurableObjectResourceDriver;
pub use environment::{MAX_VARIABLE_BYTES, MAX_VARIABLES, canonicalize_vars, validate_env_name};
pub use kv::KvResourceDriver;
pub use pins::{VersionPin, VersionPins};
pub use pipeline::{
    CreateVersionOutcome, CreateVersionRequest, CreateVersionResult, DeploymentAdmission,
    ModuleBindingKind, QueueConsumerInput, RuntimeValidator, ValidationCandidate, VersionAiInput,
    VersionBindingInput, VersionBundle, VersionCacheInput, VersionCachePolicyInput, VersionContent,
    VersionController, VersionImagesInput, VersionModuleBindingInput, VersionRuntimeFeatures,
    VersionServiceInput, VersionVersionMetadataInput,
};
pub use python_artifact::{PythonPreparedStatus, assess_python_prepared};
pub use queue_lifecycle::{
    CreateQueueOutcome, CreateQueueRequest, CreateQueueResult, DeleteQueueResult, QueueController,
};
#[cfg(any(test, feature = "test-support"))]
pub use r2::R2ResourceDriver;
pub use r2::{CreateR2BucketRequest, R2Controller};
pub use resource_lifecycle::{
    CreateResourceOutcome, CreateResourceRequest, CreateResourceResult, ReconcileOutcome,
    ResourceController, ResourceDriver, ResourceHealth,
};
pub use resource_pins::{ResourcePin, ResourcePins};
pub use runtime_source::{
    DurableObjectFacadeIdentity, RuntimeAssetBinding, RuntimeAssets, RuntimeBinding,
    RuntimeBuiltinBinding, RuntimeCachePolicy, RuntimeModule, RuntimeObservabilityIdentity,
    RuntimePayload, RuntimeQueueBinding, RuntimeScheduledTarget, RuntimeScope,
    RuntimeServiceBinding, RuntimeSnapshot, RuntimeSource, RuntimeVersionMetadataBinding,
    is_loader_schema_compatible, validate_version_runtime_compatibility,
};
pub use upgrade::{
    LegacyConversionError, VerifiedVersionConversion, VersionConversionInput,
    verify_and_plan_db_version_conversion, verify_and_plan_snapshot_conversion,
};
pub use vectorize::{VectorizeIndexSpec, VectorizeResourceDriver};
mod worker_loader;
pub use worker_loader::{
    RuntimeWorkerLoaderBinding, version_has_worker_loader, worker_loader_generation_prefix,
    worker_loader_namespace_key, worker_loader_namespace_prefix,
};

#[cfg(test)]
mod tests;
