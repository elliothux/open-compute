//! Internal `loader-host` KV management and backup bridge over the private runtime ingress channel.

use super::*;
use open_compute_core::ResourceId;

const KV_ADMIN_KEYS_URI: &str = "http://runtime/internal/admin/kv/keys";
const KV_ADMIN_VALUES_GET_URI: &str = "http://runtime/internal/admin/kv/values/get";
const KV_ADMIN_METADATA_GET_URI: &str = "http://runtime/internal/admin/kv/metadata/get";
const KV_ADMIN_VALUES_PUT_URI: &str = "http://runtime/internal/admin/kv/values/put";
const KV_ADMIN_VALUES_DELETE_URI: &str = "http://runtime/internal/admin/kv/values/delete";
const KV_ADMIN_BULK_PUT_URI: &str = "http://runtime/internal/admin/kv/bulk/put";
const KV_ADMIN_BULK_GET_URI: &str = "http://runtime/internal/admin/kv/bulk/get";
const KV_ADMIN_BULK_DELETE_URI: &str = "http://runtime/internal/admin/kv/bulk/delete";
const KV_ADMIN_NAMESPACE_DELETE_URI: &str = "http://runtime/internal/admin/kv/namespace/delete";
const KV_ADMIN_EXPORT_URI: &str = "http://runtime/internal/admin/kv/export";
const KV_ADMIN_IMPORT_URI: &str = "http://runtime/internal/admin/kv/import";

const KV_NAMESPACE_HEADER: &str = "x-open-compute-kv-namespace";
const KV_KEY_BASE64_HEADER: &str = "x-open-compute-kv-key-base64";
const KV_EXPIRATION_HEADER: &str = "x-open-compute-kv-expiration";
const KV_EXPIRATION_TTL_HEADER: &str = "x-open-compute-kv-expiration-ttl";
const KV_METADATA_BASE64_HEADER: &str = "x-open-compute-kv-metadata-base64";

const MAX_KV_ADMIN_JSON_RESPONSE: usize = 16 * 1024 * 1024;
const MAX_KV_ADMIN_VALUE_RESPONSE: usize = 26 * 1024 * 1024;
const MAX_KV_ADMIN_BULK_RESPONSE: usize = 128 * 1024 * 1024;
const KV_ADMIN_BULK_TIMEOUT: Duration = Duration::from_secs(120);

/// Format the canonical `workerd` `KVNamespace` Durable Object `idFromName` key.
#[must_use]
pub fn kv_admin_namespace_name(instance_id: InstanceId, resource_id: ResourceId) -> String {
    open_compute_storage::kv::workerd_kv_namespace_name(instance_id, resource_id)
}

/// Request payload for `POST /internal/admin/kv/keys`.
#[derive(Clone, Debug, Serialize)]
pub struct KvAdminListKeysRequest {
    /// Canonical `<instance_id>:<resource_id>` namespace key.
    pub namespace: String,
    /// Optional key prefix filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Maximum keys to return (`1..=1000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
    /// Optional opaque pagination cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One listed key entry returned by `POST /internal/admin/kv/keys`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminListKey {
    /// UTF-8 key name.
    pub name: String,
    /// Optional expiration timestamp in Unix epoch seconds.
    #[serde(default)]
    pub expiration: Option<u64>,
    /// Optional parsed JSON metadata.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

/// Response payload returned by `POST /internal/admin/kv/keys`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminListKeysResponse {
    /// Listed keys in lexicographic order.
    #[serde(default)]
    pub keys: Vec<KvAdminListKey>,
    /// Whether the end of the namespace was reached.
    #[serde(default)]
    pub list_complete: bool,
    /// Cursor for the next page when `list_complete` is `false`.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Value returned by `POST /internal/admin/kv/values/get`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KvAdminValueResponse {
    /// Raw stored value bytes.
    pub value: Vec<u8>,
    /// Optional expiration timestamp in Unix epoch seconds.
    pub expiration: Option<u64>,
}

