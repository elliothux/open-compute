//! Cloudflare v4 & open-compute HTTP endpoints for P29 Deploy, Templates, Builds, Deploy Hooks, Previews, and Webhooks.

use super::extract::{
    ApiError, Maintenance, ProductWrite, Read, V4Account, V4AccountNoQuery, json_body,
};
use super::{V4Error, error_response, success_response};
use crate::builds::hooks::{
    create_deploy_hook, revoke_deploy_hook, rotate_deploy_hook, scrub_deploy_hook_path,
    trigger_deploy_hook,
};
use crate::builds::logs::instance_build_log_store;
use crate::builds::webhooks::{WebhookEventAction, parse_provider, verify_and_parse_webhook};
use crate::deploy::{
    DeployExecuteRequest, DeployPlanRequest, RequestedBuildMode, execute_deploy, get_operation,
    list_operations, plan_deploy, publish::cleanup_failed_operation,
};
use crate::http::HttpState;
use crate::templates::catalog::TemplateFilter;
use crate::templates::{get_template, list_templates, sync_catalog};
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{delete, get, post};
use open_compute_core::{ArtifactRepoId, RequestId, VersionId, WorkerId, wall_time_ms};
use open_compute_storage::deploy_builds::{
    ArtifactPushRepository, BuildConnectionRecord, BuildJobRecord, BuildJobStatus,
    BuildTriggerKind, BuildsRepository, DeployHookRecord, DeployHookRepository, NewBuildConnection,
    NewBuildJob, RepoSourceKind, VersionProvenanceRecord, WebhookProvider,
    WorkerPreviewRouteRecord, sha256_hex,
};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

const MAX_WEBHOOK_BODY_BYTES: usize = 2 * 1024 * 1024;
const HMAC_WEBHOOK_UNSUPPORTED_MESSAGE: &str = "HMAC webhook secret verification for GitHub, Gitea, and Forgejo requires encrypted secret persistence and is not yet supported";

/// Authenticated P29 management routes mounted inside `/client/v4`.
pub(super) fn router() -> Router<HttpState> {
    Router::new()
        // Unified Deploy
        .route(
            "/accounts/{account_id}/open-compute/deploy/plan",
            post(deploy_plan),
        )
        .route(
            "/accounts/{account_id}/open-compute/deploy/execute",
            post(deploy_execute),
        )
        .route(
            "/accounts/{account_id}/open-compute/deploy/operations",
            get(deploy_operations_list),
        )
        .route(
            "/accounts/{account_id}/open-compute/deploy/operations/{operation_id}",
            get(deploy_operations_get),
        )
        .route(
            "/accounts/{account_id}/open-compute/deploy/operations/{operation_id}/cleanup",
            post(deploy_operations_cleanup),
        )
        .route(
            "/accounts/{account_id}/builds/push-intents/resume",
            post(resume_paused_push_ref),
        )
        // Signed Template Catalog
        .route(
            "/accounts/{account_id}/open-compute/templates",
            get(templates_list),
        )
        .route(
            "/accounts/{account_id}/open-compute/templates/sync",
            post(templates_sync),
        )
        .route(
            "/accounts/{account_id}/open-compute/templates/{template_id}",
            get(templates_get),
        )
        // Builds Connections
        .route(
            "/accounts/{account_id}/builds/connections",
            get(list_connections).post(create_connection),
        )
        .route(
            "/accounts/{account_id}/builds/connections/{connection_id}",
            get(get_connection).delete(delete_connection),
        )
        // Build Jobs & Logs & Provenance
        .route(
            "/accounts/{account_id}/builds/jobs",
            get(list_jobs).post(trigger_job),
        )
        .route(
            "/accounts/{account_id}/builds/jobs/{build_uuid}",
            get(get_job),
        )
        .route(
            "/accounts/{account_id}/builds/jobs/{build_uuid}/logs",
            get(get_job_logs),
        )
        .route(
            "/accounts/{account_id}/builds/jobs/{build_uuid}/cancel",
            post(cancel_job),
        )
        .route(
            "/accounts/{account_id}/builds/versions/{version_id}/provenance",
            get(get_version_provenance),
        )
        // Deploy Hooks
        .route(
            "/accounts/{account_id}/builds/deploy_hooks",
            get(list_deploy_hooks).post(create_hook),
        )
        .route(
            "/accounts/{account_id}/builds/deploy_hooks/{hook_id}",
            delete(revoke_hook),
        )
        .route(
            "/accounts/{account_id}/builds/deploy_hooks/{hook_id}/rotate",
            post(rotate_hook),
        )
        // Preview Routes
        .route("/accounts/{account_id}/builds/previews", get(list_previews))
        .route(
            "/accounts/{account_id}/builds/previews/{preview_id}",
            delete(delete_preview),
        )
}

