//! P29 Unified Deploy Pipeline (`DeployPlan -> BuildArtifact -> PublishVersion`).
//!
//! ALL deploy surfaces (`ocd deploy`, Git push auto-deploy, Deploy Hooks, Workers Builds /
//! external webhooks, Dashboard `/operator/deploy`, and Templates) MUST enter through this
//! pipeline and publish through the existing `workers_http::v4::domain` + `VersionController`
//! authority with zero duplicated upload/validation/promotion logic.

pub mod executor;
pub mod inspect;
pub mod plan;
pub mod publish;
mod sql;

use crate::http::HttpState;
use inspect::DeployLanguage;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, RequestId, SecretString};
use open_compute_storage::deploy_builds::{DeployOperationRecord, DeployOperationRepository};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Build execution strategy selected for a deployment.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeployBuildMode {
    DirectUpload,
    LocalBuild,
    BrokerBuild,
}

impl DeployBuildMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectUpload => "direct_upload",
            Self::LocalBuild => "local_build",
            Self::BrokerBuild => "broker_build",
        }
    }
}

/// Requested build mode selector (`auto` lets the planner decide).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RequestedBuildMode {
    #[default]
    Auto,
    DirectUpload,
    LocalBuild,
    BrokerBuild,
}

/// Canonical input to `plan_deploy` (used by CLI, Dashboard, Templates, Git Push, Webhooks).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DeployPlanRequest {
    pub source_url: Option<String>,
    pub git_ref: Option<String>,
    pub subdir: Option<String>,
    pub script_name: Option<String>,
    pub template_id: Option<String>,
    #[serde(default)]
    pub build_mode: RequestedBuildMode,
    /// Optional local bare repository path (used internally for Artifacts repos and local CLI).
    #[serde(skip)]
    pub local_bare_repo: Option<PathBuf>,
    /// Optional already-checked-out local directory (used internally for CLI / offline templates).
    #[serde(skip)]
    pub local_worktree: Option<PathBuf>,
    /// True when invoked from CLI (`ocd deploy`) where opt-in `local_build` is permitted.
    #[serde(skip)]
    pub allow_local_build: bool,
    /// Optional connection-level build command overriding project manifest detection.
    #[serde(skip)]
    pub build_command_override: Option<String>,
    /// Optional connection-level root directory for builds relative to the repository root.
    #[serde(skip)]
    pub root_dir: Option<String>,
}

/// Resource binding planned for reuse or creation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlannedBinding {
    pub name: String,
    pub kind: String,
    pub resource_name: String,
    pub action: String,
    pub existing_id: Option<String>,
    pub resolved: bool,
}

/// Planned D1 SQL migration set with safety warning for existing databases.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlannedD1Migration {
    pub database_name: String,
    pub binding_name: String,
    pub migration_files: Vec<String>,
    pub has_existing_data: bool,
    pub restore_point_warning: String,
}

/// Explicit capability blocker explaining why a deployment cannot proceed on this target.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CapabilityBlocker {
    pub code: String,
    pub capability: String,
    pub message: String,
    pub remediation: String,
}

/// Canonical read-only deployment plan shared across CLI, Dashboard, Templates, and Builds.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeployPlan {
    pub schema_version: u32,
    pub instance_id: String,
    pub source_url: String,
    pub git_ref: String,
    pub commit_oid: String,
    pub subdir: String,
    pub template_id: Option<String>,
    pub script_name: String,
    pub language: DeployLanguage,
    pub build_mode: DeployBuildMode,
    pub broker_available: bool,
    pub can_execute_on_server: bool,
    pub cli_command: String,
    pub bindings: Vec<PlannedBinding>,
    pub secret_names: Vec<String>,
    pub unresolved_fields: Vec<String>,
    pub d1_migrations: Vec<PlannedD1Migration>,
    pub required_capabilities: Vec<String>,
    pub capability_blockers: Vec<CapabilityBlocker>,
    pub warnings: Vec<String>,
}

