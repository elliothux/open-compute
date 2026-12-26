//! Fixed health/metrics HTTP surface.

use crate::D1ApiState;
use crate::artifact_api::ArtifactApiState;
use crate::auth::{bearer_matches, resolve_admin_auth, resolve_bearer_auth};
use crate::cache_images_http::CacheImagesApiState;
use crate::cloudflare_v4::accounts::V4InstanceContext;
use crate::dashboard_auth::DashboardAuth;
use crate::embedded_dashboard::{content_type, embedded_dashboard_files};
use crate::health::HealthCoordinator;
use crate::kv_api::KvApiState;
use crate::metrics::{CONTENT_TYPE, MetricsRegistry};
use crate::operator_session;
use crate::queue_api::QueueApiState;
use crate::r2_api::R2ApiState;
use crate::scheduler::SchedulerService;
use crate::search_api::SearchApiState;
use crate::workers_http::{self, WorkerApiState};
use crate::workflow_http::WorkflowApiState;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use open_compute_core::config::InstanceAuthConfig;
use open_compute_core::{ErrorCode, OperationClass, PlatformError, RequestId, SecretString};
use open_compute_storage::PlatformStorage;
use std::collections::BTreeMap;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;
use tokio::net::TcpListener;

/// Response header carrying the generated request ID.
pub const REQUEST_ID_HEADER: &str = "x-open-compute-request-id";
const MAX_BODY: usize = 4096;
const MAX_HEADER_BYTES: usize = 8192;
const MAX_HEADER_TOTAL: usize = 16_384;
const MAX_V4_BODY: usize = 64 * 1024 * 1024;

/// Stable error metadata attached internally for low-cardinality product metrics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProductErrorCode(pub ErrorCode);

mod shared;
/// Shared HTTP state.
mod state;
#[cfg(any(test, feature = "test-support"))]
mod test_builder;

pub(crate) use shared::{RouteLease, SharedRoutes};
pub(crate) use state::HttpProducts;
pub use state::HttpState;

/// Public routes only.
pub fn public_router(state: HttpState) -> Router {
    let middleware_state = state.clone();
    let host_state = state.clone();
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .merge(crate::artifact_git_http::router())
        .merge(crate::cloudflare_v4::container_registry_router())
        .merge(removed_management_router(true))
        .fallback(workers_http::local_ingress)
        .layer(middleware::from_fn_with_state(
            host_state,
            local_worker_host_first,
        ))
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state)
}

/// Tenant-only upstream mounted on a private listener owned by the gateway manager.
pub fn gateway_router(state: HttpState) -> Router {
    let middleware_state = state.clone();
    Router::new()
        .route(
            "/__open_compute_gateway_probe__",
            get(|| async {
                (
                    StatusCode::NO_CONTENT,
                    [("x-open-compute-gateway-probe", "1")],
                )
            }),
        )
        .fallback(workers_http::gateway_ingress)
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state)
}

/// Tenant-only router for the external ingress listener: every path belongs to the Worker.
pub fn external_router(state: HttpState) -> Router {
    let middleware_state = state.clone();
    Router::new()
        .fallback(workers_http::external_ingress)
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state)
}

/// Admin routes, including public health plus operator API and metrics.
pub fn admin_router(state: HttpState) -> Router {
    let middleware_state = state.clone();
    admin_routes(&state)
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state)
}

fn admin_routes(state: &HttpState) -> Router<HttpState> {
    let mut router = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .nest(
            "/client/v4",
            crate::cloudflare_v4::router(
                state.clone(),
                workers_http::v4::router().merge(crate::cloudflare_v4::storage_router()),
            ),
        )
        .merge(removed_management_router(false));
    router = router.merge(crate::cloudflare_v4::container_registry_router());
    if state.platform.metrics_enabled {
        router = router.route("/metrics", get(metrics_handler));
    }
    router
        .route(
            "/operator/session/exchange",
            post(operator_session::exchange_login_code),
        )
        .route(
            "/operator/session",
            post(operator_session::mint_session_from_admin)
                .delete(operator_session::revoke_session),
        )
        .route("/operator", any(operator_surface))
        .route("/operator/", any(operator_surface))
        .route("/operator/{*rest}", any(operator_surface))
        .merge(test_control_router())
}

