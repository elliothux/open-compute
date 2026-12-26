//! Typed records, enums, and inputs for P29 deploy operations, Git push intents, Deploy Hooks, and Workers Builds.

use open_compute_core::{
    ArtifactRepoId, ErrorCode, InstanceId, PlatformError, VersionId, WorkerId,
};
use serde::{Deserialize, Serialize};

/// Lifecycle state of one P29.1 deploy operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployOperationState {
    /// Operation planned and recorded before executing mutations.
    Planned,
    /// Operation is currently executing resource creation or upload.
    Running,
    /// Operation published a Worker version and completed.
    Succeeded,
    /// Operation failed with an error code.
    Failed,
    /// Provably created resources from a failed operation have been cleaned up.
    CleanedUp,
}

impl DeployOperationState {
    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "planned" => Ok(Self::Planned),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cleaned_up" => Ok(Self::CleanedUp),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored deploy operation state is invalid",
            )),
        }
    }
}

/// One resource created during a P29.1 deploy operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CreatedResourceRecord {
    /// Platform resource kind (for example `kv_namespace`, `d1_database`, `r2_bucket`, `queue`, `worker`).
    pub kind: String,
    /// Stable platform resource identifier.
    pub resource_id: String,
    /// Human-readable resource or Worker name.
    pub name: String,
    /// Whether this operation provably created the resource (eligible for cleanup on failure).
    pub provably_created: bool,
}

/// Persisted P29.1 deploy operation record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeployOperationRecord {
    /// Idempotent operation identifier.
    pub operation_id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Canonical remote source URL.
    pub source_url: String,
    /// Exact 40-character lowercase Git commit OID.
    pub commit_oid: String,
    /// Normalized repository subdirectory (`""` for root).
    pub subdir: String,
    /// Target Worker script name.
    pub script_name: String,
    /// Current operation lifecycle state.
    pub state: DeployOperationState,
    /// Resources recorded during this operation.
    pub created_resources: Vec<CreatedResourceRecord>,
    /// Published Worker version when succeeded.
    pub version_id: Option<VersionId>,
    /// Stable error code when failed.
    pub error_code: Option<String>,
    /// Creation timestamp in milliseconds since Unix epoch.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds since Unix epoch.
    pub updated_at_ms: i64,
}

/// Input to begin or idempotently resume a P29.1 deploy operation.
#[derive(Clone, Debug)]
pub struct NewDeployOperation<'a> {
    /// Idempotent operation identifier.
    pub operation_id: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Canonical remote source URL.
    pub source_url: &'a str,
    /// Exact 40-character lowercase Git commit OID.
    pub commit_oid: &'a str,
    /// Normalized repository subdirectory (`""` for root).
    pub subdir: &'a str,
    /// Target Worker script name.
    pub script_name: &'a str,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Lifecycle state of an Artifacts Git push intent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushIntentState {
    /// Recorded before the bare-repo ref update; awaiting commit or reconciliation.
    Pending,
    /// Bare-repo ref update confirmed and outbox events enqueued.
    Committed,
    /// Outcome could not be proven; new deploys for this ref are paused.
    Paused,
}

impl PushIntentState {
    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "pending" => Ok(Self::Pending),
            "committed" => Ok(Self::Committed),
            "paused" => Ok(Self::Paused),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored push intent state is invalid",
            )),
        }
    }
}

/// Downstream consumer kind for an Artifacts push outbox event.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxTargetKind {
    /// Trigger a Workers Build job.
    Build,
    /// Enqueue a message to a Queue subscription.
    Queue,
    /// Start a Workflow subscription.
    Workflow,
}

impl OutboxTargetKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Queue => "queue",
            Self::Workflow => "workflow",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "build" => Ok(Self::Build),
            "queue" => Ok(Self::Queue),
            "workflow" => Ok(Self::Workflow),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored outbox target kind is invalid",
            )),
        }
    }
}

/// Delivery state of an Artifacts push outbox event.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxEventState {
    /// Waiting for delivery or retry.
    Pending,
    /// Delivered idempotently by the target consumer.
    Delivered,
    /// Exhausted retry budget.
    DeadLetter,
}

impl OutboxEventState {
    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "pending" => Ok(Self::Pending),
            "delivered" => Ok(Self::Delivered),
            "dead_letter" => Ok(Self::DeadLetter),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored outbox event state is invalid",
            )),
        }
    }
}

