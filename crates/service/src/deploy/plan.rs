//! Read-only source checkout + capability-aware `DeployPlan` generation.

use super::inspect::{
    DeployLanguage, StaticProjectInspection, inspect_project_static, is_direct_upload_eligible,
    sanitize_worker_name,
};
use super::{
    CapabilityBlocker, DeployBuildMode, DeployPlan, DeployPlanRequest, PlannedBinding,
    PlannedD1Migration, RequestedBuildMode, format_cli_command,
};
use crate::http::HttpState;
use crate::templates::{get_template, materialize_embedded_template};
use open_compute_artifacts::{
    CheckoutLimits, GitRepositoryStore, checkout_pinned_subtree, resolve_commit_oid,
    validate_safe_remote_url,
};
use open_compute_core::{ArtifactRepoId, ErrorCode, InstanceId, PlatformError};
use open_compute_storage::d1::D1DatabaseRepository;
use open_compute_storage::kv::KvNamespaceRepository;
use open_compute_storage::queues::QueueRepository;
use open_compute_storage::r2::R2BucketRepository;
use open_compute_storage::resources::ResourceRepository;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PLAN_IMPORT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PLAN_IMPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Checked-out source workspace held alive until planning/execution finishes.
pub(crate) struct PreparedDeployPlan {
    pub(crate) plan: DeployPlan,
    pub(crate) inspection: StaticProjectInspection,
    project_root: PathBuf,
    _tempdir: Option<tempfile::TempDir>,
}

impl PreparedDeployPlan {
    pub(crate) fn project_dir(&self) -> &Path {
        &self.project_root
    }
}

/// Resolve input source, perform read-only static inspection, and produce a canonical [`DeployPlan`].
pub(crate) async fn prepare_plan(
    state: &HttpState,
    request: &DeployPlanRequest,
) -> Result<PreparedDeployPlan, PlatformError> {
    let instance_id = state.v4_instance_context().instance_id();
    let public_instance_id = instance_id.as_str().to_owned();
    let broker_available = state.container_service().is_some();

    let resolved = resolve_source_checkout(state, request).await?;
    let inspection = inspect_project_static(&resolved.project_root)?;

    let script_name = request
        .script_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_worker_name)
        .or_else(|| inspection.script_name.clone())
        .or_else(|| request.template_id.clone())
        .unwrap_or_else(|| sanitize_worker_name(&resolved.source_url));
    let script_name = if script_name.is_empty() {
        "worker".to_owned()
    } else {
        script_name
    };

    let mut blockers = Vec::new();
    let mut warnings = inspection.warnings.clone();

    if !inspection.has_cloudflare_config {
        if !inspection.legacy_wrangler_files.is_empty() {
            let file = &inspection.legacy_wrangler_files[0];
            blockers.push(CapabilityBlocker {
                code: "LEGACY_WRANGLER_CONFIG".to_owned(),
                capability: "cf".to_owned(),
                message: format!(
                    "Found ./{file} without cloudflare.config.ts; legacy Wrangler projects are not auto-converted."
                ),
                remediation: format!(
                    "Run `cf migrate --wrangler-config ./{file} --dry-run` explicitly and commit cloudflare.config.ts."
                ),
            });
        } else {
            blockers.push(CapabilityBlocker {
                code: "MISSING_CLOUDFLARE_CONFIG".to_owned(),
                capability: "cf".to_owned(),
                message: "cloudflare.config.ts was not found in the selected directory.".to_owned(),
                remediation:
                    "Add cloudflare.config.ts or specify the project directory with --subdir."
                        .to_owned(),
            });
        }
    }

    if !inspection.unresolved_fields.is_empty() {
        blockers.push(CapabilityBlocker {
            code: "UNRESOLVED_CONFIG_FIELDS".to_owned(),
            capability: "cf".to_owned(),
            message: format!(
                "Static inspection found dynamic fields in cloudflare.config.ts that cannot be evaluated safely without executing untrusted code: {}",
                inspection.unresolved_fields.join(", ")
            ),
            remediation:
                "Replace dynamic expressions with static literals or run `ocd deploy` locally with explicit confirmation."
                    .to_owned(),
        });
    }

    let direct_eligible = is_direct_upload_eligible(&inspection);
    let (build_mode, can_execute_on_server) = select_build_mode(
        request.build_mode,
        direct_eligible,
        broker_available,
        request.allow_local_build,
        &mut blockers,
        &mut warnings,
    );

    let (bindings, required_caps, d1_migrations) =
        plan_resources(state, instance_id, &inspection, &mut warnings)?;

    if !broker_available && build_mode == DeployBuildMode::BrokerBuild {
        // Blocker already added by select_build_mode.
    }

    let cli_command = format_cli_command(
        &resolved.source_url,
        &resolved.git_ref,
        &resolved.subdir,
        &script_name,
        request.template_id.as_deref(),
    );

    let plan = DeployPlan {
        schema_version: 1,
        instance_id: public_instance_id,
        source_url: resolved.source_url,
        git_ref: resolved.git_ref,
        commit_oid: resolved.commit_oid,
        subdir: resolved.subdir,
        template_id: request.template_id.clone(),
        script_name,
        language: inspection.language.unwrap_or(DeployLanguage::Unknown),
        build_mode,
        broker_available,
        can_execute_on_server: can_execute_on_server && blockers.is_empty(),
        cli_command,
        bindings,
        secret_names: inspection.secret_names.clone(),
        unresolved_fields: inspection.unresolved_fields.clone(),
        d1_migrations,
        required_capabilities: required_caps,
        capability_blockers: blockers,
        warnings,
    };

    Ok(PreparedDeployPlan {
        plan,
        inspection,
        project_root: resolved.project_root,
        _tempdir: resolved.tempdir,
    })
}