/// Merged public+admin on one listener.
pub fn merged_router(state: HttpState) -> Router {
    let middleware_state = state.clone();
    let host_state = state.clone();
    Router::new()
        .merge(crate::artifact_git_http::router())
        .merge(admin_routes(&state))
        .fallback(workers_http::local_ingress)
        .layer(middleware::from_fn_with_state(
            host_state,
            local_worker_host_first,
        ))
        .layer(middleware::from_fn_with_state(
            middleware_state,
            bounds_middleware,
        ))
        .with_state(state)
}

async fn live() -> StatusCode {
    StatusCode::OK
}

async fn ready(State(state): State<HttpState>) -> Response {
    let reason = state.platform.health.readiness();
    if reason.is_ready() {
        StatusCode::OK.into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "code": reason.as_str() })),
        )
            .into_response()
    }
}

fn removed_management_router(reserve_v4: bool) -> Router<HttpState> {
    let mut router = Router::new()
        .route("/operator/api", any(neutral_not_found))
        .route("/operator/api/{*rest}", any(neutral_not_found))
        .route("/operator/metrics", any(neutral_not_found))
        .route("/v1", any(neutral_not_found))
        .route("/v1/{*rest}", any(neutral_not_found));
    if reserve_v4 {
        router = router
            .route("/client/v4", any(neutral_not_found))
            .route("/client/v4/{*rest}", any(neutral_not_found));
    }
    router
}

async fn neutral_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

async fn metrics_handler(State(state): State<HttpState>, request: Request) -> Response {
    if !authorize(&state, &request) {
        let request_id = request_id(&request);
        let error = PlatformError::new(
            ErrorCode::AdminAuthRequired,
            "admin authentication is required",
        );
        return platform_error_response(&error, request_id);
    }
    let body = state
        .platform
        .metrics
        .render(&state.platform.health.snapshot());
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE))],
        body,
    )
        .into_response()
}

async fn operator_surface(State(state): State<HttpState>, request: Request) -> Response {
    if !state.dashboard.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = request.uri().path().strip_prefix("/operator").unwrap_or("");
    let path = path.strip_prefix('/').unwrap_or(path);
    let files = embedded_dashboard_files();
    let file = files.iter().find(|(name, _)| *name == path).or_else(|| {
        if std::path::Path::new(path).extension().is_none() {
            files.iter().find(|(name, _)| *name == "index.html")
        } else {
            None
        }
    });
    let Some((name, bytes)) = file else {
        return apply_dashboard_security_headers(StatusCode::NOT_FOUND.into_response());
    };
    apply_dashboard_security_headers(
        (
            [
                (header::CONTENT_TYPE, content_type(name)),
                (header::CACHE_CONTROL, "no-cache".to_owned()),
            ],
            *bytes,
        )
            .into_response(),
    )
}

fn apply_dashboard_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; object-src 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

#[cfg(any(test, feature = "test-support"))]
fn test_control_router() -> Router<HttpState> {
    Router::new().route("/__test/runtime/restart", post(test_runtime_restart))
}

#[cfg(not(any(test, feature = "test-support")))]
fn test_control_router() -> Router<HttpState> {
    Router::new()
}

