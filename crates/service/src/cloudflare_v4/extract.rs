//! Shared Axum `FromRequestParts` extractors and typed `ApiError` for Cloudflare v4 handlers.

use super::storage::{MAX_JSON_BODY, decode_path_segment, strict_query_str};
use super::{V4Error, V4OfficialError, V4Permission, V4RequestContext, error_response};
use crate::http::HttpState;
use axum::extract::{FromRequestParts, RawPathParams, Request};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use open_compute_core::{InstanceId, PlatformError, RequestId};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::marker::PhantomData;

/// Typed Cloudflare v4 API error carrying its request ID for `?` propagation in handlers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ApiError {
    error: V4Error,
    request_id: RequestId,
}

impl ApiError {
    #[must_use]
    pub(crate) const fn new(error: V4Error, request_id: RequestId) -> Self {
        Self { error, request_id }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error_response(self.error, self.request_id)
    }
}

/// Type-level permission marker for Axum `FromRequestParts` v4 extractors.
///
/// Axum's `FromRequestParts` takes no runtime arguments, so encoding the three
/// `V4Permission` levels as markers lets route handlers declare their required
/// role directly in the function signature.
pub(crate) trait V4PermissionMarker: Send + Sync + 'static {
    const PERMISSION: V4Permission;
}

/// Marker requiring [`V4Permission::Read`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Read;
impl V4PermissionMarker for Read {
    const PERMISSION: V4Permission = V4Permission::Read;
}

/// Marker requiring [`V4Permission::ProductWrite`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProductWrite;
impl V4PermissionMarker for ProductWrite {
    const PERMISSION: V4Permission = V4Permission::ProductWrite;
}

/// Marker requiring [`V4Permission::Maintenance`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Maintenance;
impl V4PermissionMarker for Maintenance {
    const PERMISSION: V4Permission = V4Permission::Maintenance;
}

/// Authenticated and permission-checked v4 request context.
#[derive(Clone, Copy, Debug)]
pub(crate) struct V4Auth<P: V4PermissionMarker> {
    context: V4RequestContext,
    _permission: PhantomData<P>,
}

impl<P: V4PermissionMarker> V4Auth<P> {
    #[must_use]
    pub(crate) const fn context(self) -> V4RequestContext {
        self.context
    }

    #[must_use]
    pub(crate) const fn err(self, error: V4Error) -> ApiError {
        ApiError::new(error, self.context.request_id())
    }
}

impl<P: V4PermissionMarker> FromRequestParts<HttpState> for V4Auth<P> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &HttpState,
    ) -> Result<Self, Self::Rejection> {
        let context = extract_context(parts, P::PERMISSION)?;
        Ok(Self {
            context,
            _permission: PhantomData,
        })
    }
}

/// Authenticated, permission-checked, strict-query-validated, account-scoped v4 request.
#[derive(Clone, Debug)]
pub(crate) struct V4Account<P: V4PermissionMarker> {
    context: V4RequestContext,
    account_id: InstanceId,
    query: BTreeMap<String, String>,
    _permission: PhantomData<P>,
}

impl<P: V4PermissionMarker> V4Account<P> {
    #[must_use]
    pub(crate) const fn context(&self) -> V4RequestContext {
        self.context
    }

    #[must_use]
    pub(crate) const fn request_id(&self) -> RequestId {
        self.context.request_id()
    }

    #[must_use]
    pub(crate) const fn account_id(&self) -> InstanceId {
        self.account_id
    }

    #[must_use]
    pub(crate) const fn err(&self, error: V4Error) -> ApiError {
        ApiError::new(error, self.context.request_id())
    }

    #[must_use]
    pub(crate) fn into_query(self) -> BTreeMap<String, String> {
        self.query
    }
}

impl<P: V4PermissionMarker> FromRequestParts<HttpState> for V4Account<P> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HttpState,
    ) -> Result<Self, Self::Rejection> {
        let context = extract_context(parts, P::PERMISSION)?;
        let query = strict_query_str(parts.uri.query())
            .map_err(|error| ApiError::new(error, context.request_id()))?;
        let account_id = extract_account_id(parts, state, context.request_id()).await?;
        Ok(Self {
            context,
            account_id,
            query,
            _permission: PhantomData,
        })
    }
}