/// Persisted Artifacts push intent record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactPushIntentRecord {
    /// Push intent identifier.
    pub id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Artifact repository ID.
    pub repo_id: ArtifactRepoId,
    /// Repository lifecycle generation observed before the push.
    pub repo_generation: i64,
    /// Full Git ref name (for example `refs/heads/main`).
    pub ref_name: String,
    /// Expected old 40-hex OID (or zero OID for new ref).
    pub old_oid: String,
    /// Target new 40-hex OID (or zero OID for ref deletion).
    pub new_oid: String,
    /// Current intent state.
    pub state: PushIntentState,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Persisted transactional outbox event created by a committed push intent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactOutboxEventRecord {
    /// Idempotent outbox event ID.
    pub event_id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Source push intent ID.
    pub push_intent_id: String,
    /// Target consumer kind.
    pub target_kind: OutboxTargetKind,
    /// Target identifier (connection ID, queue ID, or workflow ID).
    pub target_ref: String,
    /// Canonical JSON payload for the consumer.
    pub payload_json: String,
    /// Current delivery state.
    pub state: OutboxEventState,
    /// Number of failed delivery attempts so far.
    pub attempts: i64,
    /// Earliest timestamp for the next delivery attempt.
    pub next_retry_at_ms: i64,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Input to record a `pending` push intent before updating the bare Git repository.
#[derive(Clone, Debug)]
pub struct NewPushIntent<'a> {
    /// Push intent identifier.
    pub id: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Artifact repository ID.
    pub repo_id: ArtifactRepoId,
    /// Repository generation observed before the push.
    pub repo_generation: i64,
    /// Full Git ref name.
    pub ref_name: &'a str,
    /// Expected previous 40-hex OID.
    pub old_oid: &'a str,
    /// Target new 40-hex OID.
    pub new_oid: &'a str,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Borrowed input for one outbox event enqueued alongside a push intent commit.
#[derive(Clone, Debug)]
pub struct NewOutboxEvent<'a> {
    /// Idempotent outbox event ID.
    pub event_id: &'a str,
    /// Target consumer kind.
    pub target_kind: OutboxTargetKind,
    /// Target identifier.
    pub target_ref: &'a str,
    /// Canonical JSON payload.
    pub payload_json: &'a str,
}

/// Owned outbox event produced during startup push-intent reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedOutboxEvent {
    /// Idempotent outbox event ID.
    pub event_id: String,
    /// Target consumer kind.
    pub target_kind: OutboxTargetKind,
    /// Target identifier.
    pub target_ref: String,
    /// Canonical JSON payload.
    pub payload_json: String,
}

/// Decision returned by the startup reconciliation probe for a `pending` push intent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PendingIntentResolution {
    /// Bare repository state proves the push landed; commit and enqueue outbox events atomically.
    CommitWithOutbox(Vec<OwnedOutboxEvent>),
    /// Outcome cannot be proven; pause the intent to block new deploys on that ref.
    Pause,
}

/// Summary of startup reconciliation across `pending` push intents.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PushIntentReconcileSummary {
    /// Intents proven committed and atomically transitioned with outbox events.
    pub committed_intents: Vec<ArtifactPushIntentRecord>,
    /// Intents paused because their bare-repository outcome could not be proven.
    pub paused_intents: Vec<ArtifactPushIntentRecord>,
}

/// Persisted Deploy Hook record (stores only the SHA-256 hex digest of its secret token).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeployHookRecord {
    /// Hook identifier.
    pub id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Human-readable hook name.
    pub name: String,
    /// Target branch name.
    pub branch: String,
    /// Lowercase 64-hex SHA-256 digest of the secret token (never plaintext).
    pub token_sha256: String,
    /// Configured per-minute trigger limit.
    pub rate_limit_per_min: i64,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Revocation timestamp in milliseconds when revoked.
    pub revoked_at_ms: Option<i64>,
}

/// Input to create a Deploy Hook with a pre-hashed token digest.
#[derive(Clone, Debug)]
pub struct NewDeployHook<'a> {
    /// Hook identifier.
    pub id: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Human-readable hook name.
    pub name: &'a str,
    /// Target branch name.
    pub branch: &'a str,
    /// Pre-hashed lowercase 64-hex SHA-256 token digest.
    pub token_sha256: &'a str,
    /// Per-minute trigger limit (`1..=10_000`).
    pub rate_limit_per_min: i64,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Result of triggering a Deploy Hook with queued/initializing deduplication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HookTriggerResult {
    /// The newly created or deduplicated active build job.
    pub job: BuildJobRecord,
    /// `true` when an existing `queued` or `initializing` job for this hook was returned.
    pub deduplicated: bool,
}