#[cfg(any(test, feature = "test-support"))]
async fn test_runtime_restart(State(state): State<HttpState>, request: Request) -> StatusCode {
    if !authorize(&state, &request) {
        return StatusCode::UNAUTHORIZED;
    }
    if request
        .headers()
        .get("x-open-compute-test-ack")
        .is_none_or(|value| value != "restart-generation")
    {
        return StatusCode::BAD_REQUEST;
    }
    match &state.test_runtime_restart {
        Some(restart) if restart() => StatusCode::ACCEPTED,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(crate) fn authorize(state: &HttpState, request: &Request) -> bool {
    let header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if let Some(secret) = &state.auth.admin_secret
        && bearer_matches(header, secret)
    {
        return true;
    }
    operator_session::dashboard_session_authorized(state, request)
}

fn request_id(request: &Request) -> RequestId {
    request
        .extensions()
        .get::<RequestId>()
        .copied()
        .unwrap_or_else(RequestId::generate)
}

pub(crate) fn platform_error_response(error: &PlatformError, request_id: RequestId) -> Response {
    let code = error.code();
    let status = match code {
        ErrorCode::AdminAuthRequired => StatusCode::UNAUTHORIZED,
        ErrorCode::InstanceNotFound
        | ErrorCode::WorkerNotFound
        | ErrorCode::VersionNotFound
        | ErrorCode::RouteNotFound
        | ErrorCode::EntrypointNotFound
        | ErrorCode::ResourceNotFound => StatusCode::NOT_FOUND,
        ErrorCode::WorkerDeleted => StatusCode::GONE,
        ErrorCode::WorkerNameConflict | ErrorCode::RouteConflict => StatusCode::CONFLICT,
        ErrorCode::VersionNotReady
        | ErrorCode::VersionActive
        | ErrorCode::VersionReferenced
        | ErrorCode::ServiceTargetReferenced
        | ErrorCode::QueueConsumerGenerationStale
        | ErrorCode::IdempotencyConflict
        | ErrorCode::AssetUploadIncomplete
        | ErrorCode::AssetUploadConflict => StatusCode::CONFLICT,
        ErrorCode::BundleTooLarge | ErrorCode::LimitInvalid | ErrorCode::AssetLimitExceeded => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        ErrorCode::BundleRuntimeInvalid
        | ErrorCode::CompatibilityUnsupported
        | ErrorCode::AssetConfigUnsupported => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::RuntimeUnavailable
        | ErrorCode::ArtifactUnavailable
        | ErrorCode::CacheUnavailable
        | ErrorCode::AssetStorageUnavailable
        | ErrorCode::SchedulerUnavailable
        | ErrorCode::SchedulerCorrupt
        | ErrorCode::SchedulerBusy
        | ErrorCode::PlatformUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ResourceLimitExceeded | ErrorCode::QuotaExceeded | ErrorCode::AdmissionBusy => {
            StatusCode::TOO_MANY_REQUESTS
        }
        ErrorCode::StoragePressure | ErrorCode::DiskHardLimit => StatusCode::INSUFFICIENT_STORAGE,
        ErrorCode::Internal
        | ErrorCode::CacheCorrupt
        | ErrorCode::RuntimeResultUnknown
        | ErrorCode::VersionInvariantViolation
        | ErrorCode::ArtifactIntegrityError
        | ErrorCode::AssetIntegrityError => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    let mut response = (
        status,
        Json(serde_json::json!({
            "ok": false,
            "error": {
                "code": code.as_str(),
                "message": error.message(),
                "requestId": request_id,
            }
        })),
    )
        .into_response();
    response.extensions_mut().insert(ProductErrorCode(code));
    response
}

async fn fallback(method: Method) -> StatusCode {
    if matches!(
        method,
        Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::METHOD_NOT_ALLOWED
    }
}

async fn bounds_middleware(
    State(state): State<HttpState>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let start = Instant::now();
    if request.extensions().get::<MatchedPath>().is_some()
        && request.method() != Method::GET
        && request.method() != Method::HEAD
        && matches!(
            request.uri().path(),
            "/health/live" | "/health/ready" | "/metrics"
        )
    {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let mut header_total = 0_usize;
    for (name, value) in request.headers() {
        if value.len() > MAX_HEADER_BYTES || name.as_str().len() > 256 {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        header_total = header_total
            .saturating_add(name.as_str().len())
            .saturating_add(value.len());
        if header_total > MAX_HEADER_TOTAL {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    let body_limit = if request.uri().path().starts_with("/v2/") {
        state
            .container_service()
            .and_then(|service| usize::try_from(service.registry_request_bytes()).ok())
            .unwrap_or(MAX_BODY)
    } else if request.uri().path().starts_with("/git/") {
        usize::try_from(state.artifact_api().max_request_bytes()).unwrap_or(MAX_V4_BODY)
    } else if is_worker_upload_route(request.method(), request.extensions().get::<MatchedPath>()) {
        workers_http::v4::multipart::MAX_BODY_BYTES
    } else if request.uri().path().starts_with("/client/v4/") {
        MAX_V4_BODY
    } else {
        MAX_BODY
    };
    // Only registered control routes use this cap. Tenant ingress is the
    // fallback (including custom hosts) and is bounded while streaming to workerd.
    if request.extensions().get::<MatchedPath>().is_some()
        && let Some(len) = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        && len > body_limit
    {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let id = RequestId::generate();
    request.extensions_mut().insert(id);
    let route = request.uri().path().to_owned();
    let is_mutation = !matches!(*request.method(), Method::GET | Method::HEAD);
    let method = bound_method(request.method());
    let mut response = next.run(request).await;
    if let Some(error) = response.extensions().get::<ProductErrorCode>()
        && let Some(operation) = product_operation(&route)
    {
        state
            .platform
            .metrics
            .observe_product_error(operation, error.0);
        if matches!(
            error.0,
            ErrorCode::QuotaExceeded
                | ErrorCode::AdmissionBusy
                | ErrorCode::StoragePressure
                | ErrorCode::DiskHardLimit
                | ErrorCode::PlatformUnavailable
        ) {
            state
                .platform
                .metrics
                .observe_admission(operation, Some(error.0));
        }
    } else if is_mutation
        && response.status().is_success()
        && let Some(operation) = product_operation(&route)
    {
        state.platform.metrics.observe_admission(operation, None);
    }
    let status = response.status().as_u16();
    response.headers_mut().insert(
        REQUEST_ID_HEADER,
        HeaderValue::from_str(&id.to_string()).unwrap_or(HeaderValue::from_static("invalid")),
    );
    tracing::info!(
        request_id = %id,
        route = %bound_route(&route),
        method,
        status,
        duration_ms = start.elapsed().as_millis() as u64,
        "http"
    );
    Ok(response)
}

async fn local_worker_host_first(
    State(state): State<HttpState>,
    request: Request,
    next: Next,
) -> Response {
    let managed = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(':')
                .next()
                .unwrap_or(value)
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase()
                .ends_with(".localhost")
        });
    if managed {
        workers_http::local_ingress(State(state), request).await
    } else {
        next.run(request).await
    }
}

fn is_worker_upload_route(method: &Method, matched: Option<&MatchedPath>) -> bool {
    matches!(
        (method, matched.map(MatchedPath::as_str)),
        (
            &Method::PUT,
            Some("/client/v4/accounts/{account}/workers/scripts/{script}")
        ) | (
            &Method::POST,
            Some("/client/v4/accounts/{account}/workers/scripts/{script}/versions")
        )
    )
}

fn product_operation(path: &str) -> Option<OperationClass> {
    if path.contains("/workers") {
        Some(OperationClass::Workers)
    } else if path.contains("/kv/") {
        Some(OperationClass::Kv)
    } else if path.contains("/r2/") {
        Some(OperationClass::R2)
    } else if path.contains("/d1/") {
        Some(OperationClass::D1)
    } else if path.contains("/durable-objects/") {
        Some(OperationClass::DurableObjects)
    } else if path.contains("/queues") {
        Some(OperationClass::Scheduler)
    } else {
        None
    }
}

fn bound_route(path: &str) -> &'static str {
    match path {
        "/health/live" => "/health/live",
        "/health/ready" => "/health/ready",
        "/metrics" => "/metrics",
        _ if path.starts_with("/client/v4/accounts/") => "/client/v4/accounts/:account/*",
        _ if path.starts_with("/client/v4/open-compute/") => "/client/v4/open-compute/*",
        _ if path.starts_with("/client/v4/deploy-hooks/") => "/client/v4/deploy-hooks/[REDACTED]",
        _ if path.starts_with("/client/v4/builds/webhooks/") => {
            "/client/v4/builds/webhooks/:provider/:connection"
        }
        _ => "/other",
    }
}

fn bound_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        _ => "OTHER",
    }
}

/// Bind a TCP listener on `addr`.
pub async fn bind(addr: std::net::SocketAddr) -> Result<TcpListener, PlatformError> {
    #[cfg(windows)]
    let listener = {
        use std::os::windows::io::AsSocket as _;
        let socket = if addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        }
        .map_err(|error| {
            tracing::error!(%addr, %error, "failed to create shared listener socket");
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to bind shared HTTP listener",
            )
        })?;
        open_compute_host::set_exclusive_addr_use(socket.as_socket()).map_err(|error| {
            tracing::error!(%addr, %error, "failed to set SO_EXCLUSIVEADDRUSE on shared listener");
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to bind shared HTTP listener",
            )
        })?;
        socket.bind(addr).map_err(|error| {
            tracing::error!(%addr, %error, "failed to bind shared listener");
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to bind shared HTTP listener",
            )
        })?;
        socket.listen(1024).map_err(|error| {
            tracing::error!(%addr, %error, "failed to listen on shared listener");
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to bind shared HTTP listener",
            )
        })?
    };
    #[cfg(not(windows))]
    let listener = TcpListener::bind(addr).await.map_err(|error| {
        tracing::error!(%addr, %error, "failed to bind shared listener");
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "failed to bind shared HTTP listener",
        )
    })?;
    Ok(listener)
}