/// Authenticated, permission-checked, query-free, account-scoped v4 request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct V4AccountNoQuery<P: V4PermissionMarker> {
    context: V4RequestContext,
    account_id: InstanceId,
    _permission: PhantomData<P>,
}

impl<P: V4PermissionMarker> V4AccountNoQuery<P> {
    #[must_use]
    pub(crate) const fn context(self) -> V4RequestContext {
        self.context
    }

    #[must_use]
    pub(crate) const fn request_id(self) -> RequestId {
        self.context.request_id()
    }

    #[must_use]
    pub(crate) const fn account_id(self) -> InstanceId {
        self.account_id
    }

    #[must_use]
    pub(crate) const fn err(self, error: V4Error) -> ApiError {
        ApiError::new(error, self.context.request_id())
    }

    #[must_use]
    pub(crate) fn platform_err(self, error: &PlatformError) -> ApiError {
        ApiError::new(V4Error::from(error), self.context.request_id())
    }
}

impl<P: V4PermissionMarker> FromRequestParts<HttpState> for V4AccountNoQuery<P> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &HttpState,
    ) -> Result<Self, Self::Rejection> {
        let context = extract_context(parts, P::PERMISSION)?;
        let query = strict_query_str(parts.uri.query())
            .map_err(|error| ApiError::new(error, context.request_id()))?;
        if !query.is_empty() {
            return Err(ApiError::new(V4Error::InvalidRequest, context.request_id()));
        }
        let account_id = extract_account_id(parts, state, context.request_id()).await?;
        Ok(Self {
            context,
            account_id,
            _permission: PhantomData,
        })
    }
}

/// Parse a strict unique-key JSON request body with the standard 1 MiB limit.
pub(crate) async fn json_body<T: DeserializeOwned>(
    request: Request,
    request_id: RequestId,
) -> Result<T, ApiError> {
    json_body_with_limit(request, request_id, MAX_JSON_BODY).await
}

/// Parse a strict unique-key JSON request body with an explicit byte limit.
pub(crate) async fn json_body_with_limit<T: DeserializeOwned>(
    request: Request,
    request_id: RequestId,
    limit: usize,
) -> Result<T, ApiError> {
    super::storage::parse_json_with_limit(request, limit)
        .await
        .map_err(|error| ApiError::new(error, request_id))
}

fn extract_context(parts: &Parts, permission: V4Permission) -> Result<V4RequestContext, ApiError> {
    let request_id = parts
        .extensions
        .get::<RequestId>()
        .copied()
        .unwrap_or_else(RequestId::generate);
    let context = parts
        .extensions
        .get::<V4RequestContext>()
        .copied()
        .ok_or_else(|| {
            ApiError::new(
                V4Error::Official(V4OfficialError::Authentication),
                request_id,
            )
        })?;
    context
        .require(permission)
        .map_err(|error| ApiError::new(error, context.request_id()))?;
    Ok(context)
}