/// Token/HMAC-authenticated public trigger & webhook routes mounted directly under `/client/v4`
/// (bypassing Bearer auth boundary; authenticated by hook SHA-256 token or provider HMAC!).
pub(super) fn public_router() -> Router<HttpState> {
    Router::new()
        .route("/deploy-hooks/{token}", post(public_trigger_deploy_hook))
        .route(
            "/builds/webhooks/{provider}/{connection_id}",
            post(public_receive_webhook),
        )
}

// ---------- Unified Deploy Handlers ----------

async fn deploy_plan(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    request: Request,
) -> Result<Response, ApiError> {
    let mut body = json_body::<DeployPlanRequest>(request, req.request_id()).await?;
    body.allow_local_build = false;
    let plan = plan_deploy(&state, &body)
        .await
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), plan))
}

async fn deploy_execute(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let mut body = json_body::<DeployExecuteRequest>(request, req.request_id()).await?;
    if body.build_mode == RequestedBuildMode::LocalBuild {
        return Err(req.err(V4Error::InvalidRequest));
    }
    body.allow_local_build = false;
    body.promote_to_production = Some(true);
    let result = execute_deploy(&state, body, req.request_id())
        .await
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), result))
}

async fn deploy_operations_list(
    State(state): State<HttpState>,
    req: V4Account<Read>,
) -> Result<Response, ApiError> {
    let ops = list_operations(&state, req.account_id(), 100)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), ops))
}

async fn deploy_operations_get(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, operation_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let op = get_operation(&state, req.account_id(), &operation_id)
        .map_err(|err| req.err(V4Error::from(&err)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    Ok(success_response(req.context(), op))
}

async fn deploy_operations_cleanup(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, operation_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let result =
        cleanup_failed_operation(&state, req.account_id(), &operation_id, req.request_id())
            .await
            .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), result))
}

#[derive(Deserialize)]
struct ResumePausedRefBody {
    repo_id: String,
    ref_name: String,
}

async fn resume_paused_push_ref(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<ResumePausedRefBody>(request, req.request_id()).await?;
    let repo_id = ArtifactRepoId::from_str(&body.repo_id)
        .map_err(|_| req.err(V4Error::InvalidField("/repo_id")))?;
    let cleared = ArtifactPushRepository::new(state.platform_storage().db())
        .resume_paused_ref(req.account_id(), repo_id, &body.ref_name, wall_time_ms())
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(
        req.context(),
        serde_json::json!({
            "repo_id": repo_id.to_string(),
            "ref_name": body.ref_name,
            "cleared_intents": cleared,
        }),
    ))
}

// ---------- Signed Templates Handlers ----------

#[derive(Deserialize, Default)]
struct TemplatesQuery {
    category: Option<String>,
    q: Option<String>,
    compatible_only: Option<bool>,
}

async fn templates_list(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Query(query): Query<TemplatesQuery>,
) -> Result<Response, ApiError> {
    let cache_root = state.platform_storage().data_dir().root();
    let filter = TemplateFilter {
        category: query.category.as_deref(),
        query: query.q.as_deref(),
        compatible_only: query.compatible_only.unwrap_or(false),
    };
    let result = list_templates(
        Some(cache_root),
        None,
        state.container_service().is_some(),
        &filter,
    )
    .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), result))
}

async fn templates_get(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, template_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let cache_root = state.platform_storage().data_dir().root();
    let entry = get_template(
        Some(cache_root),
        &template_id,
        None,
        state.container_service().is_some(),
    )
    .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), entry))
}

#[derive(Deserialize, Default)]
struct SyncTemplatesBody {
    catalog_url: Option<String>,
}