fn select_build_mode(
    requested: RequestedBuildMode,
    direct_eligible: bool,
    broker_available: bool,
    allow_local_build: bool,
    blockers: &mut Vec<CapabilityBlocker>,
    warnings: &mut Vec<String>,
) -> (DeployBuildMode, bool) {
    match requested {
        RequestedBuildMode::DirectUpload => {
            if !direct_eligible {
                blockers.push(CapabilityBlocker {
                    code: "DIRECT_UPLOAD_INELIGIBLE".to_owned(),
                    capability: "workers".to_owned(),
                    message:
                        "Project requires compilation or build scripts and cannot use direct_upload."
                            .to_owned(),
                    remediation: "Use broker_build (when Container Broker is qualified) or opt-in local_build via `ocd deploy`.".to_owned(),
                });
            }
            (DeployBuildMode::DirectUpload, direct_eligible)
        }
        RequestedBuildMode::LocalBuild => {
            if !allow_local_build {
                blockers.push(CapabilityBlocker {
                    code: "LOCAL_BUILD_CLI_ONLY".to_owned(),
                    capability: "cli".to_owned(),
                    message: "local_build is only permitted from the local `ocd deploy` CLI, never on the server.".to_owned(),
                    remediation: "Run the displayed `ocd deploy` CLI command locally or configure Container Broker for broker_build.".to_owned(),
                });
                (DeployBuildMode::LocalBuild, false)
            } else {
                warnings.push(
                    "Local build runs in an isolated temporary directory without deploy credentials."
                        .to_owned(),
                );
                (DeployBuildMode::LocalBuild, false)
            }
        }
        RequestedBuildMode::BrokerBuild => {
            if !broker_available {
                blockers.push(CapabilityBlocker {
                    code: "BROKER_UNAVAILABLE".to_owned(),
                    capability: "containers".to_owned(),
                    message: "Server-side custom builds require a qualified Container Broker, which is not available on this instance.".to_owned(),
                    remediation: "Configure and qualify Container Broker, or run the `ocd deploy` CLI locally.".to_owned(),
                });
                (DeployBuildMode::BrokerBuild, false)
            } else {
                (DeployBuildMode::BrokerBuild, true)
            }
        }
        RequestedBuildMode::Auto => {
            if direct_eligible {
                (DeployBuildMode::DirectUpload, true)
            } else if broker_available {
                (DeployBuildMode::BrokerBuild, true)
            } else if allow_local_build {
                warnings.push(
                    "Container Broker is unavailable; selected opt-in local_build in an isolated temporary workspace."
                        .to_owned(),
                );
                (DeployBuildMode::LocalBuild, false)
            } else {
                blockers.push(CapabilityBlocker {
                    code: "BROKER_UNAVAILABLE".to_owned(),
                    capability: "containers".to_owned(),
                    message: "This project requires a build step, and Container Broker is unavailable on this instance.".to_owned(),
                    remediation: "Use the generated `ocd deploy` CLI command for an isolated local build, or configure Container Broker.".to_owned(),
                });
                (DeployBuildMode::BrokerBuild, false)
            }
        }
    }
}