/// Disable Nagle (`TCP_NODELAY`) on an accepted TCP socket.
///
/// HTTP/1 responses are often two small writes: the headers and body, then the
/// chunked terminator. With Nagle left on, that second write waits for the
/// peer's delayed ACK. A failed `setsockopt` is logged and the connection is
/// kept.
pub(crate) fn disable_nagle(stream: &mut tokio::net::TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "failed to disable Nagle on accepted TCP socket");
    }
}

/// Apply [`disable_nagle`] to every socket accepted from `listener`.
///
/// Linux does not inherit `TCP_NODELAY` from the listening socket, so the
/// option is set after accept. Unix listeners are left unchanged: Nagle does
/// not apply to `AF_UNIX`.
pub(crate) fn nodelay_listener(
    listener: TcpListener,
) -> axum::serve::TapIo<TcpListener, fn(&mut tokio::net::TcpStream)> {
    axum::serve::ListenerExt::tap_io(listener, disable_nagle)
}

/// Serve a router until `shutdown` resolves.
pub async fn serve_until(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), PlatformError> {
    axum::serve(
        nodelay_listener(listener),
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(|_| PlatformError::new(ErrorCode::ConfigInvalid, "health listener failed"))
}

/// Serve a router until `shutdown` resolves, then force-exit waiting once `drain_timeout` elapses.
pub async fn serve_until_bounded(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    drain_timeout: std::time::Duration,
) -> Result<(), PlatformError> {
    let (graceful_tx, graceful_rx) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(async move {
        axum::serve(
            nodelay_listener(listener),
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = graceful_rx.await;
        })
        .await
        .map_err(|_| PlatformError::new(ErrorCode::ConfigInvalid, "health listener failed"))
    });
    shutdown.await;
    let _ = graceful_tx.send(());
    if let Ok(result) = tokio::time::timeout(drain_timeout, &mut server).await {
        return result.unwrap_or_else(|_| {
            Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "health listener failed",
            ))
        });
    }
    server.abort();
    let _ = server.await;
    Ok(())
}