/// Input to `execute_deploy` across HTTP, CLI, Git push, Deploy Hooks, and Webhooks.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DeployExecuteRequest {
    pub source_url: Option<String>,
    pub git_ref: Option<String>,
    pub commit_oid: Option<String>,
    pub subdir: Option<String>,
    pub script_name: Option<String>,
    pub template_id: Option<String>,
    #[serde(default)]
    pub build_mode: RequestedBuildMode,
    /// Write-only secret values passed directly to the secret/version API; NEVER persisted in logs or operations.
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretString>,
    pub operation_id: Option<String>,
    #[serde(default)]
    pub acknowledge_d1_migrations: bool,
    #[serde(skip)]
    pub local_bare_repo: Option<PathBuf>,
    #[serde(skip)]
    pub local_worktree: Option<PathBuf>,
    #[serde(skip)]
    pub allow_local_build: bool,
    /// When `false` (e.g. non-production preview branch / external PR), creates version without promoting production pointer.
    #[serde(skip)]
    pub promote_to_production: Option<bool>,
    /// When `true` (external PR), strips all production secret inheritance and refuses user secrets for prod.
    #[serde(skip)]
    pub is_external_pr: bool,
    #[serde(skip)]
    pub build_uuid: Option<String>,
    #[serde(skip)]
    pub source_kind: Option<String>,
    #[serde(skip)]
    pub branch: Option<String>,
    #[serde(skip)]
    pub build_command_override: Option<String>,
    #[serde(skip)]
    pub root_dir: Option<String>,
}

/// Provably-created resource returned in a deploy execution result.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CreatedResourceView {
    pub kind: String,
    pub name: String,
    pub id: String,
}

/// Unified result returned by `execute_deploy`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeployExecuteResult {
    pub operation_id: String,
    pub state: String,
    pub script_name: String,
    pub worker_id: Option<String>,
    pub version_id: Option<String>,
    pub deployment_id: Option<String>,
    pub commit_oid: String,
    pub subdir: String,
    pub build_mode: DeployBuildMode,
    pub build_uuid: Option<String>,
    pub url: Option<String>,
    pub artifact_remote_url: Option<String>,
    pub created_resources: Vec<CreatedResourceView>,
    pub warnings: Vec<String>,
}

/// Summary view of a persisted `deploy_operations` record.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeployOperationSummary {
    pub operation_id: String,
    pub source_url: String,
    pub commit_oid: String,
    pub subdir: String,
    pub script_name: String,
    pub state: String,
    pub version_id: Option<String>,
    pub error_code: Option<String>,
    pub created_resources: Vec<CreatedResourceView>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl From<DeployOperationRecord> for DeployOperationSummary {
    fn from(record: DeployOperationRecord) -> Self {
        let state = match record.state {
            open_compute_storage::deploy_builds::DeployOperationState::Planned => "planned",
            open_compute_storage::deploy_builds::DeployOperationState::Running => "running",
            open_compute_storage::deploy_builds::DeployOperationState::Succeeded => "succeeded",
            open_compute_storage::deploy_builds::DeployOperationState::Failed => "failed",
            open_compute_storage::deploy_builds::DeployOperationState::CleanedUp => "cleaned_up",
        };
        Self {
            operation_id: record.operation_id,
            source_url: record.source_url,
            commit_oid: record.commit_oid,
            subdir: record.subdir,
            script_name: record.script_name,
            state: state.to_owned(),
            version_id: record.version_id.map(|id| id.to_string()),
            error_code: record.error_code,
            created_resources: record
                .created_resources
                .into_iter()
                .map(|r| CreatedResourceView {
                    kind: r.kind,
                    name: r.name,
                    id: r.resource_id,
                })
                .collect(),
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
        }
    }
}

/// Shell-safe POSIX single-quoting helper for generating copyable `ocd deploy` commands.
#[must_use]
pub fn shell_quote_posix(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'=')
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Build the canonical `ocd deploy ...` CLI fallback command for a plan.
#[must_use]
pub fn format_cli_command(
    source_url: &str,
    git_ref: &str,
    subdir: &str,
    script_name: &str,
    template_id: Option<&str>,
) -> String {
    if let Some(template_id) = template_id {
        let mut cmd = format!("ocd templates deploy {}", shell_quote_posix(template_id));
        if !script_name.is_empty() {
            cmd.push_str(&format!(" --name {}", shell_quote_posix(script_name)));
        }
        return cmd;
    }
    let mut cmd = format!("ocd deploy {}", shell_quote_posix(source_url));
    if !git_ref.is_empty() && git_ref != "HEAD" {
        cmd.push_str(&format!(" --ref {}", shell_quote_posix(git_ref)));
    }
    if !subdir.is_empty() && subdir != "." {
        cmd.push_str(&format!(" --subdir {}", shell_quote_posix(subdir)));
    }
    if !script_name.is_empty() {
        cmd.push_str(&format!(" --name {}", shell_quote_posix(script_name)));
    }
    cmd
}

/// Compute a read-only [`DeployPlan`] against a live instance [`HttpState`].
pub async fn plan_deploy(
    state: &HttpState,
    request: &DeployPlanRequest,
) -> Result<DeployPlan, PlatformError> {
    let prepared = plan::prepare_plan(state, request).await?;
    Ok(prepared.plan)
}