async fn templates_sync(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Maintenance>,
    request: Request,
) -> Result<Response, ApiError> {
    let bytes = to_bytes(request.into_body(), 16 * 1024)
        .await
        .map_err(|_| req.err(V4Error::InvalidRequest))?;
    let body: SyncTemplatesBody = if bytes.is_empty() {
        SyncTemplatesBody::default()
    } else {
        serde_json::from_slice(&bytes).map_err(|_| req.err(V4Error::InvalidRequest))?
    };
    let cache_root = state.platform_storage().data_dir().root();
    let result = sync_catalog(cache_root, body.catalog_url.as_deref())
        .await
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), result))
}

// ---------- Build Connections Handlers ----------

#[derive(Deserialize)]
struct CreateConnectionBody {
    worker_id: String,
    repo_source_kind: RepoSourceKind,
    repo_id: Option<String>,
    repo_url: Option<String>,
    branch: String,
    #[serde(default = "default_subdir")]
    subdir: String,
    build_command: Option<String>,
    #[serde(default = "default_subdir")]
    root_dir: String,
    #[serde(default = "default_true")]
    preview_enabled: bool,
    webhook_provider: Option<String>,
    webhook_secret: Option<open_compute_core::SecretString>,
}

fn default_subdir() -> String {
    ".".to_owned()
}

const fn default_true() -> bool {
    true
}

#[derive(Serialize)]
struct ConnectionView {
    id: String,
    worker_id: String,
    repo_source_kind: RepoSourceKind,
    repo_id: Option<String>,
    repo_url: Option<String>,
    branch: String,
    subdir: String,
    build_command: Option<String>,
    root_dir: String,
    preview_enabled: bool,
    has_webhook_secret: bool,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl From<BuildConnectionRecord> for ConnectionView {
    fn from(r: BuildConnectionRecord) -> Self {
        Self {
            id: r.id,
            worker_id: r.worker_id.to_string(),
            repo_source_kind: r.repo_source_kind,
            repo_id: r.repo_id.map(|id| id.to_string()),
            repo_url: r.repo_url,
            branch: r.branch,
            subdir: r.subdir,
            build_command: r.build_command,
            root_dir: r.root_dir,
            preview_enabled: r.preview_enabled,
            // Invariant #1: NEVER expose webhook secret or digest on GET APIs!
            has_webhook_secret: r.webhook_secret_sha256.is_some(),
            created_at_ms: r.created_at_ms,
            updated_at_ms: r.updated_at_ms,
        }
    }
}

async fn list_connections(
    State(state): State<HttpState>,
    req: V4Account<Read>,
) -> Result<Response, ApiError> {
    let repo = BuildsRepository::new(state.platform_storage().db());
    let records = repo
        .list_connections(req.account_id())
        .map_err(|err| req.err(V4Error::from(&err)))?;
    let views = records
        .into_iter()
        .map(ConnectionView::from)
        .collect::<Vec<_>>();
    Ok(success_response(req.context(), views))
}

async fn create_connection(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<CreateConnectionBody>(request, req.request_id()).await?;
    let worker_id = WorkerId::from_str(&body.worker_id)
        .map_err(|_| req.err(V4Error::InvalidField("/worker_id")))?;
    let repo_id = body
        .repo_id
        .as_deref()
        .map(ArtifactRepoId::from_str)
        .transpose()
        .map_err(|_| req.err(V4Error::InvalidField("/repo_id")))?;
    let canonical_repo_url = match (body.repo_source_kind, body.repo_url.as_deref()) {
        (RepoSourceKind::External, Some(raw)) => Some(
            open_compute_artifacts::validate_safe_remote_url(raw)
                .map_err(|_| req.err(V4Error::InvalidField("/repo_url")))?,
        ),
        (RepoSourceKind::External, None) => {
            return Err(req.err(V4Error::InvalidField("/repo_url")));
        }
        (RepoSourceKind::Artifact, Some(raw)) => Some(
            open_compute_artifacts::validate_safe_remote_url(raw)
                .map_err(|_| req.err(V4Error::InvalidField("/repo_url")))?,
        ),
        (RepoSourceKind::Artifact, None) => None,
    };
    let explicit_provider = body
        .webhook_provider
        .as_deref()
        .map(parse_provider)
        .transpose()
        .map_err(|_| req.err(V4Error::InvalidField("/webhook_provider")))?;
    if matches!(
        explicit_provider,
        Some(WebhookProvider::Github | WebhookProvider::Gitea | WebhookProvider::Forgejo)
    ) {
        return Ok(hmac_webhook_unsupported_response(req.request_id()));
    }
    let secret_sha = match body.webhook_secret.as_ref() {
        Some(secret) => {
            if secret.expose().trim().is_empty() {
                return Err(req.err(V4Error::InvalidField("/webhook_secret")));
            }
            Some(sha256_hex(secret.expose().as_bytes()))
        }
        None => None,
    };
    if explicit_provider.is_none()
        && secret_sha.is_some()
        && canonical_repo_url
            .as_deref()
            .is_some_and(is_hmac_webhook_host)
    {
        return Ok(hmac_webhook_unsupported_response(req.request_id()));
    }
    let conn_id = format!("bcon_{}", uuid::Uuid::now_v7());
    let record = BuildsRepository::new(state.platform_storage().db())
        .create_connection(NewBuildConnection {
            id: &conn_id,
            instance_id: req.account_id(),
            worker_id,
            repo_source_kind: body.repo_source_kind,
            repo_id,
            repo_url: canonical_repo_url.as_deref(),
            branch: &body.branch,
            subdir: &body.subdir,
            build_command: body.build_command.as_deref(),
            root_dir: &body.root_dir,
            preview_enabled: body.preview_enabled,
            webhook_secret_sha256: secret_sha.as_deref(),
            now_ms: wall_time_ms(),
        })
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(
        req.context(),
        ConnectionView::from(record),
    ))
}