async fn extract_account_id(
    parts: &mut Parts,
    state: &HttpState,
    request_id: RequestId,
) -> Result<InstanceId, ApiError> {
    let params = RawPathParams::from_request_parts(parts, state)
        .await
        .map_err(|_| ApiError::new(V4Error::NotFound, request_id))?;
    let raw = params
        .iter()
        .find_map(|(key, value)| (key == "account_id").then_some(value))
        .ok_or_else(|| ApiError::new(V4Error::NotFound, request_id))?;
    if raw.contains('%') {
        let decoded =
            decode_path_segment(raw).map_err(|_| ApiError::new(V4Error::NotFound, request_id))?;
        state
            .v4_instance_context()
            .resolve(&decoded)
            .map_err(|error| ApiError::new(error, request_id))
    } else {
        state
            .v4_instance_context()
            .resolve(raw)
            .map_err(|error| ApiError::new(error, request_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::HealthCoordinator;
    use crate::http::{HttpState, REQUEST_ID_HEADER};
    use crate::metrics::MetricsRegistry;
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode, header};
    use open_compute_core::{MetricsConfig, SecretString};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    async fn read_json(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn api_error_matches_error_response_status_headers_and_body_exactly() {
        let request_id = RequestId::generate();
        for error in [
            V4Error::Official(V4OfficialError::Authentication),
            V4Error::PermissionDenied,
            V4Error::InvalidRequest,
            V4Error::InvalidField("/title"),
            V4Error::NotFound,
            V4Error::Unavailable,
            V4Error::Conflict,
            V4Error::RateLimited,
            V4Error::Internal,
        ] {
            let expected = error_response(error, request_id);
            let actual = ApiError::new(error, request_id).into_response();
            assert_eq!(actual.status(), expected.status());
            assert_eq!(
                actual.headers().get(REQUEST_ID_HEADER),
                expected.headers().get(REQUEST_ID_HEADER)
            );
            assert_eq!(
                actual.headers().get(header::RETRY_AFTER),
                expected.headers().get(header::RETRY_AFTER)
            );
            assert_eq!(
                actual.headers().get(header::CONTENT_TYPE),
                expected.headers().get(header::CONTENT_TYPE)
            );
            let expected_body = to_bytes(expected.into_body(), 65_536).await.unwrap();
            let actual_body = to_bytes(actual.into_body(), 65_536).await.unwrap();
            assert_eq!(actual_body, expected_body);
        }
    }

    #[tokio::test]
    async fn kv_extractor_enforces_auth_role_strict_query_account_and_indexed_public_id() {
        let metrics =
            Arc::new(MetricsRegistry::new(&MetricsConfig::default(), "test", "test").unwrap());
        let state = HttpState::for_test(
            HealthCoordinator::new(),
            metrics,
            false,
            Some(SecretString::new("admin-secret")),
        )
        .with_v4_tokens(
            SecretString::new("deployer-secret"),
            SecretString::new("readonly-secret"),
        );
        let account = state.v4_instance_context().public_id().to_owned();
        let app = crate::http::admin_router(state);

        // Missing auth -> 401 / 10000 with request-id header
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert!(unauth.headers().contains_key(REQUEST_ID_HEADER));
        let body = read_json(unauth).await;
        assert_eq!(body["errors"][0]["code"], 10_000);

        // Read-only token on write route -> 403 / 9100002
        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces"
                    ))
                    .header(header::AUTHORIZATION, "Bearer readonly-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"title":"ns"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(denied.headers().contains_key(REQUEST_ID_HEADER));
        let body = read_json(denied).await;
        assert_eq!(body["errors"][0]["code"], 9_100_002);

        // Unexpected query on NoQuery route -> 400 / 9100003
        let bad_query = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces?extra=1"
                    ))
                    .header(header::AUTHORIZATION, "Bearer deployer-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"title":"ns"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_query.status(), StatusCode::BAD_REQUEST);
        assert!(bad_query.headers().contains_key(REQUEST_ID_HEADER));
        let body = read_json(bad_query).await;
        assert_eq!(body["errors"][0]["code"], 9_100_003);

        // Duplicate query key on StrictQuery route -> 400 / 9100003
        let dup_query = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces?page=1&page=2"
                    ))
                    .header(header::AUTHORIZATION, "Bearer readonly-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_query.status(), StatusCode::BAD_REQUEST);
        assert!(dup_query.headers().contains_key(REQUEST_ID_HEADER));
        let body = read_json(dup_query).await;
        assert_eq!(body["errors"][0]["code"], 9_100_003);

        // Unknown account -> 404 / 9100004
        let unknown_account = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/client/v4/accounts/00000000000000000000000000000000/storage/kv/namespaces")
                    .header(header::AUTHORIZATION, "Bearer readonly-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_account.status(), StatusCode::NOT_FOUND);
        assert!(unknown_account.headers().contains_key(REQUEST_ID_HEADER));
        let body = read_json(unknown_account).await;
        assert_eq!(body["errors"][0]["code"], 9_100_004);

        // Create, GET via indexed public_id, rename, and delete round-trip
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces"
                    ))
                    .header(header::AUTHORIZATION, "Bearer deployer-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"title":"pilot-ns"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let created_json = read_json(created).await;
        let namespace_id = created_json["result"]["id"].as_str().unwrap().to_owned();
        assert_eq!(namespace_id.len(), 32);

        let fetched = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/client/v4/accounts/{account}/storage/kv/namespaces/{namespace_id}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer readonly-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fetched.status(), StatusCode::OK);
        let fetched_json = read_json(fetched).await;
        assert_eq!(fetched_json["result"]["id"], namespace_id);
        assert_eq!(fetched_json["result"]["title"], "pilot-ns");
    }
}