/// Private, mode-0600 Unix socket owned by the active platform process.
#[cfg(unix)]
pub struct PrivateUnixListener {
    listener: Option<tokio::net::UnixListener>,
    path: PathBuf,
}

#[cfg(unix)]
impl PrivateUnixListener {
    pub fn bind(path: PathBuf) -> Result<Self, PlatformError> {
        if !crate::instance_control::unix_socket_path_is_valid(&path) {
            return Err(private_socket_error());
        }
        let parent = path.parent().ok_or_else(private_socket_error)?;
        std::fs::create_dir_all(parent).map_err(|_| private_socket_error())?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| private_socket_error())?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => {
                std::fs::remove_file(&path).map_err(|_| private_socket_error())?;
            }
            Ok(_) => return Err(private_socket_error()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(private_socket_error()),
        }
        let listener = tokio::net::UnixListener::bind(&path).map_err(|_| private_socket_error())?;
        if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_err() {
            let _ = std::fs::remove_file(&path);
            return Err(private_socket_error());
        }
        Ok(Self {
            listener: Some(listener),
            path,
        })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn take_listener(&mut self) -> Result<tokio::net::UnixListener, PlatformError> {
        self.listener.take().ok_or_else(private_socket_error)
    }

    pub(crate) async fn serve_gateway(
        mut self,
        router: Router,
        caddy_pid: Arc<AtomicI32>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), PlatformError> {
        let listener = self.take_listener()?;
        axum::serve(
            TrustedCaddyListener {
                listener,
                caddy_pid,
            },
            router,
        )
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|_| private_socket_error())
    }
}

