//! Private Unix socket ingestion endpoint for the platform tail consumer.

use crate::observability::ObservabilityService;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
#[cfg(any(unix, test))]
use open_compute_core::ErrorCode;
use open_compute_core::PlatformError;
use std::future::Future;
use std::sync::Arc;

const MAX_BODY: usize = 256 * 1024;

#[derive(Clone)]
struct BackendState {
    service: Arc<ObservabilityService>,
}

/// Bind the private observability backend to an private Unix socket.
#[cfg(unix)]
pub(crate) async fn bind_observability_backend(
    path: &std::path::Path,
) -> Result<crate::http::PrivateUnixListener, PlatformError> {
    crate::http::PrivateUnixListener::bind(path.to_owned())
}

/// Serve private platform collector envelopes without public middleware.
pub(crate) async fn serve_observability_backend(
    #[cfg_attr(windows, allow(unused_mut))] mut listener: crate::http::InternalListener,
    service: Arc<ObservabilityService>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), PlatformError> {
    let router = Router::new()
        .route("/internal/observability/v1/ingest", post(ingest))
        .with_state(BackendState { service });
    #[cfg(unix)]
    {
        axum::serve(listener.take_listener()?, router.into_make_service())
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(|_| unavailable("private observability backend listener failed"))
    }
    #[cfg(windows)]
    {
        listener.serve(router, shutdown).await
    }
}

async fn ingest(State(state): State<BackendState>, request: Request) -> Response {
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|value| value > MAX_BODY)
    {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(bytes) = to_bytes(request.into_body(), MAX_BODY).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    match state.service.ingest(&bytes) {
        Ok(()) => {
            state.service.observe_ingest_result(true);
            StatusCode::ACCEPTED.into_response()
        }
        Err(error) => {
            state.service.observe_ingest_result(false);
            tracing::warn!(
                code = error.code().as_str(),
                "observability collector envelope rejected"
            );
            StatusCode::UNPROCESSABLE_ENTITY.into_response()
        }
    }
}

#[cfg(any(unix, test))]
fn unavailable(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::RuntimeUnavailable, message)
}

#[cfg(test)]
#[path = "observability_backend_tests.rs"]
mod tests;