struct ResolvedSource {
    source_url: String,
    git_ref: String,
    commit_oid: String,
    subdir: String,
    project_root: PathBuf,
    tempdir: Option<tempfile::TempDir>,
}

async fn resolve_source_checkout(
    state: &HttpState,
    request: &DeployPlanRequest,
) -> Result<ResolvedSource, PlatformError> {
    let subdir = normalize_subdir(request.subdir.as_deref())?;

    // 1. Explicit template_id resolution (offline-first embedded starter templates!).
    if let Some(template_id) = request.template_id.as_deref() {
        let cache_root = state.platform_storage().data_dir().root();
        let entry = get_template(
            Some(cache_root),
            template_id,
            None,
            state.container_service().is_some(),
        )?;
        let tempdir = tempfile::tempdir().map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to create deploy staging directory",
            )
        })?;
        if materialize_embedded_template(&entry.id, tempdir.path())? {
            return Ok(ResolvedSource {
                source_url: entry.source_url,
                git_ref: entry.commit_oid.clone(),
                commit_oid: entry.commit_oid,
                subdir: entry.subdir,
                project_root: tempdir.path().to_path_buf(),
                tempdir: Some(tempdir),
            });
        }
        // If synced template is not embedded locally, fall through to remote HTTPS checkout of its pinned commit.
        let remote = validate_safe_remote_url(&entry.source_url)?;
        return checkout_remote_https(state, &remote, Some(&entry.commit_oid), &entry.subdir).await;
    }

    // 2. Internal already-checked-out worktree (CLI local dir or pre-staged workspace).
    if let Some(worktree) = &request.local_worktree {
        let target = if subdir == "." {
            worktree.clone()
        } else {
            worktree.join(&subdir)
        };
        let commit_oid = request
            .git_ref
            .clone()
            .filter(|v| is_hex_oid(v))
            .unwrap_or_else(|| "0000000000000000000000000000000000000000".to_owned());
        return Ok(ResolvedSource {
            source_url: request
                .source_url
                .clone()
                .unwrap_or_else(|| worktree.display().to_string()),
            git_ref: request.git_ref.clone().unwrap_or_else(|| "HEAD".to_owned()),
            commit_oid,
            subdir,
            project_root: target,
            tempdir: None,
        });
    }

    // 3. Internal local bare repository path (Artifacts push auto-deploy, Deploy Hooks, or local bare repo tests).
    if let Some(bare_repo) = &request.local_bare_repo {
        let git_ref = request.git_ref.clone();
        let source_url = request
            .source_url
            .clone()
            .unwrap_or_else(|| bare_repo.display().to_string());
        return checkout_local_bare_repo(bare_repo, &source_url, git_ref.as_deref(), &subdir).await;
    }

    let raw_source = request.source_url.as_deref().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "either source_url or template_id is required",
        )
    })?;

    // 4. Artifacts internal URI scheme (`artifacts:<namespace>/<repo>`).
    if let Some(spec) = raw_source.strip_prefix("artifacts:") {
        let (namespace, repo_name) = spec.split_once('/').ok_or_else(|| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "artifacts source_url must be formatted as artifacts:<namespace>/<repository>",
            )
        })?;
        let instance_id = state.v4_instance_context().instance_id();
        let repo_record =
            open_compute_storage::cloudflare_artifacts::CloudflareArtifactsRepository::new(
                state.platform_storage().db(),
            )
            .repository_by_name(instance_id, namespace, repo_name)?;
        let bare_path = state.artifact_api().git().path(repo_record.id);
        return checkout_local_bare_repo(
            &bare_path,
            raw_source,
            request.git_ref.as_deref(),
            &subdir,
        )
        .await;
    }

    // 5. Public HTTPS remote URL (strictly validated against credentials & SSRF!).
    let remote = validate_safe_remote_url(raw_source)?;
    checkout_remote_https(state, &remote, request.git_ref.as_deref(), &subdir).await
}