#[cfg(unix)]
struct TrustedCaddyListener {
    listener: tokio::net::UnixListener,
    caddy_pid: Arc<AtomicI32>,
}

#[cfg(unix)]
impl axum::serve::Listener for TrustedCaddyListener {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, address)) => {
                    let expected = self.caddy_pid.load(Ordering::Acquire);
                    if expected > 0
                        && stream.peer_cred().is_ok_and(|credentials| {
                            credentials.pid() == Some(expected)
                                && credentials.uid() == rustix::process::getuid().as_raw()
                        })
                    {
                        return (stream, address);
                    }
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

#[cfg(unix)]
impl Drop for PrivateUnixListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Private local listener carrying internal daemon <-> workerd traffic.
#[cfg(unix)]
pub type InternalListener = PrivateUnixListener;
/// Private local listener carrying internal daemon <-> workerd traffic.
#[cfg(windows)]
pub type InternalListener = LoopbackMtlsListener;

/// Ephemeral loopback HTTPS listener enforcing per-generation mTLS client certs.
#[cfg(windows)]
pub struct LoopbackMtlsListener {
    listener: TcpListener,
    addr: std::net::SocketAddr,
    tls_acceptor: tokio_rustls::TlsAcceptor,
}

#[cfg(windows)]
impl LoopbackMtlsListener {
    /// Bind `127.0.0.1:0` with `SO_EXCLUSIVEADDRUSE` and require mTLS client certs.
    pub fn bind(tls_server_config: Arc<rustls::ServerConfig>) -> Result<Self, PlatformError> {
        use std::os::windows::io::AsSocket as _;
        let socket = tokio::net::TcpSocket::new_v4().map_err(|_| private_socket_error())?;
        open_compute_host::set_exclusive_addr_use(socket.as_socket())
            .map_err(|_| private_socket_error())?;
        let loopback = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        socket.bind(loopback).map_err(|_| private_socket_error())?;
        let listener = socket.listen(256).map_err(|_| private_socket_error())?;
        let addr = listener.local_addr().map_err(|_| private_socket_error())?;
        Ok(Self {
            listener,
            addr,
            tls_acceptor: tokio_rustls::TlsAcceptor::from(tls_server_config),
        })
    }

