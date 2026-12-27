//! Internal `loader-host` Cache management bridge over the private runtime ingress channel.

use super::*;

const CACHE_ADMIN_PURGE_URI: &str = "http://runtime/internal/admin/cache/purge";
const CACHE_ADMIN_STATS_URI: &str = "http://runtime/internal/admin/cache/stats";
const MAX_CACHE_ADMIN_RESPONSE: usize = 64 * 1024;

/// Trusted management purge request forwarded to `loader-host`'s `CacheDirectory` bridge.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheAdminPurgeRequest {
    /// Owning instance authority.
    pub instance_id: InstanceId,
    /// Owning Worker authority.
    pub worker_id: WorkerId,
    /// Optional version scope for version-isolated automatic cache entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<VersionId>,
    /// Optional entrypoint scope for automatic cache entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Optional cross-version cache policy scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_version_cache: Option<bool>,
    /// Optional named Cache API namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_name: Option<String>,
    /// Optional exact target URL for single-entry purge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
    /// Optional cache tags to purge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Optional URL path prefixes to purge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path_prefixes: Vec<String>,
    /// Whether to purge every cached entry owned by the Worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge_everything: Option<bool>,
}

impl CacheAdminPurgeRequest {
    /// Construct a Worker-wide purge request for Script deletion or recovery.
    #[must_use]
    pub fn purge_worker(instance_id: InstanceId, worker_id: WorkerId) -> Self {
        Self {
            instance_id,
            worker_id,
            version_id: None,
            entrypoint: None,
            cross_version_cache: None,
            cache_name: None,
            target_url: None,
            tags: Vec::new(),
            path_prefixes: Vec::new(),
            purge_everything: Some(true),
        }
    }
}

/// Response returned by `POST /internal/admin/cache/purge`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CacheAdminPurgeResponse {
    /// Whether `loader-host` completed the purge against `CacheDirectory`.
    pub success: bool,
    /// Number of purged cache entries.
    #[serde(default)]
    pub deleted: u64,
    /// Single-URL purge indicator when `targetUrl` was specified.
    #[serde(default)]
    pub purged: Option<bool>,
    /// Upstream `CacheDirectory` status code for single-URL purge.
    #[serde(default)]
    pub status: Option<u16>,
}

/// Optional scope filter for `POST /internal/admin/cache/stats`.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheAdminStatsRequest {
    /// Optional instance filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<InstanceId>,
    /// Optional Worker filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<WorkerId>,
}

/// Cache inventory returned by `POST /internal/admin/cache/stats`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CacheAdminStats {
    /// Whether `loader-host` succeeded.
    #[serde(default)]
    pub success: bool,
    /// Tracked live cache entry count.
    #[serde(default)]
    pub entries: u64,
    /// Tracked cached body byte count.
    #[serde(default)]
    pub body_bytes: u64,
    /// Optional tracked metadata byte count.
    #[serde(default)]
    pub metadata_bytes: u64,
}

impl WorkerdTransport {
    /// Purge cached entries via `loader-host`'s private `CacheDirectory` admin endpoint.
    pub async fn purge_cache(
        &self,
        request: &CacheAdminPurgeRequest,
    ) -> Result<CacheAdminPurgeResponse, PlatformError> {
        let response: CacheAdminPurgeResponse = self
            .post_cache_admin(CACHE_ADMIN_PURGE_URI, request)
            .await?;
        if !response.success {
            return Err(cache_unavailable());
        }
        Ok(response)
    }