fn is_hmac_webhook_host(repo_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(repo_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    ["github.com", "gitea.com", "forgejo.org"]
        .iter()
        .any(|domain| {
            lower == *domain
                || lower
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
}

fn hmac_webhook_unsupported_response(request_id: RequestId) -> Response {
    use axum::response::IntoResponse as _;

    let mut response = (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        axum::Json(serde_json::json!({
            "success": false,
            "result": null,
            "errors": [{
                "code": 9_100_007,
                "message": HMAC_WEBHOOK_UNSUPPORTED_MESSAGE,
            }],
            "messages": [],
        })),
    )
        .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id.to_string()) {
        response
            .headers_mut()
            .insert(crate::http::REQUEST_ID_HEADER, value);
    }
    response
}

async fn get_connection(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, connection_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = BuildsRepository::new(state.platform_storage().db())
        .get_connection(req.account_id(), &connection_id)
        .map_err(|err| req.err(V4Error::from(&err)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    Ok(success_response(
        req.context(),
        ConnectionView::from(record),
    ))
}

async fn delete_connection(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, connection_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let deleted = BuildsRepository::new(state.platform_storage().db())
        .delete_connection(req.account_id(), &connection_id)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    if !deleted {
        return Err(req.err(V4Error::NotFound));
    }
    Ok(success_response(
        req.context(),
        serde_json::json!({ "id": connection_id, "deleted": true }),
    ))
}

// ---------- Build Jobs, Logs & Provenance Handlers ----------

#[derive(Deserialize, Default)]
struct ListJobsQuery {
    worker_id: Option<String>,
    connection_id: Option<String>,
    status: Option<BuildJobStatus>,
}

#[derive(Serialize)]
struct BuildJobView {
    build_uuid: String,
    connection_id: Option<String>,
    worker_id: String,
    trigger_kind: BuildTriggerKind,
    commit_oid: Option<String>,
    branch: String,
    status: BuildJobStatus,
    version_id: Option<String>,
    preview_route_id: Option<String>,
    error_code: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl From<BuildJobRecord> for BuildJobView {
    fn from(r: BuildJobRecord) -> Self {
        Self {
            build_uuid: r.build_uuid,
            connection_id: r.connection_id,
            worker_id: r.worker_id.to_string(),
            trigger_kind: r.trigger_kind,
            commit_oid: r.commit_oid,
            branch: r.branch,
            status: r.status,
            version_id: r.version_id.map(|v| v.to_string()),
            preview_route_id: r.preview_route_id,
            error_code: r.error_code,
            created_at_ms: r.created_at_ms,
            updated_at_ms: r.updated_at_ms,
        }
    }
}

async fn list_jobs(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Query(query): Query<ListJobsQuery>,
) -> Result<Response, ApiError> {
    let worker_id = query
        .worker_id
        .as_deref()
        .map(WorkerId::from_str)
        .transpose()
        .map_err(|_| req.err(V4Error::InvalidRequest))?;
    let jobs = BuildsRepository::new(state.platform_storage().db())
        .list_jobs(
            req.account_id(),
            worker_id,
            query.connection_id.as_deref(),
            query.status,
            100,
        )
        .map_err(|err| req.err(V4Error::from(&err)))?;
    let views = jobs.into_iter().map(BuildJobView::from).collect::<Vec<_>>();
    Ok(success_response(req.context(), views))
}

#[derive(Deserialize)]
struct TriggerJobBody {
    worker_id: String,
    connection_id: Option<String>,
    branch: String,
    commit_oid: Option<String>,
}

async fn trigger_job(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<TriggerJobBody>(request, req.request_id()).await?;
    let worker_id = WorkerId::from_str(&body.worker_id)
        .map_err(|_| req.err(V4Error::InvalidField("/worker_id")))?;
    let build_uuid = format!("bld_{}", uuid::Uuid::now_v7());
    let record = BuildsRepository::new(state.platform_storage().db())
        .enqueue_job(NewBuildJob {
            build_uuid: &build_uuid,
            instance_id: req.account_id(),
            connection_id: body.connection_id.as_deref(),
            hook_id: None,
            worker_id,
            trigger_kind: BuildTriggerKind::Manual,
            commit_oid: body.commit_oid.as_deref(),
            branch: &body.branch,
            now_ms: wall_time_ms(),
        })
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), BuildJobView::from(record)))
}

async fn get_job(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, build_uuid)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = BuildsRepository::new(state.platform_storage().db())
        .get_job(req.account_id(), &build_uuid)
        .map_err(|err| req.err(V4Error::from(&err)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    Ok(success_response(req.context(), BuildJobView::from(record)))
}

async fn get_job_logs(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, build_uuid)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let job = BuildsRepository::new(state.platform_storage().db())
        .get_job(req.account_id(), &build_uuid)
        .map_err(|err| req.err(V4Error::from(&err)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    let (lines, truncated) = match job.log_artifact_sha256.as_deref() {
        Some(sha) => instance_build_log_store(state.platform_storage().data_dir().root())
            .read_lines(sha)
            .unwrap_or_else(|_| (Vec::new(), false)),
        None => (Vec::new(), false),
    };
    Ok(success_response(
        req.context(),
        serde_json::json!({
            "build_uuid": job.build_uuid,
            "status": job.status,
            "lines": lines,
            "truncated": truncated,
        }),
    ))
}

async fn cancel_job(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, build_uuid)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = BuildsRepository::new(state.platform_storage().db())
        .cancel_job(
            req.account_id(),
            &build_uuid,
            Some("CANCELED_BY_OPERATOR"),
            wall_time_ms(),
        )
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(req.context(), BuildJobView::from(record)))
}

#[derive(Serialize)]
struct ProvenanceView {
    version_id: String,
    source_kind: BuildTriggerKind,
    repo_url: Option<String>,
    commit_oid: Option<String>,
    branch: Option<String>,
    subdir: String,
    build_uuid: Option<String>,
    template_id: Option<String>,
    created_at_ms: i64,
}

impl From<VersionProvenanceRecord> for ProvenanceView {
    fn from(r: VersionProvenanceRecord) -> Self {
        Self {
            version_id: r.version_id.to_string(),
            source_kind: r.source_kind,
            repo_url: r.repo_url,
            commit_oid: r.commit_oid,
            branch: r.branch,
            subdir: r.subdir,
            build_uuid: r.build_uuid,
            template_id: r.template_id,
            created_at_ms: r.created_at_ms,
        }
    }
}

async fn get_version_provenance(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, version_id_raw)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let version_id =
        VersionId::from_str(&version_id_raw).map_err(|_| req.err(V4Error::InvalidRequest))?;
    let record = BuildsRepository::new(state.platform_storage().db())
        .get_version_provenance(req.account_id(), version_id)
        .map_err(|err| req.err(V4Error::from(&err)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    Ok(success_response(
        req.context(),
        ProvenanceView::from(record),
    ))
}

// ---------- Deploy Hooks Handlers ----------

#[derive(Serialize)]
struct DeployHookView {
    id: String,
    worker_id: String,
    name: String,
    branch: String,
    rate_limit_per_min: i64,
    created_at_ms: i64,
    revoked_at_ms: Option<i64>,
}

impl From<DeployHookRecord> for DeployHookView {
    fn from(r: DeployHookRecord) -> Self {
        Self {
            id: r.id,
            worker_id: r.worker_id.to_string(),
            name: r.name,
            branch: r.branch,
            rate_limit_per_min: r.rate_limit_per_min,
            created_at_ms: r.created_at_ms,
            revoked_at_ms: r.revoked_at_ms,
        }
    }
}

#[derive(Deserialize, Default)]
struct WorkerFilterQuery {
    worker_id: Option<String>,
}

async fn list_deploy_hooks(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Query(query): Query<WorkerFilterQuery>,
) -> Result<Response, ApiError> {
    let repo = DeployHookRepository::new(state.platform_storage().db());
    let records = match query.worker_id.as_deref() {
        Some(raw) => {
            let worker_id =
                WorkerId::from_str(raw).map_err(|_| req.err(V4Error::InvalidRequest))?;
            repo.list_for_worker(req.account_id(), worker_id)
        }
        None => repo.list(req.account_id()),
    }
    .map_err(|err| req.err(V4Error::from(&err)))?;
    let views = records
        .into_iter()
        .map(DeployHookView::from)
        .collect::<Vec<_>>();
    Ok(success_response(req.context(), views))
}

#[derive(Deserialize)]
struct CreateHookBody {
    worker_id: String,
    name: String,
    branch: String,
    connection_id: Option<String>,
    #[serde(default = "default_hook_rate_limit")]
    rate_limit_per_min: i64,
}

const fn default_hook_rate_limit() -> i64 {
    10
}

async fn create_hook(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<CreateHookBody>(request, req.request_id()).await?;
    let worker_id = WorkerId::from_str(&body.worker_id)
        .map_err(|_| req.err(V4Error::InvalidField("/worker_id")))?;
    let issued = create_deploy_hook(
        state.platform_storage().db(),
        req.account_id(),
        worker_id,
        &body.name,
        &body.branch,
        body.rate_limit_per_min,
        body.connection_id.as_deref(),
    )
    .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(
        req.context(),
        serde_json::json!({
            "hook": DeployHookView::from(issued.record),
            "trigger_url": issued.trigger_url,
            "token": issued.plaintext_token,
        }),
    ))
}

async fn rotate_hook(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, hook_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let issued = rotate_deploy_hook(state.platform_storage().db(), req.account_id(), &hook_id)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(
        req.context(),
        serde_json::json!({
            "hook": DeployHookView::from(issued.record),
            "trigger_url": issued.trigger_url,
            "token": issued.plaintext_token,
        }),
    ))
}

async fn revoke_hook(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, hook_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = revoke_deploy_hook(state.platform_storage().db(), req.account_id(), &hook_id)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    Ok(success_response(
        req.context(),
        DeployHookView::from(record),
    ))
}

#[derive(Deserialize, Default)]
struct TriggerHookParams {
    connection_id: Option<String>,
    commit_oid: Option<String>,
}

async fn public_trigger_deploy_hook(
    State(state): State<HttpState>,
    Path(token): Path<String>,
    Query(query): Query<TriggerHookParams>,
    request: Request,
) -> Response {
    let request_id = RequestId::generate();
    let instance_id = state.v4_instance_context().instance_id();
    // Scrub sensitive hook token path in any tracing event!
    let scrubbed_path = scrub_deploy_hook_path(&format!("/client/v4/deploy-hooks/{token}"));
    tracing::debug!(path = %scrubbed_path, "handling deploy hook trigger");

    let Ok(body_bytes) = to_bytes(request.into_body(), 16 * 1024).await else {
        return error_response(V4Error::InvalidRequest, request_id);
    };
    let body_params: TriggerHookParams = if body_bytes.is_empty() {
        TriggerHookParams::default()
    } else {
        match serde_json::from_slice(&body_bytes) {
            Ok(parsed) => parsed,
            Err(_) => return error_response(V4Error::InvalidRequest, request_id),
        }
    };
    let connection_id = query.connection_id.or(body_params.connection_id);
    let commit_oid = query.commit_oid.or(body_params.commit_oid);

    match trigger_deploy_hook(
        state.platform_storage().db(),
        state.deploy_hook_limiter(),
        instance_id,
        &token,
        connection_id.as_deref(),
        commit_oid.as_deref(),
    ) {
        Ok(outcome) => {
            let ctx = super::wire::public_context(request_id);
            success_response(
                ctx,
                serde_json::json!({
                    "build_uuid": outcome.job.build_uuid,
                    "connection_id": outcome.job.connection_id,
                    "deduplicated": outcome.deduplicated,
                    "status": outcome.job.status,
                }),
            )
        }
        Err(error) => error_response(V4Error::from(&error), request_id),
    }
}

// ---------- Preview Routes Handlers ----------

#[derive(Serialize)]
struct PreviewRouteView {
    id: String,
    worker_id: String,
    branch: String,
    hostname: String,
    version_id: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl From<WorkerPreviewRouteRecord> for PreviewRouteView {
    fn from(r: WorkerPreviewRouteRecord) -> Self {
        Self {
            id: r.id,
            worker_id: r.worker_id.to_string(),
            branch: r.branch,
            hostname: r.hostname,
            version_id: r.version_id.to_string(),
            created_at_ms: r.created_at_ms,
            updated_at_ms: r.updated_at_ms,
        }
    }
}

async fn list_previews(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Query(query): Query<WorkerFilterQuery>,
) -> Result<Response, ApiError> {
    let worker_id = query
        .worker_id
        .as_deref()
        .map(WorkerId::from_str)
        .transpose()
        .map_err(|_| req.err(V4Error::InvalidRequest))?;
    let records = BuildsRepository::new(state.platform_storage().db())
        .list_preview_routes(req.account_id(), worker_id)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    let views = records
        .into_iter()
        .map(PreviewRouteView::from)
        .collect::<Vec<_>>();
    Ok(success_response(req.context(), views))
}

async fn delete_preview(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, preview_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let deleted = BuildsRepository::new(state.platform_storage().db())
        .delete_preview_route(req.account_id(), &preview_id)
        .map_err(|err| req.err(V4Error::from(&err)))?;
    if !deleted {
        return Err(req.err(V4Error::NotFound));
    }
    Ok(success_response(
        req.context(),
        serde_json::json!({ "id": preview_id, "deleted": true }),
    ))
}

// ---------- External Git Webhooks Handler ----------

async fn public_receive_webhook(
    State(state): State<HttpState>,
    Path((provider_raw, connection_id)): Path<(String, String)>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let request_id = RequestId::generate();
    let instance_id = state.v4_instance_context().instance_id();
    let provider = match parse_provider(&provider_raw) {
        Ok(value) => value,
        Err(error) => return error_response(V4Error::from(&error), request_id),
    };
    let Ok(body) = to_bytes(request.into_body(), MAX_WEBHOOK_BODY_BYTES).await else {
        return error_response(V4Error::InvalidRequest, request_id);
    };

    let repo = BuildsRepository::new(state.platform_storage().db());
    let connection = match repo.get_connection(instance_id, &connection_id) {
        Ok(Some(conn)) => conn,
        Ok(None) => return error_response(V4Error::NotFound, request_id),
        Err(error) => return error_response(V4Error::from(&error), request_id),
    };

    let verified = match verify_and_parse_webhook(
        provider,
        &headers,
        &body,
        connection.webhook_secret_sha256.as_deref(),
        None,
    ) {
        Ok(value) => value,
        Err(error) => return error_response(V4Error::from(&error), request_id),
    };

    let ctx = super::wire::public_context(request_id);
    let now = wall_time_ms();
    match verified.action {
        WebhookEventAction::Ignored => {
            let is_new = match repo.record_external_delivery(
                instance_id,
                verified.provider,
                &verified.delivery_id,
                now,
            ) {
                Ok(value) => value,
                Err(error) => return error_response(V4Error::from(&error), request_id),
            };
            success_response(
                ctx,
                serde_json::json!({
                    "accepted": true,
                    "deduplicated": !is_new,
                    "action": "ignored",
                    "build_uuid": serde_json::Value::Null,
                }),
            )
        }
        WebhookEventAction::BranchDelete { branch }
        | WebhookEventAction::PullRequestClosed { branch } => {
            match repo.record_external_delivery_and_teardown_branch(
                instance_id,
                verified.provider,
                &verified.delivery_id,
                connection.worker_id,
                &branch,
                now,
            ) {
                Ok(Some(teardown)) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": false,
                        "action": "preview_teardown",
                        "deleted_routes": teardown.deleted_routes,
                        "canceled_jobs": teardown.canceled_jobs,
                        "build_uuid": serde_json::Value::Null,
                    }),
                ),
                Ok(None) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": true,
                        "action": "ignored",
                        "build_uuid": serde_json::Value::Null,
                    }),
                ),
                Err(error) => error_response(V4Error::from(&error), request_id),
            }
        }
        WebhookEventAction::Push { branch, commit_oid } => {
            let is_prod = branch == connection.branch;
            if !is_prod && !connection.preview_enabled {
                let is_new = match repo.record_external_delivery(
                    instance_id,
                    verified.provider,
                    &verified.delivery_id,
                    now,
                ) {
                    Ok(value) => value,
                    Err(error) => return error_response(V4Error::from(&error), request_id),
                };
                return success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": !is_new,
                        "action": "ignored",
                        "build_uuid": serde_json::Value::Null,
                    }),
                );
            }
            let build_uuid = format!("bld_{}", uuid::Uuid::now_v7());
            match repo.record_external_delivery_and_enqueue_job(
                instance_id,
                verified.provider,
                &verified.delivery_id,
                NewBuildJob {
                    build_uuid: &build_uuid,
                    instance_id,
                    connection_id: Some(&connection.id),
                    hook_id: None,
                    worker_id: connection.worker_id,
                    trigger_kind: BuildTriggerKind::Webhook,
                    commit_oid: Some(&commit_oid),
                    branch: &branch,
                    now_ms: now,
                },
                now,
            ) {
                Ok(Some(job)) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": false,
                        "action": "triggered",
                        "build_uuid": job.build_uuid,
                        "is_external_pr": false,
                    }),
                ),
                Ok(None) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": true,
                        "action": "ignored",
                        "build_uuid": serde_json::Value::Null,
                    }),
                ),
                Err(error) => error_response(V4Error::from(&error), request_id),
            }
        }
        WebhookEventAction::PullRequest {
            branch,
            commit_oid,
            is_external_pr,
        } => {
            if !connection.preview_enabled {
                let is_new = match repo.record_external_delivery(
                    instance_id,
                    verified.provider,
                    &verified.delivery_id,
                    now,
                ) {
                    Ok(value) => value,
                    Err(error) => return error_response(V4Error::from(&error), request_id),
                };
                return success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": !is_new,
                        "action": "ignored",
                        "build_uuid": serde_json::Value::Null,
                    }),
                );
            }
            // Encode external PR policy durably in build_uuid prefix (zero schema change).
            let prefix = if is_external_pr { "bld_extpr_" } else { "bld_" };
            let build_uuid = format!("{prefix}{}", uuid::Uuid::now_v7());
            match repo.record_external_delivery_and_enqueue_job(
                instance_id,
                verified.provider,
                &verified.delivery_id,
                NewBuildJob {
                    build_uuid: &build_uuid,
                    instance_id,
                    connection_id: Some(&connection.id),
                    hook_id: None,
                    worker_id: connection.worker_id,
                    trigger_kind: BuildTriggerKind::Webhook,
                    commit_oid: Some(&commit_oid),
                    branch: &branch,
                    now_ms: now,
                },
                now,
            ) {
                Ok(Some(job)) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": false,
                        "action": "triggered",
                        "build_uuid": job.build_uuid,
                        "is_external_pr": is_external_pr,
                        "prod_secrets_blocked": is_external_pr,
                    }),
                ),
                Ok(None) => success_response(
                    ctx,
                    serde_json::json!({
                        "accepted": true,
                        "deduplicated": true,
                        "action": "ignored",
                        "build_uuid": serde_json::Value::Null,
                    }),
                ),
                Err(error) => error_response(V4Error::from(&error), request_id),
            }
        }
    }
}