    /// Actual bound loopback socket address (never port 0).
    #[must_use]
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// Serve an Axum router over HTTP/1.1 + mTLS until `shutdown` resolves.
    pub async fn serve(
        self,
        router: Router,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), PlatformError> {
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut shutdown = std::pin::pin!(shutdown);
        let mut tasks = tokio::task::JoinSet::new();
        let builder = hyper::server::conn::http1::Builder::new();
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((mut stream, _)) => {
                            disable_nagle(&mut stream);
                            let acceptor = self.tls_acceptor.clone();
                            let service = hyper_util::service::TowerToHyperService::new(router.clone());
                            let builder = builder.clone();
                            let mut conn_stop = stop_rx.clone();
                            tasks.spawn(async move {
                                let Ok(Ok(tls)) = tokio::time::timeout(
                                    std::time::Duration::from_secs(5),
                                    acceptor.accept(stream),
                                ).await else {
                                    return;
                                };
                                let io = hyper_util::rt::TokioIo::new(tls);
                                let conn = builder.serve_connection(io, service).with_upgrades();
                                tokio::pin!(conn);
                                tokio::select! {
                                    _ = conn.as_mut() => {}
                                    _ = conn_stop.changed() => {
                                        conn.as_mut().graceful_shutdown();
                                        let _ = tokio::time::timeout(
                                            std::time::Duration::from_secs(2),
                                            conn,
                                        ).await;
                                    }
                                }
                            });
                        }
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        let _ = stop_tx.send(true);
        drop(stop_rx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

/// Private Windows named-pipe upstream listener for the managed Caddy gateway.
#[cfg(windows)]
pub struct PrivateGatewayPipeListener {
    listener: open_compute_host::LocalPipeListener,
    pipe_name: String,
}

#[cfg(windows)]
impl PrivateGatewayPipeListener {
    /// Bind an owner-private local named pipe for Caddy reverse-proxy upstream traffic.
    pub fn bind(pipe_name: &str) -> Result<Self, PlatformError> {
        let listener = open_compute_host::LocalPipeListener::bind(pipe_name, 64)
            .map_err(|_| private_socket_error())?;
        Ok(Self {
            listener,
            pipe_name: pipe_name.to_owned(),
        })
    }

    /// Named-pipe endpoint string (`\\.\pipe\...`).
    #[must_use]
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub(crate) async fn serve_gateway(
        mut self,
        router: Router,
        _caddy_pid: Arc<AtomicI32>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), PlatformError> {
        let expected_sid =
            open_compute_host::current_user_sid().map_err(|_| private_socket_error())?;
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut shutdown = std::pin::pin!(shutdown);
        let mut tasks = tokio::task::JoinSet::new();
        let builder = hyper::server::conn::http1::Builder::new();
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok(stream) => {
                            let expected_sid = expected_sid.clone();
                            let service = hyper_util::service::TowerToHyperService::new(router.clone());
                            let builder = builder.clone();
                            let mut conn_stop = stop_rx.clone();
                            tasks.spawn(async move {
                                // Enforce caller SID on the first read (Win32 ImpersonateNamedPipeClient
                                // requires at least 1 byte read before peer_sid succeeds).
                                let checked = SidCheckedIo {
                                    inner: stream,
                                    expected_sid,
                                    verified: false,
                                };
                                let io = hyper_util::rt::TokioIo::new(checked);
                                let conn = builder.serve_connection(io, service).with_upgrades();
                                tokio::pin!(conn);
                                tokio::select! {
                                    _ = conn.as_mut() => {}
                                    _ = conn_stop.changed() => {
                                        conn.as_mut().graceful_shutdown();
                                        let _ = tokio::time::timeout(
                                            std::time::Duration::from_secs(2),
                                            conn,
                                        ).await;
                                    }
                                }
                            });
                        }
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        self.listener.close();
        let _ = stop_tx.send(true);
        drop(stop_rx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

#[cfg(windows)]
struct SidCheckedIo {
    inner: open_compute_host::LocalPipeStream,
    expected_sid: String,
    verified: bool,
}

#[cfg(windows)]
impl tokio::io::AsyncRead for SidCheckedIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if !self.verified
            && let std::task::Poll::Ready(Ok(())) = &poll
            && buf.filled().len() > before
        {
            let sid = self.inner.peer_sid()?;
            if sid != self.expected_sid && sid != "S-1-5-18" && sid != "S-1-5-32-544" {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "gateway upstream peer SID is not authorized",
                )));
            }
            self.verified = true;
        }
        poll
    }
}

#[cfg(windows)]
impl tokio::io::AsyncWrite for SidCheckedIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn private_socket_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "private gateway upstream is unavailable",
    )
}

impl HttpState {
    /// Health coordinator handle.
    #[must_use]
    pub fn health(&self) -> &HealthCoordinator {
        &self.platform.health
    }
}

/// Empty body type alias used by tests.
pub type EmptyBody = Body;

#[cfg(all(test, unix))]
#[path = "http_tests.rs"]
mod coverage_tests;