/// Repository source kind for a Workers Build connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoSourceKind {
    /// Internal Cloudflare Artifacts repository.
    Artifact,
    /// External HTTPS Git remote.
    External,
}

impl RepoSourceKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::External => "external",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "artifact" => Ok(Self::Artifact),
            "external" => Ok(Self::External),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored repository source kind is invalid",
            )),
        }
    }
}

/// Origin trigger kind for a build job or Worker version provenance record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildTriggerKind {
    /// Triggered by `ocd deploy`.
    Cli,
    /// Triggered by an Artifacts Git push.
    Push,
    /// Triggered by a Deploy Hook.
    Hook,
    /// Triggered by an external Git provider webhook.
    Webhook,
    /// Triggered from a starter template.
    Template,
    /// Triggered manually via API or Dashboard.
    Manual,
}

impl BuildTriggerKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Push => "push",
            Self::Hook => "hook",
            Self::Webhook => "webhook",
            Self::Template => "template",
            Self::Manual => "manual",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "cli" => Ok(Self::Cli),
            "push" => Ok(Self::Push),
            "hook" => Ok(Self::Hook),
            "webhook" => Ok(Self::Webhook),
            "template" => Ok(Self::Template),
            "manual" => Ok(Self::Manual),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored build trigger kind is invalid",
            )),
        }
    }
}

/// Lifecycle status of a Workers Build job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildJobStatus {
    /// Queued and awaiting scheduler claim.
    Queued,
    /// Claimed by a runner and resolving/checking out source.
    Initializing,
    /// Executing build/upload steps.
    Running,
    /// Completed and published.
    Succeeded,
    /// Terminated with an error.
    Failed,
    /// Explicitly canceled; late completions are blocked.
    Canceled,
}

impl BuildJobStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Initializing => "initializing",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, PlatformError> {
        match value {
            "queued" => Ok(Self::Queued),
            "initializing" => Ok(Self::Initializing),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "canceled" => Ok(Self::Canceled),
            _ => Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "Stored build job status is invalid",
            )),
        }
    }
}

/// Supported external Git webhook providers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookProvider {
    /// GitHub webhooks.
    Github,
    /// GitLab webhooks.
    Gitlab,
    /// Gitea webhooks.
    Gitea,
    /// Forgejo webhooks.
    Forgejo,
}

impl WebhookProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitlab => "gitlab",
            Self::Gitea => "gitea",
            Self::Forgejo => "forgejo",
        }
    }
}

/// Persisted Workers Build connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildConnectionRecord {
    /// Connection identifier.
    pub id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Repository source kind.
    pub repo_source_kind: RepoSourceKind,
    /// Internal Artifact repository ID when `repo_source_kind == Artifact`.
    pub repo_id: Option<ArtifactRepoId>,
    /// External HTTPS repository URL when `repo_source_kind == External`.
    pub repo_url: Option<String>,
    /// Production branch name.
    pub branch: String,
    /// Repository subdirectory (`""` for root).
    pub subdir: String,
    /// Optional explicit build command.
    pub build_command: Option<String>,
    /// Root directory for build execution (`""` for root).
    pub root_dir: String,
    /// Whether non-production branches create preview routes.
    pub preview_enabled: bool,
    /// Optional SHA-256 hex digest of webhook secret (never plaintext).
    pub webhook_secret_sha256: Option<String>,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Input to create a Workers Build connection.