async fn checkout_local_bare_repo(
    bare_repo: &Path,
    source_url: &str,
    git_ref: Option<&str>,
    subdir: &str,
) -> Result<ResolvedSource, PlatformError> {
    let bare_repo = bare_repo.to_path_buf();
    let git_ref_owned = git_ref.map(str::to_owned);
    let subdir_owned = subdir.to_owned();
    let source_url = source_url.to_owned();
    tokio::task::spawn_blocking(move || {
        let commit_oid = resolve_commit_oid(&bare_repo, git_ref_owned.as_deref())?;
        let tempdir = tempfile::tempdir().map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to create checkout directory",
            )
        })?;
        let checked = checkout_pinned_subtree(
            &bare_repo,
            &commit_oid,
            &subdir_owned,
            tempdir.path(),
            CheckoutLimits::default(),
        )?;
        Ok(ResolvedSource {
            source_url,
            git_ref: git_ref_owned.unwrap_or_else(|| "HEAD".to_owned()),
            commit_oid: checked.commit_oid,
            subdir: checked.subdir,
            project_root: tempdir.path().to_path_buf(),
            tempdir: Some(tempdir),
        })
    })
    .await
    .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "git checkout task failed"))?
}

async fn checkout_remote_https(
    state: &HttpState,
    remote: &str,
    git_ref: Option<&str>,
    subdir: &str,
) -> Result<ResolvedSource, PlatformError> {
    let remote = remote.to_owned();
    let git_ref_owned = git_ref.map(str::to_owned);
    let subdir_owned = subdir.to_owned();
    let staging_root = state.platform_storage().data_dir().root().join("tmp");
    tokio::task::spawn_blocking(move || {
        let staging = tempfile::tempdir_in(&staging_root)
            .or_else(|_| tempfile::tempdir())
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "failed to create remote git staging directory",
                )
            })?;
        let git_root = staging.path().join("repos");
        let quarantine = staging.path().join("quarantine");
        let store = GitRepositoryStore::open(git_root, quarantine, PLAN_IMPORT_MAX_BYTES)?;
        let temp_repo_id = ArtifactRepoId::generate();
        let branch_hint = git_ref_owned
            .as_deref()
            .filter(|r| !is_hex_oid(r) && !r.starts_with("refs/"));
        store.import_public_https(
            temp_repo_id,
            &remote,
            branch_hint,
            Some(1),
            PLAN_IMPORT_MAX_BYTES,
            PLAN_IMPORT_TIMEOUT,
        )?;
        let bare_path = store.path(temp_repo_id);
        let commit_oid = resolve_commit_oid(&bare_path, git_ref_owned.as_deref())?;
        let checkout_dir = tempfile::tempdir().map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "failed to create checkout workspace",
            )
        })?;
        let checked = checkout_pinned_subtree(
            &bare_path,
            &commit_oid,
            &subdir_owned,
            checkout_dir.path(),
            CheckoutLimits::default(),
        )?;
        Ok(ResolvedSource {
            source_url: remote,
            git_ref: git_ref_owned.unwrap_or_else(|| "HEAD".to_owned()),
            commit_oid: checked.commit_oid,
            subdir: checked.subdir,
            project_root: checkout_dir.path().to_path_buf(),
            tempdir: Some(checkout_dir),
        })
    })
    .await
    .map_err(|_| PlatformError::new(ErrorCode::ResourceUnavailable, "remote git import failed"))?
}