    /// Purge all cached entries belonging to one Worker via `loader-host`.
    pub async fn purge_worker_cache(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<u64, PlatformError> {
        let response = self
            .purge_cache(&CacheAdminPurgeRequest::purge_worker(
                instance_id,
                worker_id,
            ))
            .await?;
        Ok(response.deleted)
    }

    /// Inspect response-cache statistics via `loader-host` without opening `workerd`'s cache dir.
    pub async fn cache_stats(
        &self,
        instance_id: Option<InstanceId>,
        worker_id: Option<WorkerId>,
    ) -> Result<CacheAdminStats, PlatformError> {
        let endpoint = self
            .maintenance_endpoint()
            .map_err(|_| cache_unavailable())?;
        let response: CacheAdminStats = self
            .post_cache_admin_with_endpoint(
                endpoint,
                CACHE_ADMIN_STATS_URI,
                &CacheAdminStatsRequest {
                    instance_id,
                    worker_id,
                },
            )
            .await?;
        if !response.success {
            return Err(cache_unavailable());
        }
        Ok(response)
    }

    async fn post_cache_admin<Req, Resp>(
        &self,
        uri: &str,
        payload: &Req,
    ) -> Result<Resp, PlatformError>
    where
        Req: Serialize,
        Resp: for<'de> Deserialize<'de>,
    {
        let endpoint = self
            .ensure_endpoint()
            .await
            .map_err(|_| cache_unavailable())?;
        self.post_cache_admin_with_endpoint(endpoint, uri, payload)
            .await
    }

    async fn post_cache_admin_with_endpoint<Req, Resp>(
        &self,
        endpoint: EndpointSnapshot,
        uri: &str,
        payload: &Req,
    ) -> Result<Resp, PlatformError>
    where
        Req: Serialize,
        Resp: for<'de> Deserialize<'de>,
    {
        let mut evidence = None;
        let result = async {
            let body = serde_json::to_vec(payload).map_err(|_| cache_unavailable())?;
            let request = hyper::Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .map_err(|_| cache_unavailable())?;
            let response = match tokio::time::timeout(
                RESPONSE_HEADER_TIMEOUT,
                self.request_endpoint(&endpoint.ingress, request),
            )
            .await
            {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => {
                    evidence = Some(RuntimeFailureEvidence::ConnectFailed);
                    return Err(cache_unavailable());
                }
                Err(_) => {
                    evidence = Some(RuntimeFailureEvidence::ResponseHeaderTimeout);
                    return Err(cache_unavailable());
                }
            };
            if response.status() != StatusCode::OK {
                evidence = Some(RuntimeFailureEvidence::MalformedInternalResponse);
                return Err(cache_unavailable());
            }
            let bytes = match tokio::time::timeout(
                RESPONSE_HEADER_TIMEOUT,
                http_body_util::BodyExt::collect(Limited::new(
                    response.into_body(),
                    MAX_CACHE_ADMIN_RESPONSE,
                )),
            )
            .await
            {
                Ok(Ok(collected)) => collected.to_bytes(),
                Ok(Err(_)) => {
                    evidence = Some(RuntimeFailureEvidence::MalformedInternalResponse);
                    return Err(cache_unavailable());
                }
                Err(_) => {
                    evidence = Some(RuntimeFailureEvidence::ResponseHeaderTimeout);
                    return Err(cache_unavailable());
                }
            };
            serde_json::from_slice::<Resp>(&bytes).map_err(|_| {
                evidence = Some(RuntimeFailureEvidence::MalformedInternalResponse);
                cache_unavailable()
            })
        }
        .await;
        if result.is_err() {
            let supervisor = self
                .supervisor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let (Some(supervisor), Some(startup_id)) = (supervisor, endpoint.startup_id) {
                supervisor.suspect_unhealthy(
                    startup_id,
                    evidence.unwrap_or(RuntimeFailureEvidence::ConnectFailed),
                );
            }
        }
        result
    }
}

fn cache_unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::CacheUnavailable,
        "runtime response cache is unavailable",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::routing::post;
    use tokio::net::UnixListener;

    async fn spawn_mock(app: Router) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("ingress.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (dir, socket)
    }

    #[tokio::test]
    async fn purge_and_stats_round_trip_over_private_runtime_bridge() {
        let recorded = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let recorded_purge = recorded.clone();
        let recorded_stats = recorded.clone();
        let app = Router::new()
            .route(
                "/internal/admin/cache/purge",
                post(move |axum::Json(payload): axum::Json<serde_json::Value>| {
                    let recorded_purge = recorded_purge.clone();
                    async move {
                        recorded_purge.lock().unwrap().push(payload);
                        axum::Json(serde_json::json!({
                            "success": true,
                            "deleted": 3,
                            "purged": true,
                            "status": 200
                        }))
                    }
                }),
            )
            .route(
                "/internal/admin/cache/stats",
                post(move |axum::Json(payload): axum::Json<serde_json::Value>| {
                    let recorded_stats = recorded_stats.clone();
                    async move {
                        recorded_stats.lock().unwrap().push(payload);
                        axum::Json(serde_json::json!({
                            "success": true,
                            "entries": 5,
                            "bodyBytes": 1024
                        }))
                    }
                }),
            );
        let (_dir, socket) = spawn_mock(app).await;
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let instance = InstanceId::generate();
        let worker = WorkerId::generate();

        let deleted = transport
            .purge_worker_cache(instance, worker)
            .await
            .unwrap();
        assert_eq!(deleted, 3);

        let stats = transport
            .cache_stats(Some(instance), Some(worker))
            .await
            .unwrap();
        assert_eq!(
            stats,
            CacheAdminStats {
                success: true,
                entries: 5,
                body_bytes: 1024,
                metadata_bytes: 0,
            }
        );

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["instanceId"], instance.to_string());
        assert_eq!(calls[0]["workerId"], worker.to_string());
        assert_eq!(calls[0]["purgeEverything"], true);
        assert_eq!(calls[1]["instanceId"], instance.to_string());
        assert_eq!(calls[1]["workerId"], worker.to_string());
    }

    #[tokio::test]
    async fn cache_admin_errors_fail_closed_with_cache_unavailable() {
        let app = Router::new().route(
            "/internal/admin/cache/purge",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
        let (_dir, socket) = spawn_mock(app).await;
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let err = transport
            .purge_worker_cache(InstanceId::generate(), WorkerId::generate())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::CacheUnavailable);
    }
}