/// Execute the complete unified `DeployPlan -> BuildArtifact -> PublishVersion` pipeline.
pub async fn execute_deploy(
    state: &HttpState,
    request: DeployExecuteRequest,
    request_id: RequestId,
) -> Result<DeployExecuteResult, PlatformError> {
    let plan_req = DeployPlanRequest {
        source_url: request.source_url.clone(),
        git_ref: request.git_ref.clone(),
        subdir: request.subdir.clone(),
        script_name: request.script_name.clone(),
        template_id: request.template_id.clone(),
        build_mode: request.build_mode,
        local_bare_repo: request.local_bare_repo.clone(),
        local_worktree: request.local_worktree.clone(),
        allow_local_build: request.allow_local_build,
        build_command_override: request.build_command_override.clone(),
        root_dir: request.root_dir.clone(),
    };
    let prepared = plan::prepare_plan(state, &plan_req).await?;

    // Enforce commit pin check if caller confirmed a specific commit OID.
    if let Some(expected_oid) = request.commit_oid.as_deref()
        && !expected_oid.eq_ignore_ascii_case(&prepared.plan.commit_oid)
    {
        return Err(PlatformError::new(
            ErrorCode::IdempotencyConflict,
            "remote commit changed since plan; re-plan and re-confirm before deploying",
        ));
    }

    // Refuse execution when capability blockers exist (e.g. missing Broker, legacy Wrangler, unresolved fields).
    if let Some(blocker) = prepared.plan.capability_blockers.first() {
        let code = match blocker.code.as_str() {
            "BROKER_UNAVAILABLE" | "BROKER_BUILD_IMAGE_REQUIRED" => ErrorCode::RuntimeUnavailable,
            "LEGACY_WRANGLER_CONFIG" => ErrorCode::WranglerProjectUnsupported,
            "ASSET_CONFIG_UNSUPPORTED" => ErrorCode::AssetConfigUnsupported,
            "ASSETS_DIRECTORY_MISSING" => ErrorCode::ResourceNotFound,
            _ => ErrorCode::ConfigInvalid,
        };
        return Err(PlatformError::new(
            code,
            match blocker.code.as_str() {
                "BROKER_UNAVAILABLE" => {
                    "BROKER_UNAVAILABLE: Container Broker is absent or unqualified"
                }
                "BROKER_BUILD_IMAGE_REQUIRED" => {
                    "BROKER_BUILD_IMAGE_REQUIRED: isolated OCI build image is required for build commands"
                }
                "LEGACY_WRANGLER_CONFIG" => {
                    "LEGACY_WRANGLER_CONFIG: legacy Wrangler configuration requires explicit cf migrate"
                }
                "ASSET_CONFIG_UNSUPPORTED" => {
                    "ASSET_CONFIG_UNSUPPORTED: Static Assets _headers and _redirects are not supported"
                }
                "ASSETS_DIRECTORY_MISSING" => {
                    "ASSETS_DIRECTORY_MISSING: declared assets.directory is missing or invalid"
                }
                _ => "deployment blocked by unresolved configuration or capability requirements",
            },
        ));
    }

    // Require explicit acknowledgment when applying D1 migrations to an existing database with data.
    if prepared
        .plan
        .d1_migrations
        .iter()
        .any(|m| m.has_existing_data)
        && !request.acknowledge_d1_migrations
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "D1 migrations affect an existing database; create a restore point and pass acknowledge_d1_migrations=true",
        ));
    }

    // Build artifact through the selected isolated executor.
    let artifact = executor::build_artifact(
        state,
        &prepared.plan,
        &prepared.inspection,
        prepared.project_dir(),
        &request,
    )
    .await?;

    // Publish via the single existing Worker v4 domain + VersionController authority.
    publish::publish_artifact(
        state,
        &prepared.plan,
        &prepared.inspection,
        artifact,
        &request,
        request_id,
    )
    .await
}

/// List recent deploy operations for an instance.
pub fn list_operations(
    state: &HttpState,
    instance_id: InstanceId,
    limit: usize,
) -> Result<Vec<DeployOperationSummary>, PlatformError> {
    let repo = DeployOperationRepository::new(state.platform_storage().db());
    let records = repo.list(instance_id, limit)?;
    Ok(records.into_iter().map(Into::into).collect())
}

/// Fetch one deploy operation by ID.
pub fn get_operation(
    state: &HttpState,
    instance_id: InstanceId,
    operation_id: &str,
) -> Result<Option<DeployOperationSummary>, PlatformError> {
    let repo = DeployOperationRepository::new(state.platform_storage().db());
    Ok(repo.get(instance_id, operation_id)?.map(Into::into))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
