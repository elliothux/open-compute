//! Foundation types for the Open Compute platform.
//!
//! This crate is dependency-light and contains no storage adapter, runtime, or CLI
//! behavior. Later crates consume these contracts without resolving secrets at
//! parse time.

pub mod admission;
pub mod capability;
pub mod clock;
pub mod config;
pub mod containers;
pub mod cron;
pub mod durable_objects;
pub mod error;
pub mod health;
pub mod ids;
pub mod instance_id;
pub mod operator_proxy;
pub mod redact;
pub mod release_identity;
pub mod resource;
pub mod scheduler;
pub mod secret;
pub mod snapshot_manifest;
pub mod target;
pub mod workflow;

pub use admission::{
    AdmissionReservation, AdmissionReservations, AdmissionSnapshotV1, OperationClass, PlatformMode,
};
pub use capability::{
    CapabilityInventoryV1, CapabilityMemberV1, CapabilityStatus, CfCapabilitiesV1,
    CfCapabilityItemV1, CompatibilityFeatureV1, CompatibilityImplicationV1,
    InterfaceCapabilityStatus, LegacyManagementRouteV1, ManagementApiCapabilitiesV1,
    ManagementApiMethod, ManagementApiRequestMediaType, ManagementApiRouteV1,
    ObservabilityCapabilityItemV1, PlatformCapabilitiesV1, ProductCapabilityV1, ProductKind,
    RuntimeCapabilityV1, RuntimeCompatibilityV1, SystemWorkerCompatibilityV1, TypeSourceIdentityV1,
    WorkersObservabilityCapabilitiesV1,
};
pub use clock::{Clock, SystemClock};
pub use config::{
    AiAuthConfig, AiBackendConfig, AiBackendProtocol, AiConfig, AiEmbeddingMetric,
    AiEmbeddingModelConfig, AiEmbeddingProfileConfig, AiGenerationCapability,
    AiGenerationModelConfig, AiRerankingModelConfig, AiSourceProviderConfig, AiTokenizer,
    AiTokenizerArtifactConfig, AiTokenizerConfig, AiVlmModelConfig, ArtifactsConfig,
    BrowserBackendConfig, BrowserConfig, CacheConfig, CaddyFileConfig, ContainersConfig, D1Config,
    DaemonExternalIngressConfig, DaemonGatewayConfig, DaemonServerConfig, DataConfig,
    DocumentParserConfig, DurableObjectsConfig, ExternalIngressConfig, ExternalOrigin,
    ExternalScheme, GatewayDnsRecord, GatewayDnsRecordKind, HardeningConfig, ImagesConfig,
    InstanceAuthConfig, InstanceMetadataConfig, KvConfig, LocalExtensionConfig,
    LocalObjectStorageConfig, LogFormat, LogLevel, LoggingConfig, MetricsConfig,
    ObjectStorageConfig, ObjectStorageKind, PlatformConfig, PrivateHttpGrant,
    PrivateHttpServiceConfig, PublicDomainConfig, PublicGatewayConfig, QueuesConfig, R2Config,
    ResolvedEmbeddingModelContract, ResolvedTokenizerContract, ResolvedVlmModelContract,
    ResponseCacheConfig, RuntimeConfig, S3Config, SchedulerConfig, SchedulerPoolConfig,
    SchedulerPoolsConfig, SecretReference, WorkersConfig, validate_bootstrap_config_path,
    validate_bootstrap_env_file_path, validate_cdp_url, validate_external_hostname,
    validate_local_extension_name,
};
pub use cron::CronSchedule;
pub use durable_objects::{
    DURABLE_OBJECT_ID_BYTES, DURABLE_OBJECT_NAME_MAX_BYTES, DURABLE_OBJECT_NAMESPACE_PREFIX_BYTES,
    DurableObjectId, DurableObjectState, durable_object_namespace_prefix,
};
pub use error::{ErrorCode, PlatformError, ReadinessReason};
pub use health::{ComponentHealth, ComponentName, ComponentState, PlatformStatus};
pub use ids::{
    ArtifactRepoId, ArtifactTokenId, BindingId, CronActivationId, CronRunId, DeploymentId,
    QueueBatchId, QueueConsumerId, QueueId, QueueMessageId, RequestId, ResourceId, StartupId,
    VersionId, VersionUploadId, WorkerId, WorkflowId, WorkflowInstanceId, WorkflowOperationId,
    WorkflowVersionId,
};
pub use instance_id::{INSTANCE_ID_LEN, InstanceId, InstanceName, InstanceSelector};
pub use operator_proxy::{OperatorProxy, OperatorProxyDecision, OperatorProxyPolicy};
pub use redact::Redactor;
pub use release_identity::{PlatformReleaseIdentityV1, PlatformReleaseMetadataV1};
pub use resource::{
    BindingKind, CanonicalBindingConfig, CanonicalPermissions, ResourceAvailability, ResourceState,
};
#[cfg(any(test, feature = "test-support"))]
pub use scheduler::{DeterministicSchedulerClock, SchedulerFaultPoint};
pub use scheduler::{
    SchedulerClock, SchedulerKind, SchedulerPoolState, SchedulerSleep, SystemSchedulerClock,
    WorkloadSummary, unix_time_ms, wall_time_ms,
};
pub use secret::{SecretBytes, SecretString};
pub use snapshot_manifest::{
    PlatformSnapshotManifestV1, SnapshotFileRole, SnapshotFileV1, SnapshotImmutableReferenceV1,
    SnapshotTotalsV1, valid_restore_path,
};
pub use target::{TargetApiBaseUrl, TargetName};
pub use workflow::{WorkflowCronSchedule, WorkflowFence, WorkflowToken, WorkflowsConfig};

#[cfg(any(test, feature = "test-support"))]
pub use clock::DeterministicClock;