fn plan_resources(
    state: &HttpState,
    instance_id: InstanceId,
    inspection: &StaticProjectInspection,
    warnings: &mut Vec<String>,
) -> Result<(Vec<PlannedBinding>, Vec<String>, Vec<PlannedD1Migration>), PlatformError> {
    let db = state.platform_storage().db();
    let authority = state.v4_instance_context();
    let kv_list = KvNamespaceRepository::new(db).list(instance_id)?;
    let d1_list = D1DatabaseRepository::new(db).list(instance_id)?;
    let r2_list = R2BucketRepository::new(db).list(instance_id)?;
    let queue_list = QueueRepository::new(db).list_instance(instance_id)?;
    let all_resources = ResourceRepository::new(db).list(instance_id, None)?;

    let mut planned = Vec::new();
    let mut caps = BTreeSet::new();
    caps.insert("workers".to_owned());

    for decl in &inspection.bindings {
        match decl.kind.as_str() {
            "kv_namespace" => {
                caps.insert("kv".to_owned());
                let existing = kv_list.iter().find(|r| {
                    r.resource.name == decl.resource_name
                        || decl.existing_id.as_deref().is_some_and(|id| {
                            authority.public_resource_id(
                                crate::cloudflare_v4::V4ResourceKind::KvNamespace,
                                r.resource.id,
                            ) == id
                        })
                });
                let existing_id = existing.map(|r| {
                    authority.public_resource_id(
                        crate::cloudflare_v4::V4ResourceKind::KvNamespace,
                        r.resource.id,
                    )
                });
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: if existing_id.is_some() {
                        "reuse"
                    } else {
                        "create"
                    }
                    .to_owned(),
                    existing_id,
                    resolved: decl.resolved,
                });
            }
            "d1_database" => {
                caps.insert("d1".to_owned());
                let existing = d1_list.iter().find(|r| {
                    r.resource.name == decl.resource_name
                        || decl.existing_id.as_deref().is_some_and(|id| {
                            authority.public_resource_id(
                                crate::cloudflare_v4::V4ResourceKind::D1Database,
                                r.resource.id,
                            ) == id
                        })
                });
                let existing_id = existing.map(|r| {
                    authority.public_resource_id(
                        crate::cloudflare_v4::V4ResourceKind::D1Database,
                        r.resource.id,
                    )
                });
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: if existing_id.is_some() {
                        "reuse"
                    } else {
                        "create"
                    }
                    .to_owned(),
                    existing_id,
                    resolved: decl.resolved,
                });
            }
            "r2_bucket" => {
                caps.insert("r2".to_owned());
                let existing = r2_list
                    .iter()
                    .find(|r| r.resource.name == decl.resource_name);
                let existing_id = existing.map(|r| r.resource.name.clone());
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: if existing_id.is_some() {
                        "reuse"
                    } else {
                        "create"
                    }
                    .to_owned(),
                    existing_id,
                    resolved: decl.resolved,
                });
            }
            "queue" => {
                caps.insert("queues".to_owned());
                let existing = queue_list.iter().find(|q| q.name == decl.resource_name);
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: if existing.is_some() {
                        "reuse"
                    } else {
                        "create"
                    }
                    .to_owned(),
                    existing_id: existing.map(|q| q.id.to_string()),
                    resolved: decl.resolved,
                });
            }
            "vectorize" => {
                caps.insert("vectorize".to_owned());
                let existing = all_resources.iter().find(|r| {
                    r.kind == open_compute_core::BindingKind::VectorizeIndex
                        && r.name == decl.resource_name
                });
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: if existing.is_some() {
                        "reuse"
                    } else {
                        "create"
                    }
                    .to_owned(),
                    existing_id: existing.map(|r| r.id.to_string()),
                    resolved: decl.resolved,
                });
            }
            other => {
                if other == "durable_object_namespace" {
                    caps.insert("durable_objects".to_owned());
                } else if other == "workflow" {
                    caps.insert("workflows".to_owned());
                }
                planned.push(PlannedBinding {
                    name: decl.binding_name.clone(),
                    kind: decl.kind.clone(),
                    resource_name: decl.resource_name.clone(),
                    action: "reuse".to_owned(),
                    existing_id: decl.existing_id.clone(),
                    resolved: decl.resolved,
                });
            }
        }
    }

    let mut migrations = Vec::new();
    for mig in &inspection.d1_migrations {
        let existing_db = d1_list
            .iter()
            .find(|r| r.resource.name == mig.database_name);
        let has_existing_data = existing_db.is_some();
        let warning = if has_existing_data {
            format!(
                "D1 database '{}' already exists. Committed SQL migrations cannot be rolled back with a Worker version pointer; create a backup/restore point via `ocd backup create` before executing.",
                mig.database_name
            )
        } else {
            format!(
                "Initial D1 SQL migrations ({} file(s)) will be applied to newly created database '{}'.",
                mig.migration_files.len(),
                mig.database_name
            )
        };
        if has_existing_data {
            warnings.push(warning.clone());
        }
        migrations.push(PlannedD1Migration {
            database_name: mig.database_name.clone(),
            binding_name: mig.binding_name.clone(),
            migration_files: mig.migration_files.clone(),
            has_existing_data,
            restore_point_warning: warning,
        });
    }

    Ok((planned, caps.into_iter().collect(), migrations))
}

fn normalize_subdir(raw: Option<&str>) -> Result<String, PlatformError> {
    let Some(raw) = raw else {
        return Ok(".".to_owned());
    };
    let trimmed = raw.trim().trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(".".to_owned());
    }
    if trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "subdir must be a relative path without '..' traversal",
        ));
    }
    Ok(trimmed.to_owned())
}

fn is_hex_oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