/// Parameters for `POST /internal/admin/kv/values/put`.
#[derive(Clone, Debug)]
pub struct KvAdminPutValueRequest<'a> {
    /// Canonical `<instance_id>:<resource_id>` namespace key.
    pub namespace: String,
    /// UTF-8 key name.
    pub key: &'a str,
    /// Raw value bytes.
    pub value: Vec<u8>,
    /// Optional absolute expiration in Unix epoch seconds.
    pub expiration: Option<u64>,
    /// Optional relative TTL in seconds (`>= 60`).
    pub expiration_ttl: Option<u64>,
    /// Optional serialized JSON metadata bytes.
    pub metadata_json: Option<Vec<u8>>,
}

/// One write item inside `POST /internal/admin/kv/bulk/put`.
#[derive(Clone, Debug, Serialize)]
pub struct KvAdminBulkPutItem {
    /// UTF-8 key name.
    pub key: String,
    /// Standard-base64 encoded raw value bytes.
    pub value_base64: String,
    /// Optional absolute expiration in Unix epoch seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration: Option<u64>,
    /// Optional relative TTL in seconds (`>= 60`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration_ttl: Option<u64>,
    /// Optional JSON metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// Result returned by `POST /internal/admin/kv/bulk/put` and `POST /internal/admin/kv/bulk/delete`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminBulkMutationResponse {
    /// Count of successfully applied keys.
    pub successful_key_count: usize,
    /// Keys that failed validation or storage limits.
    #[serde(default)]
    pub unsuccessful_keys: Vec<String>,
}

/// One entry returned inside `POST /internal/admin/kv/bulk/get`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminBulkGetEntry {
    /// Standard-base64 encoded raw value bytes.
    pub value_base64: String,
    /// Optional absolute expiration in Unix epoch seconds.
    #[serde(default)]
    pub expiration: Option<u64>,
    /// Optional JSON metadata.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

/// Result returned by `POST /internal/admin/kv/namespace/delete`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminDeleteNamespaceResponse {
    /// Whether namespace wipe succeeded.
    pub success: bool,
    /// Number of deleted keys.
    #[serde(default)]
    pub deleted_keys: u64,
}

/// One serialized live KV entry used by `export` and `import` backup snapshots.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct KvAdminSnapshotEntry {
    /// UTF-8 key name.
    pub key: String,
    /// Standard-base64 encoded raw value bytes.
    pub value_base64: String,
    /// Optional expiration timestamp in Unix epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration_ms: Option<i64>,
    /// Optional raw JSON metadata string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
}

/// One page returned by `POST /internal/admin/kv/export`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminExportResponse {
    /// Live unexpired entries in this page.
    #[serde(default)]
    pub entries: Vec<KvAdminSnapshotEntry>,
    /// Whether export has reached the end of the namespace.
    #[serde(default)]
    pub list_complete: bool,
    /// Monotonic shard mutation version observed for this page.
    pub mutation_version: u64,
    /// Effective expiration cutoff timestamp in Unix epoch milliseconds.
    pub as_of_ms: i64,
    /// Cursor for the next page when `list_complete` is `false`.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Result returned by `POST /internal/admin/kv/import`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct KvAdminImportResponse {
    /// Number of entries written into the target KV DO.
    #[serde(default)]
    pub imported: u64,
    /// Number of already-expired entries skipped during import.
    #[serde(default)]
    pub skipped_expired: u64,
}

#[derive(Serialize)]
struct NamespaceKeyBody<'a> {
    namespace: &'a str,
    key: &'a str,
}

#[derive(Serialize)]
struct NamespaceOnlyBody<'a> {
    namespace: &'a str,
}

#[derive(Serialize)]
struct BulkPutBody<'a> {
    namespace: &'a str,
    items: &'a [KvAdminBulkPutItem],
}

#[derive(Serialize)]
struct BulkKeysBody<'a> {
    namespace: &'a str,
    keys: &'a [String],
}

#[derive(Serialize)]
struct ExportBody<'a> {
    namespace: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_mutation_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of_ms: Option<i64>,
}

#[derive(Serialize)]
struct ImportBody<'a> {
    namespace: &'a str,
    entries: &'a [KvAdminSnapshotEntry],
}

#[derive(Deserialize)]
struct MetadataEnvelope {
    metadata: serde_json::Value,
}

#[derive(Deserialize)]
struct BulkGetEnvelope {
    entries: Vec<Option<KvAdminBulkGetEntry>>,
}

#[derive(Deserialize)]
struct SuccessEnvelope {
    success: bool,
}