#[derive(Clone, Debug)]
pub struct NewBuildConnection<'a> {
    /// Connection identifier.
    pub id: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Repository source kind.
    pub repo_source_kind: RepoSourceKind,
    /// Internal Artifact repository ID (required when `Artifact`).
    pub repo_id: Option<ArtifactRepoId>,
    /// External HTTPS repository URL (required when `External`).
    pub repo_url: Option<&'a str>,
    /// Production branch name.
    pub branch: &'a str,
    /// Repository subdirectory.
    pub subdir: &'a str,
    /// Optional build command.
    pub build_command: Option<&'a str>,
    /// Root directory for build execution.
    pub root_dir: &'a str,
    /// Whether non-production branches create preview routes.
    pub preview_enabled: bool,
    /// Optional pre-hashed lowercase 64-hex SHA-256 webhook secret digest.
    pub webhook_secret_sha256: Option<&'a str>,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Persisted lease-fenced Workers Build job.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildJobRecord {
    /// Unique build UUID.
    pub build_uuid: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Optional build connection ID.
    pub connection_id: Option<String>,
    /// Optional Deploy Hook ID that triggered this build.
    pub hook_id: Option<String>,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Origin trigger kind.
    pub trigger_kind: BuildTriggerKind,
    /// Resolved 40-hex commit OID when known.
    pub commit_oid: Option<String>,
    /// Target branch name.
    pub branch: String,
    /// Current build job status.
    pub status: BuildJobStatus,
    /// Current lease owner identity when claimed.
    pub lease_owner: Option<String>,
    /// Lease expiration timestamp in milliseconds.
    pub lease_expires_at_ms: Option<i64>,
    /// Published Worker version ID when succeeded.
    pub version_id: Option<VersionId>,
    /// Associated preview route ID for non-production preview builds.
    pub preview_route_id: Option<String>,
    /// Optional SHA-256 hex digest of scrubbed build log artifact.
    pub log_artifact_sha256: Option<String>,
    /// Stable error code when failed or canceled.
    pub error_code: Option<String>,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Input to enqueue a new Workers Build job.
#[derive(Clone, Debug)]
pub struct NewBuildJob<'a> {
    /// Unique build UUID.
    pub build_uuid: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Optional build connection ID.
    pub connection_id: Option<&'a str>,
    /// Optional Deploy Hook ID.
    pub hook_id: Option<&'a str>,
    /// Target Worker ID.
    pub worker_id: WorkerId,
    /// Origin trigger kind.
    pub trigger_kind: BuildTriggerKind,
    /// Optional resolved 40-hex commit OID.
    pub commit_oid: Option<&'a str>,
    /// Target branch name.
    pub branch: &'a str,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Persisted Worker preview route mapped to a non-production branch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerPreviewRouteRecord {
    /// Preview route identifier.
    pub id: String,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning Worker ID.
    pub worker_id: WorkerId,
    /// Branch name served by this preview route.
    pub branch: String,
    /// Canonical lowercase preview hostname.
    pub hostname: String,
    /// Target Worker version ID served by this preview route.
    pub version_id: VersionId,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Input to create or update a branch preview route.
#[derive(Clone, Debug)]
pub struct UpsertPreviewRoute<'a> {
    /// Preview route identifier (used on insert; existing row keeps its ID on branch update).
    pub id: &'a str,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning Worker ID.
    pub worker_id: WorkerId,
    /// Branch name.
    pub branch: &'a str,
    /// Canonical lowercase preview hostname.
    pub hostname: &'a str,
    /// Target Worker version ID.
    pub version_id: VersionId,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}

/// Result of tearing down a deleted branch's preview routes and canceling in-flight builds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchTeardownResult {
    /// Number of preview routes removed for the branch.
    pub deleted_routes: usize,
    /// Number of in-flight (`queued`/`initializing`/`running`) jobs canceled for the branch.
    pub canceled_jobs: usize,
}

/// Persisted immutable provenance metadata attached to a Worker version.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VersionProvenanceRecord {
    /// Published Worker version ID.
    pub version_id: VersionId,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Trigger/source kind that produced this version.
    pub source_kind: BuildTriggerKind,
    /// Canonical repository URL if deployed from Git.
    pub repo_url: Option<String>,
    /// Exact 40-hex commit OID if deployed from Git.
    pub commit_oid: Option<String>,
    /// Branch name if deployed from Git.
    pub branch: Option<String>,
    /// Repository subdirectory (`""` for root).
    pub subdir: String,
    /// Associated build job UUID when created by Workers Builds.
    pub build_uuid: Option<String>,
    /// Associated template identifier when created from the template catalog.
    pub template_id: Option<String>,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
}

/// Input to record immutable version provenance.
#[derive(Clone, Debug)]
pub struct NewVersionProvenance<'a> {
    /// Published Worker version ID.
    pub version_id: VersionId,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Trigger/source kind.
    pub source_kind: BuildTriggerKind,
    /// Optional canonical repository URL.
    pub repo_url: Option<&'a str>,
    /// Optional exact 40-hex commit OID.
    pub commit_oid: Option<&'a str>,
    /// Optional branch name.
    pub branch: Option<&'a str>,
    /// Repository subdirectory.
    pub subdir: &'a str,
    /// Optional build job UUID.
    pub build_uuid: Option<&'a str>,
    /// Optional template identifier.
    pub template_id: Option<&'a str>,
    /// Current wall clock timestamp in milliseconds.
    pub now_ms: i64,
}