impl WorkerdTransport {
    /// List keys in one KV namespace via `loader-host`.
    pub async fn kv_list_keys(
        &self,
        request: &KvAdminListKeysRequest,
    ) -> Result<KvAdminListKeysResponse, PlatformError> {
        self.post_kv_json(
            KV_ADMIN_KEYS_URI,
            request,
            MAX_KV_ADMIN_JSON_RESPONSE,
            RESPONSE_HEADER_TIMEOUT,
        )
        .await
    }

    /// Read one raw KV value via `loader-host`, returning `Ok(None)` when absent or expired.
    pub async fn kv_get_value(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Option<KvAdminValueResponse>, PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| kv_unavailable())?;
        let payload = serde_json::to_vec(&NamespaceKeyBody { namespace, key })
            .map_err(|_| kv_unavailable())?;
        let request = hyper::Request::builder()
            .method(Method::POST)
            .uri(KV_ADMIN_VALUES_GET_URI)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .map_err(|_| kv_unavailable())?;
        let response = self
            .send_kv_admin_request(&endpoint, request, RESPONSE_HEADER_TIMEOUT)
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status != StatusCode::OK {
            return Err(self.map_kv_admin_error(&endpoint, response).await);
        }
        let expiration = match response.headers().get(KV_EXPIRATION_HEADER) {
            Some(value) => {
                let parsed = value
                    .to_str()
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| {
                        self.mark_kv_suspect(
                            &endpoint,
                            RuntimeFailureEvidence::MalformedInternalResponse,
                        );
                        kv_unavailable()
                    })?;
                Some(parsed)
            }
            None => None,
        };
        let bytes = self
            .read_kv_body(
                &endpoint,
                response.into_body(),
                MAX_KV_ADMIN_VALUE_RESPONSE,
                RESPONSE_HEADER_TIMEOUT,
            )
            .await?;
        Ok(Some(KvAdminValueResponse {
            value: bytes.to_vec(),
            expiration,
        }))
    }

    /// Read one key's JSON metadata via `loader-host` without fetching large blobs.
    pub async fn kv_get_metadata(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>, PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| kv_unavailable())?;
        let payload = serde_json::to_vec(&NamespaceKeyBody { namespace, key })
            .map_err(|_| kv_unavailable())?;
        let request = hyper::Request::builder()
            .method(Method::POST)
            .uri(KV_ADMIN_METADATA_GET_URI)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .map_err(|_| kv_unavailable())?;
        let response = self
            .send_kv_admin_request(&endpoint, request, RESPONSE_HEADER_TIMEOUT)
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status != StatusCode::OK {
            return Err(self.map_kv_admin_error(&endpoint, response).await);
        }
        let bytes = self
            .read_kv_body(
                &endpoint,
                response.into_body(),
                MAX_KV_ADMIN_JSON_RESPONSE,
                RESPONSE_HEADER_TIMEOUT,
            )
            .await?;
        let envelope: MetadataEnvelope = serde_json::from_slice(&bytes).map_err(|_| {
            self.mark_kv_suspect(&endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            kv_unavailable()
        })?;
        Ok(Some(envelope.metadata))
    }

    /// Write one raw KV value with optional expiration and metadata via `loader-host`.
    pub async fn kv_put_value(
        &self,
        input: KvAdminPutValueRequest<'_>,
    ) -> Result<(), PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| kv_unavailable())?;
        let key_b64 = base64::engine::general_purpose::STANDARD.encode(input.key.as_bytes());
        let mut builder = hyper::Request::builder()
            .method(Method::POST)
            .uri(KV_ADMIN_VALUES_PUT_URI)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(KV_NAMESPACE_HEADER, input.namespace)
            .header(KV_KEY_BASE64_HEADER, key_b64);
        if let Some(expiration) = input.expiration {
            builder = builder.header(KV_EXPIRATION_HEADER, expiration.to_string());
        }
        if let Some(ttl) = input.expiration_ttl {
            builder = builder.header(KV_EXPIRATION_TTL_HEADER, ttl.to_string());
        }
        if let Some(metadata_json) = input.metadata_json {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&metadata_json);
            builder = builder.header(KV_METADATA_BASE64_HEADER, encoded);
        }
        let request = builder
            .body(Body::from(input.value))
            .map_err(|_| kv_unavailable())?;
        let response = self
            .send_kv_admin_request(&endpoint, request, RESPONSE_HEADER_TIMEOUT)
            .await?;
        if response.status() != StatusCode::OK {
            return Err(self.map_kv_admin_error(&endpoint, response).await);
        }
        let bytes = self
            .read_kv_body(
                &endpoint,
                response.into_body(),
                MAX_KV_ADMIN_JSON_RESPONSE,
                RESPONSE_HEADER_TIMEOUT,
            )
            .await?;
        let parsed: SuccessEnvelope = serde_json::from_slice(&bytes).map_err(|_| {
            self.mark_kv_suspect(&endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            kv_unavailable()
        })?;
        if !parsed.success {
            return Err(kv_unavailable());
        }
        Ok(())
    }

    /// Delete one key in a KV namespace via `loader-host`.
    pub async fn kv_delete_value(&self, namespace: &str, key: &str) -> Result<(), PlatformError> {
        let response: SuccessEnvelope = self
            .post_kv_json(
                KV_ADMIN_VALUES_DELETE_URI,
                &NamespaceKeyBody { namespace, key },
                MAX_KV_ADMIN_JSON_RESPONSE,
                RESPONSE_HEADER_TIMEOUT,
            )
            .await?;
        if !response.success {
            return Err(kv_unavailable());
        }
        Ok(())
    }

    /// Put a batch of KV keys via `loader-host`.
    pub async fn kv_bulk_put(
        &self,
        namespace: &str,
        items: &[KvAdminBulkPutItem],
    ) -> Result<KvAdminBulkMutationResponse, PlatformError> {
        self.post_kv_json(
            KV_ADMIN_BULK_PUT_URI,
            &BulkPutBody { namespace, items },
            MAX_KV_ADMIN_JSON_RESPONSE,
            KV_ADMIN_BULK_TIMEOUT,
        )
        .await
    }

    /// Read up to 100 KV keys in order via `loader-host`.
    pub async fn kv_bulk_get(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Vec<Option<KvAdminBulkGetEntry>>, PlatformError> {
        let envelope: BulkGetEnvelope = self
            .post_kv_json(
                KV_ADMIN_BULK_GET_URI,
                &BulkKeysBody { namespace, keys },
                MAX_KV_ADMIN_BULK_RESPONSE,
                KV_ADMIN_BULK_TIMEOUT,
            )
            .await?;
        Ok(envelope.entries)
    }

    /// Delete a batch of KV keys via `loader-host`.
    pub async fn kv_bulk_delete(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<KvAdminBulkMutationResponse, PlatformError> {
        self.post_kv_json(
            KV_ADMIN_BULK_DELETE_URI,
            &BulkKeysBody { namespace, keys },
            MAX_KV_ADMIN_JSON_RESPONSE,
            KV_ADMIN_BULK_TIMEOUT,
        )
        .await
    }

    /// Wipe all entries and blobs for a deleted KV namespace via `loader-host`.
    pub async fn kv_delete_namespace(
        &self,
        namespace: &str,
    ) -> Result<KvAdminDeleteNamespaceResponse, PlatformError> {
        let response: KvAdminDeleteNamespaceResponse = self
            .post_kv_json(
                KV_ADMIN_NAMESPACE_DELETE_URI,
                &NamespaceOnlyBody { namespace },
                MAX_KV_ADMIN_JSON_RESPONSE,
                KV_ADMIN_BULK_TIMEOUT,
            )
            .await?;
        if !response.success {
            return Err(kv_unavailable());
        }
        Ok(response)
    }

    /// Export one page of live KV entries for backup via `loader-host`.
    pub async fn kv_export_page(
        &self,
        namespace: &str,
        cursor: Option<&str>,
        limit: Option<u16>,
        expected_mutation_version: Option<u64>,
        as_of_ms: Option<i64>,
    ) -> Result<KvAdminExportResponse, PlatformError> {
        self.post_kv_json(
            KV_ADMIN_EXPORT_URI,
            &ExportBody {
                namespace,
                cursor,
                limit,
                expected_mutation_version,
                as_of_ms,
            },
            MAX_KV_ADMIN_BULK_RESPONSE,
            KV_ADMIN_BULK_TIMEOUT,
        )
        .await
    }

    /// Import one batch of backup KV entries into a target namespace via `loader-host`.
    pub async fn kv_import_entries(
        &self,
        namespace: &str,
        entries: &[KvAdminSnapshotEntry],
    ) -> Result<KvAdminImportResponse, PlatformError> {
        self.post_kv_json(
            KV_ADMIN_IMPORT_URI,
            &ImportBody { namespace, entries },
            MAX_KV_ADMIN_JSON_RESPONSE,
            KV_ADMIN_BULK_TIMEOUT,
        )
        .await
    }

    async fn post_kv_json<Req, Resp>(
        &self,
        uri: &str,
        payload: &Req,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<Resp, PlatformError>
    where
        Req: Serialize,
        Resp: for<'de> Deserialize<'de>,
    {
        let endpoint = self.ensure_endpoint().await.map_err(|_| kv_unavailable())?;
        let body = serde_json::to_vec(payload).map_err(|_| kv_unavailable())?;
        let request = hyper::Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .map_err(|_| kv_unavailable())?;
        let response = self
            .send_kv_admin_request(&endpoint, request, timeout)
            .await?;
        if response.status() != StatusCode::OK {
            return Err(self.map_kv_admin_error(&endpoint, response).await);
        }
        let bytes = self
            .read_kv_body(&endpoint, response.into_body(), max_response_bytes, timeout)
            .await?;
        serde_json::from_slice::<Resp>(&bytes).map_err(|_| {
            self.mark_kv_suspect(&endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            kv_unavailable()
        })
    }

    async fn send_kv_admin_request(
        &self,
        endpoint: &EndpointSnapshot,
        request: hyper::Request<Body>,
        timeout: Duration,
    ) -> Result<hyper::Response<hyper::body::Incoming>, PlatformError> {
        match tokio::time::timeout(timeout, self.request_endpoint(&endpoint.ingress, request)).await
        {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => {
                self.mark_kv_suspect(endpoint, RuntimeFailureEvidence::ConnectFailed);
                Err(kv_unavailable())
            }
            Err(_) => {
                self.mark_kv_suspect(endpoint, RuntimeFailureEvidence::ResponseHeaderTimeout);
                Err(kv_unavailable())
            }
        }
    }

    async fn read_kv_body(
        &self,
        endpoint: &EndpointSnapshot,
        body: hyper::body::Incoming,
        limit: usize,
        timeout: Duration,
    ) -> Result<bytes::Bytes, PlatformError> {
        match tokio::time::timeout(
            timeout,
            http_body_util::BodyExt::collect(Limited::new(body, limit)),
        )
        .await
        {
            Ok(Ok(collected)) => Ok(collected.to_bytes()),
            Ok(Err(_)) => {
                self.mark_kv_suspect(endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
                Err(kv_unavailable())
            }
            Err(_) => {
                self.mark_kv_suspect(endpoint, RuntimeFailureEvidence::ResponseHeaderTimeout);
                Err(kv_unavailable())
            }
        }
    }

    async fn map_kv_admin_error(
        &self,
        endpoint: &EndpointSnapshot,
        response: hyper::Response<hyper::body::Incoming>,
    ) -> PlatformError {
        let status = response.status();
        let header_code = response
            .headers()
            .get(ERROR_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            http_body_util::BodyExt::collect(Limited::new(response.into_body(), 64 * 1024)),
        )
        .await;
        if status.is_server_error() {
            self.mark_kv_suspect(endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            return kv_unavailable();
        }
        let code = match header_code.as_deref() {
            Some("KV_KEY_INVALID") => ErrorCode::KvKeyInvalid,
            Some("KV_KEY_TOO_LARGE") => ErrorCode::KvKeyTooLarge,
            Some("KV_VALUE_TOO_LARGE") => ErrorCode::KvValueTooLarge,
            Some("KV_METADATA_INVALID") => ErrorCode::KvMetadataInvalid,
            Some("KV_METADATA_TOO_LARGE") => ErrorCode::KvMetadataTooLarge,
            Some("KV_INVALID_OPTIONS") => ErrorCode::KvInvalidOptions,
            Some("KV_TOO_MANY_KEYS") => ErrorCode::KvTooManyKeys,
            Some("KV_CURSOR_INVALID") => ErrorCode::KvCursorInvalid,
            Some("KV_STORAGE_FULL") => ErrorCode::KvStorageFull,
            Some("KV_BUSY" | "KV_EXPORT_CONFLICT") => ErrorCode::KvBusy,
            Some("KV_UNAVAILABLE") => ErrorCode::KvUnavailable,
            _ => match status {
                StatusCode::PAYLOAD_TOO_LARGE => ErrorCode::KvValueTooLarge,
                StatusCode::URI_TOO_LONG => ErrorCode::KvKeyTooLarge,
                StatusCode::BAD_REQUEST => ErrorCode::KvInvalidOptions,
                StatusCode::CONFLICT => ErrorCode::KvBusy,
                StatusCode::NOT_FOUND => ErrorCode::ResourceNotFound,
                _ => ErrorCode::KvUnavailable,
            },
        };
        let message = if header_code.as_deref() == Some("KV_EXPORT_CONFLICT")
            || status == StatusCode::CONFLICT
        {
            "KV namespace changed during export"
        } else {
            "KV runtime admin request failed"
        };
        PlatformError::new(code, message)
    }

    fn mark_kv_suspect(&self, endpoint: &EndpointSnapshot, evidence: RuntimeFailureEvidence) {
        let supervisor = self
            .supervisor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let (Some(supervisor), Some(startup_id)) = (supervisor, endpoint.startup_id) {
            supervisor.suspect_unhealthy(startup_id, evidence);
        }
    }
}

fn kv_unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::KvUnavailable,
        "runtime KV namespace service is unavailable",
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
    async fn kv_admin_crud_bulk_export_import_round_trip() {
        let app = Router::new()
            .route(
                "/internal/admin/kv/keys",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "keys": [{"name": "a/b", "expiration": 2000000000_u64, "metadata": {"v": 1}}],
                        "list_complete": true
                    }))
                }),
            )
            .route(
                "/internal/admin/kv/values/get",
                post(|axum::Json(payload): axum::Json<serde_json::Value>| async move {
                    if payload["key"] == "missing" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let mut resp = (StatusCode::OK, b"raw-bytes".to_vec()).into_response();
                    resp.headers_mut().insert(
                        HeaderName::from_static(KV_EXPIRATION_HEADER),
                        HeaderValue::from_static("2000000000"),
                    );
                    resp
                }),
            )
            .route(
                "/internal/admin/kv/metadata/get",
                post(|| async { axum::Json(serde_json::json!({"metadata": {"v": 1}})) }),
            )
            .route(
                "/internal/admin/kv/values/put",
                post(|| async { axum::Json(serde_json::json!({"success": true})) }),
            )
            .route(
                "/internal/admin/kv/values/delete",
                post(|| async { axum::Json(serde_json::json!({"success": true})) }),
            )
            .route(
                "/internal/admin/kv/bulk/put",
                post(|| async {
                    axum::Json(serde_json::json!({"successful_key_count": 1, "unsuccessful_keys": []}))
                }),
            )
            .route(
                "/internal/admin/kv/bulk/get",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "entries": [
                            {"value_base64": "aGVsbG8=", "expiration": 2000000000_u64, "metadata": {"ok": true}},
                            null
                        ]
                    }))
                }),
            )
            .route(
                "/internal/admin/kv/bulk/delete",
                post(|| async {
                    axum::Json(serde_json::json!({"successful_key_count": 2, "unsuccessful_keys": []}))
                }),
            )
            .route(
                "/internal/admin/kv/namespace/delete",
                post(|| async {
                    axum::Json(serde_json::json!({"success": true, "deleted_keys": 3}))
                }),
            )
            .route(
                "/internal/admin/kv/export",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "entries": [{"key": "k1", "value_base64": "aGVsbG8=", "expiration_ms": 2000000000000_i64, "metadata_json": "{\"ok\":true}"}],
                        "list_complete": true,
                        "mutation_version": 7,
                        "as_of_ms": 1700000000000_i64
                    }))
                }),
            )
            .route(
                "/internal/admin/kv/import",
                post(|| async {
                    axum::Json(serde_json::json!({"imported": 1, "skipped_expired": 0}))
                }),
            );

        let (_dir, socket) = spawn_mock(app).await;
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let ns = kv_admin_namespace_name(InstanceId::generate(), ResourceId::generate());

        let listed = transport
            .kv_list_keys(&KvAdminListKeysRequest {
                namespace: ns.clone(),
                prefix: None,
                limit: Some(100),
                cursor: None,
            })
            .await
            .unwrap();
        assert!(listed.list_complete);
        assert_eq!(listed.keys.len(), 1);
        assert_eq!(listed.keys[0].name, "a/b");

        let val = transport.kv_get_value(&ns, "a/b").await.unwrap().unwrap();
        assert_eq!(val.value, b"raw-bytes");
        assert_eq!(val.expiration, Some(2_000_000_000));
        assert!(
            transport
                .kv_get_value(&ns, "missing")
                .await
                .unwrap()
                .is_none()
        );

        let meta = transport
            .kv_get_metadata(&ns, "a/b")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta, serde_json::json!({"v": 1}));

        transport
            .kv_put_value(KvAdminPutValueRequest {
                namespace: ns.clone(),
                key: "a/b",
                value: b"raw-bytes".to_vec(),
                expiration: Some(2_000_000_000),
                expiration_ttl: None,
                metadata_json: Some(br#"{"v":1}"#.to_vec()),
            })
            .await
            .unwrap();
        transport.kv_delete_value(&ns, "a/b").await.unwrap();

        let bulk_put = transport
            .kv_bulk_put(
                &ns,
                &[KvAdminBulkPutItem {
                    key: "k1".to_owned(),
                    value_base64: "aGVsbG8=".to_owned(),
                    expiration: None,
                    expiration_ttl: None,
                    metadata: None,
                }],
            )
            .await
            .unwrap();
        assert_eq!(bulk_put.successful_key_count, 1);

        let bulk_get = transport
            .kv_bulk_get(&ns, &["k1".to_owned(), "missing".to_owned()])
            .await
            .unwrap();
        assert_eq!(bulk_get.len(), 2);
        assert!(bulk_get[0].is_some());
        assert!(bulk_get[1].is_none());

        let bulk_del = transport
            .kv_bulk_delete(&ns, &["k1".to_owned(), "k2".to_owned()])
            .await
            .unwrap();
        assert_eq!(bulk_del.successful_key_count, 2);

        let ns_del = transport.kv_delete_namespace(&ns).await.unwrap();
        assert_eq!(ns_del.deleted_keys, 3);

        let exported = transport
            .kv_export_page(&ns, None, Some(100), None, None)
            .await
            .unwrap();
        assert_eq!(exported.entries.len(), 1);
        assert_eq!(exported.mutation_version, 7);
        assert_eq!(exported.as_of_ms, 1_700_000_000_000);
        let imported = transport
            .kv_import_entries(&ns, &exported.entries)
            .await
            .unwrap();
        assert_eq!(imported.imported, 1);
    }

    #[tokio::test]
    async fn kv_admin_maps_export_conflict_to_retryable_busy() {
        let app = Router::new().route(
            "/internal/admin/kv/export",
            post(|| async {
                let mut resp = StatusCode::CONFLICT.into_response();
                resp.headers_mut().insert(
                    HeaderName::from_static(ERROR_HEADER),
                    HeaderValue::from_static("KV_EXPORT_CONFLICT"),
                );
                resp
            }),
        );
        let (_dir, socket) = spawn_mock(app).await;
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let err = transport
            .kv_export_page("inst:res", Some("c1"), Some(10), Some(3), Some(123))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::KvBusy);
    }

    #[tokio::test]
    async fn kv_admin_maps_client_error_codes_without_failing_as_unavailable() {
        let app = Router::new().route(
            "/internal/admin/kv/keys",
            post(|| async {
                let mut resp = StatusCode::BAD_REQUEST.into_response();
                resp.headers_mut().insert(
                    HeaderName::from_static(ERROR_HEADER),
                    HeaderValue::from_static("KV_CURSOR_INVALID"),
                );
                resp
            }),
        );
        let (_dir, socket) = spawn_mock(app).await;
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let err = transport
            .kv_list_keys(&KvAdminListKeysRequest {
                namespace: "inst:res".to_owned(),
                prefix: None,
                limit: Some(10),
                cursor: Some("bad".to_owned()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::KvCursorInvalid);
    }
}
