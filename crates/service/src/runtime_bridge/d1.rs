//! Internal `loader-host` D1 management, transfer, and backup bridge over the private runtime ingress channel.

use super::*;
use open_compute_core::ResourceId;
use open_compute_storage::d1::{
    D1_MAX_TRANSFER_SQL_BYTES, D1ExportOptions, D1Meta, D1QueryTimings, D1Statement,
    D1StatementResult, D1Value,
};

const D1_ADMIN_QUERY_URI: &str = "http://runtime/internal/admin/d1/query";
const D1_ADMIN_RAW_URI: &str = "http://runtime/internal/admin/d1/raw";
const D1_ADMIN_EXPORT_URI: &str = "http://runtime/internal/admin/d1/export";
const D1_ADMIN_IMPORT_URI: &str = "http://runtime/internal/admin/d1/import";
const D1_ADMIN_RESTORE_URI: &str = "http://runtime/internal/admin/d1/restore";
const D1_ADMIN_STATS_URI: &str = "http://runtime/internal/admin/d1/stats";
const D1_ADMIN_DELETE_URI: &str = "http://runtime/internal/admin/d1/delete";

const D1_DATABASE_HEADER: &str = "x-open-compute-d1-database";
const D1_SIZE_AFTER_HEADER: &str = "x-open-compute-d1-size-after";
const D1_NUM_STATEMENTS_HEADER: &str = "x-open-compute-d1-num-statements";
const D1_MAX_DATABASE_BYTES_HEADER: &str = "x-open-compute-d1-max-database-bytes";
const D1_IMPORT_SESSION_HEADER: &str = "x-open-compute-d1-import-session";

const MAX_D1_ADMIN_JSON_RESPONSE: usize = 32 * 1024 * 1024;
const MAX_D1_ADMIN_EXPORT_RESPONSE: usize = D1_MAX_TRANSFER_SQL_BYTES + 1024 * 1024;
const D1_ADMIN_TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);

/// Format the canonical `workerd` `D1Database` Durable Object `idFromName` key.
#[must_use]
pub fn d1_admin_database_name(instance_id: InstanceId, resource_id: ResourceId) -> String {
    open_compute_storage::d1::workerd_d1_database_name(instance_id, resource_id)
}

/// Response returned by `POST /internal/admin/d1/export`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct D1AdminExportResponse {
    /// UTF-8 SQL dump bytes.
    pub sql: Vec<u8>,
    /// Reported database size in bytes when present.
    pub size_after: u64,
    /// Number of emitted SQL statements when present.
    pub num_statements: u64,
}

/// Response returned by `POST /internal/admin/d1/import`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct D1AdminImportResponse {
    /// Total executed SQL statements.
    pub num_queries: u64,
    /// Total execution duration in milliseconds.
    pub duration_ms: f64,
    /// Total rows read.
    pub rows_read: u64,
    /// Total rows written.
    pub rows_written: u64,
    /// Reported database size in bytes after import.
    pub size_after: u64,
}

/// Response returned by `POST /internal/admin/d1/restore`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct D1AdminRestoreResponse {
    /// Whether restore succeeded.
    pub success: bool,
    /// Reported database size in bytes after restore.
    #[serde(default)]
    pub size_after: u64,
    /// Count of user tables after restore.
    #[serde(default)]
    pub num_tables: u64,
    /// Pre-restore SQL dump captured inside the exclusive D1 lock when requested.
    #[serde(default)]
    pub previous_sql: Option<String>,
    /// Pre-restore database size in bytes when captured.
    #[serde(default)]
    pub previous_size_after: Option<u64>,
    /// Pre-restore statement count when captured.
    #[serde(default)]
    pub previous_num_statements: Option<u64>,
    /// Post-restore SQL dump captured inside the exclusive D1 lock when requested.
    #[serde(default)]
    pub result_sql: Option<String>,
    /// Post-restore statement count when captured.
    #[serde(default)]
    pub result_num_statements: Option<u64>,
}

/// Optional server-side limits forwarded on `/internal/admin/d1/query` and `/raw`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct D1AdminQueryLimits {
    /// Maximum total returned rows across all statements.
    pub max_result_rows: Option<u64>,
    /// Maximum encoded JSON response byte length.
    pub max_result_bytes: Option<u64>,
    /// Maximum reported database file size in bytes after execution.
    pub max_database_bytes: Option<u64>,
}

/// Response returned by `POST /internal/admin/d1/stats`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct D1AdminStatsResponse {
    /// Count of user tables.
    pub num_tables: u64,
    /// SQLite database file size in bytes.
    pub file_size: u64,
}

/// Response returned by `POST /internal/admin/d1/delete`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct D1AdminDeleteResponse {
    /// Whether database wipe succeeded.
    pub success: bool,
    /// Number of dropped schema objects.
    #[serde(default)]
    pub deleted_objects: u64,
}

#[derive(Serialize)]
struct DatabaseOnlyBody<'a> {
    database: &'a str,
}

#[derive(Serialize)]
struct QueryStatementPayload<'a> {
    sql: &'a str,
    params: Vec<serde_json::Value>,
}

#[derive(Serialize)]
struct QueryBody<'a> {
    database: &'a str,
    statements: Vec<QueryStatementPayload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_result_rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_result_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_database_bytes: Option<u64>,
}

#[derive(Serialize)]
struct RestoreJsonBody<'a> {
    database: &'a str,
    sql: &'a str,
    capture_previous: bool,
    capture_result: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_database_bytes: Option<u64>,
}

#[derive(Serialize)]
struct ExportBody<'a> {
    database: &'a str,
    no_schema: bool,
    no_data: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tables: Vec<&'a str>,
}

#[derive(Deserialize)]
struct AdminQueryResponse {
    results: Vec<AdminStatementResult>,
}

#[derive(Deserialize)]
struct AdminStatementResult {
    #[serde(default)]
    columns: Vec<String>,
    #[serde(default)]
    rows: Vec<Vec<serde_json::Value>>,
    meta: AdminMeta,
}

#[derive(Deserialize)]
struct AdminMeta {
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    size_after: u64,
    #[serde(default)]
    rows_read: u64,
    #[serde(default)]
    rows_written: u64,
    #[serde(default)]
    last_row_id: i64,
    #[serde(default)]
    changed_db: bool,
    #[serde(default)]
    changes: u64,
    #[serde(default)]
    served_by_region: Option<String>,
    #[serde(default)]
    served_by_colo: Option<String>,
    #[serde(default)]
    served_by_primary: Option<bool>,
    #[serde(default)]
    timings: Option<AdminTimings>,
    #[serde(default)]
    total_attempts: Option<u32>,
}

#[derive(Deserialize)]
struct AdminTimings {
    sql_duration_ms: f64,
}

impl WorkerdTransport {
    /// Execute one or more D1 statements atomically via `/internal/admin/d1/query` or `/raw`.
    pub async fn d1_query(
        &self,
        database: &str,
        statements: &[D1Statement],
        raw: bool,
        timeout: Duration,
    ) -> Result<Vec<D1StatementResult>, PlatformError> {
        self.d1_query_with_limits(
            database,
            statements,
            raw,
            timeout,
            D1AdminQueryLimits::default(),
        )
        .await
    }

    /// Execute one or more D1 statements atomically with optional server-side limits.
    pub async fn d1_query_with_limits(
        &self,
        database: &str,
        statements: &[D1Statement],
        raw: bool,
        timeout: Duration,
        limits: D1AdminQueryLimits,
    ) -> Result<Vec<D1StatementResult>, PlatformError> {
        let mut encoded = Vec::with_capacity(statements.len());
        for statement in statements {
            let mut params = Vec::with_capacity(statement.params.len());
            for value in &statement.params {
                params.push(encode_d1_param(value)?);
            }
            encoded.push(QueryStatementPayload {
                sql: &statement.sql,
                params,
            });
        }
        let uri = if raw {
            D1_ADMIN_RAW_URI
        } else {
            D1_ADMIN_QUERY_URI
        };
        let payload = QueryBody {
            database,
            statements: encoded,
            max_result_rows: limits.max_result_rows,
            max_result_bytes: limits.max_result_bytes,
            max_database_bytes: limits.max_database_bytes,
        };
        let response: AdminQueryResponse = self
            .post_d1_admin_json(uri, &payload, MAX_D1_ADMIN_JSON_RESPONSE, timeout)
            .await?;
        response
            .results
            .into_iter()
            .map(decode_statement_result)
            .collect()
    }

    /// Export a D1 database as UTF-8 SQL via `/internal/admin/d1/export`.
    pub async fn d1_export(
        &self,
        database: &str,
        options: &D1ExportOptions,
    ) -> Result<D1AdminExportResponse, PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| d1_unavailable())?;
        let body = serde_json::to_vec(&ExportBody {
            database,
            no_schema: options.no_schema,
            no_data: options.no_data,
            tables: options.tables.iter().map(String::as_str).collect(),
        })
        .map_err(|_| d1_unavailable())?;
        let request = hyper::Request::builder()
            .method(Method::POST)
            .uri(D1_ADMIN_EXPORT_URI)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .map_err(|_| d1_unavailable())?;
        let response = self
            .send_d1_admin_request(&endpoint, request, D1_ADMIN_TRANSFER_TIMEOUT)
            .await?;
        if !response.status().is_success() {
            return Err(self.map_d1_admin_error(&endpoint, response).await);
        }
        let size_after = parse_header_u64(response.headers(), D1_SIZE_AFTER_HEADER);
        let num_statements = parse_header_u64(response.headers(), D1_NUM_STATEMENTS_HEADER);
        let bytes = self
            .read_d1_body(
                &endpoint,
                response.into_body(),
                MAX_D1_ADMIN_EXPORT_RESPONSE,
                D1_ADMIN_TRANSFER_TIMEOUT,
            )
            .await?;
        Ok(D1AdminExportResponse {
            sql: bytes.to_vec(),
            size_after,
            num_statements,
        })
    }

    /// Import UTF-8 SQL into a live D1 DO via `/internal/admin/d1/import`.
    #[cfg(test)]
    pub async fn d1_import(
        &self,
        database: &str,
        sql: Vec<u8>,
    ) -> Result<D1AdminImportResponse, PlatformError> {
        self.d1_import_with_limit(database, sql, None, None).await
    }

    /// Import UTF-8 SQL into a live D1 DO via `/internal/admin/d1/import` with an optional size quota and idempotency session header.
    pub async fn d1_import_with_limit(
        &self,
        database: &str,
        sql: Vec<u8>,
        max_database_bytes: Option<u64>,
        import_session_id: Option<&str>,
    ) -> Result<D1AdminImportResponse, PlatformError> {
        self.post_d1_admin_sql(
            D1_ADMIN_IMPORT_URI,
            database,
            sql,
            max_database_bytes,
            import_session_id,
        )
        .await
    }

    /// Atomically wipe user schema objects and replay a UTF-8 SQL snapshot via `/internal/admin/d1/restore`.
    pub async fn d1_restore(
        &self,
        database: &str,
        sql: Vec<u8>,
    ) -> Result<D1AdminRestoreResponse, PlatformError> {
        self.post_d1_admin_sql(D1_ADMIN_RESTORE_URI, database, sql, None, None)
            .await
    }

    /// Atomically restore via JSON `POST /internal/admin/d1/restore` under the runtime exclusive lock.
    pub async fn d1_restore_atomic(
        &self,
        database: &str,
        sql: &[u8],
        capture_previous: bool,
        capture_result: bool,
        max_database_bytes: Option<u64>,
    ) -> Result<D1AdminRestoreResponse, PlatformError> {
        let sql_text = std::str::from_utf8(sql).map_err(|_| {
            PlatformError::new(
                ErrorCode::D1SqlInvalid,
                "D1 restore SQL payload must be valid UTF-8",
            )
        })?;
        let payload = RestoreJsonBody {
            database,
            sql: sql_text,
            capture_previous,
            capture_result,
            max_database_bytes,
        };
        let max_response_bytes = if capture_previous || capture_result {
            MAX_D1_ADMIN_EXPORT_RESPONSE.saturating_mul(2)
        } else {
            MAX_D1_ADMIN_JSON_RESPONSE
        };
        self.post_d1_admin_json(
            D1_ADMIN_RESTORE_URI,
            &payload,
            max_response_bytes,
            D1_ADMIN_TRANSFER_TIMEOUT,
        )
        .await
    }

    /// Read table count and database size via `/internal/admin/d1/stats`.
    pub async fn d1_stats(&self, database: &str) -> Result<D1AdminStatsResponse, PlatformError> {
        self.post_d1_admin_json(
            D1_ADMIN_STATS_URI,
            &DatabaseOnlyBody { database },
            MAX_D1_ADMIN_JSON_RESPONSE,
            RESPONSE_HEADER_TIMEOUT,
        )
        .await
    }

    /// Drop all user schema objects in a D1 DO via `/internal/admin/d1/delete`.
    pub async fn d1_delete(&self, database: &str) -> Result<D1AdminDeleteResponse, PlatformError> {
        self.post_d1_admin_json(
            D1_ADMIN_DELETE_URI,
            &DatabaseOnlyBody { database },
            MAX_D1_ADMIN_JSON_RESPONSE,
            D1_ADMIN_TRANSFER_TIMEOUT,
        )
        .await
    }

    async fn post_d1_admin_sql<Resp: for<'de> Deserialize<'de>>(
        &self,
        uri: &'static str,
        database: &str,
        sql: Vec<u8>,
        max_database_bytes: Option<u64>,
        import_session_id: Option<&str>,
    ) -> Result<Resp, PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| d1_unavailable())?;
        let db_header = HeaderValue::from_str(database).map_err(|_| d1_unavailable())?;
        let mut builder = hyper::Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/sql; charset=utf-8")
            .header(D1_DATABASE_HEADER, db_header);
        if let Some(limit) = max_database_bytes {
            builder = builder.header(D1_MAX_DATABASE_BYTES_HEADER, limit.to_string());
        }
        if let Some(session_id) = import_session_id {
            let session_header = HeaderValue::from_str(session_id).map_err(|_| {
                PlatformError::new(ErrorCode::D1SqlInvalid, "invalid D1 import session id")
            })?;
            builder = builder.header(D1_IMPORT_SESSION_HEADER, session_header);
        }
        let request = builder
            .body(Body::from(sql))
            .map_err(|_| d1_unavailable())?;
        let response = self
            .send_d1_admin_request(&endpoint, request, D1_ADMIN_TRANSFER_TIMEOUT)
            .await?;
        if !response.status().is_success() {
            return Err(self.map_d1_admin_error(&endpoint, response).await);
        }
        let bytes = self
            .read_d1_body(
                &endpoint,
                response.into_body(),
                MAX_D1_ADMIN_JSON_RESPONSE,
                D1_ADMIN_TRANSFER_TIMEOUT,
            )
            .await?;
        serde_json::from_slice::<Resp>(&bytes).map_err(|_| {
            self.mark_d1_suspect(&endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            d1_result_unknown()
        })
    }

    async fn post_d1_admin_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        uri: &'static str,
        payload: &Req,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<Resp, PlatformError> {
        let endpoint = self.ensure_endpoint().await.map_err(|_| d1_unavailable())?;
        let body = serde_json::to_vec(payload).map_err(|_| d1_unavailable())?;
        let request = hyper::Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .map_err(|_| d1_unavailable())?;
        let response = self
            .send_d1_admin_request(&endpoint, request, timeout)
            .await?;
        if !response.status().is_success() {
            return Err(self.map_d1_admin_error(&endpoint, response).await);
        }
        let bytes = self
            .read_d1_body(&endpoint, response.into_body(), max_response_bytes, timeout)
            .await?;
        serde_json::from_slice::<Resp>(&bytes).map_err(|_| {
            self.mark_d1_suspect(&endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            d1_result_unknown()
        })
    }

    async fn send_d1_admin_request(
        &self,
        endpoint: &EndpointSnapshot,
        request: hyper::Request<Body>,
        timeout: Duration,
    ) -> Result<hyper::Response<hyper::body::Incoming>, PlatformError> {
        match tokio::time::timeout(timeout, self.request_endpoint(&endpoint.ingress, request)).await
        {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => {
                self.mark_d1_suspect(endpoint, RuntimeFailureEvidence::ConnectFailed);
                Err(d1_unavailable())
            }
            Err(_) => Err(PlatformError::new(
                ErrorCode::D1Timeout,
                "D1 runtime admin request timed out",
            )),
        }
    }

    async fn read_d1_body(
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
                // HTTP 2xx already arrived, so the mutation may have committed in workerd;
                // never report a pre-commit `D1LimitError` for post-200 body read/size failures.
                self.mark_d1_suspect(endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
                Err(d1_result_unknown())
            }
            Err(_) => {
                self.mark_d1_suspect(endpoint, RuntimeFailureEvidence::ResponseHeaderTimeout);
                Err(d1_result_unknown())
            }
        }
    }

    async fn map_d1_admin_error(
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
        let body_bytes = tokio::time::timeout(
            Duration::from_secs(2),
            http_body_util::BodyExt::collect(Limited::new(response.into_body(), 64 * 1024)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .map(http_body_util::Collected::to_bytes);
        let body_json = body_bytes
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
        let body_code = body_json
            .as_ref()
            .and_then(|value| value["error"]["code"].as_str())
            .map(str::to_owned);
        let effective_code = header_code.as_deref().or(body_code.as_deref());
        if status.is_server_error() && effective_code.is_none() {
            self.mark_d1_suspect(endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
            return d1_unavailable();
        }
        let code = match effective_code {
            Some("D1_SQL_INVALID" | "D1_INVALID_BATCH" | "D1_TYPE_ERROR") => {
                ErrorCode::D1SqlInvalid
            }
            Some("D1_AUTHORIZER_DENIED") => ErrorCode::D1AuthorizerDenied,
            Some("D1_LIMIT_ERROR") => ErrorCode::D1LimitError,
            Some("D1_DATABASE_FULL") => ErrorCode::D1DatabaseFull,
            Some("D1_OVERLOADED") => ErrorCode::D1Overloaded,
            Some("D1_TIMEOUT") => ErrorCode::D1Timeout,
            Some("D1_RESULT_UNKNOWN") => ErrorCode::D1ResultUnknown,
            Some("D1_DATABASE_CORRUPT") => ErrorCode::D1DatabaseCorrupt,
            Some("D1_IDENTITY_MISMATCH") => ErrorCode::D1IdentityMismatch,
            Some("BINDING_PERMISSION_DENIED") => ErrorCode::BindingPermissionDenied,
            Some("RESOURCE_NOT_FOUND") => ErrorCode::ResourceNotFound,
            Some("RESOURCE_UNAVAILABLE") => ErrorCode::ResourceUnavailable,
            _ => match status {
                StatusCode::BAD_REQUEST => ErrorCode::D1SqlInvalid,
                StatusCode::FORBIDDEN => ErrorCode::D1AuthorizerDenied,
                StatusCode::PAYLOAD_TOO_LARGE => ErrorCode::D1LimitError,
                StatusCode::NOT_FOUND => ErrorCode::ResourceNotFound,
                StatusCode::TOO_MANY_REQUESTS => ErrorCode::D1Overloaded,
                StatusCode::GATEWAY_TIMEOUT => ErrorCode::D1Timeout,
                _ => ErrorCode::ResourceUnavailable,
            },
        };
        if matches!(code, ErrorCode::ResourceUnavailable) && status.is_server_error() {
            self.mark_d1_suspect(endpoint, RuntimeFailureEvidence::MalformedInternalResponse);
        }
        PlatformError::new(code, "D1 runtime admin request failed")
    }

    fn mark_d1_suspect(&self, endpoint: &EndpointSnapshot, evidence: RuntimeFailureEvidence) {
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

fn encode_d1_param(value: &D1Value) -> Result<serde_json::Value, PlatformError> {
    Ok(match value {
        D1Value::Null => serde_json::Value::Null,
        D1Value::Integer(n) => serde_json::Value::from(*n),
        D1Value::Real(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| {
                PlatformError::new(ErrorCode::D1SqlInvalid, "D1 real parameter must be finite")
            })?,
        D1Value::Text(s) => serde_json::Value::String(s.clone()),
        D1Value::Blob(bytes) => {
            serde_json::Value::Array(bytes.iter().copied().map(serde_json::Value::from).collect())
        }
    })
}

fn decode_statement_result(
    result: AdminStatementResult,
) -> Result<D1StatementResult, PlatformError> {
    let mut rows = Vec::with_capacity(result.rows.len());
    for row in result.rows {
        let mut decoded = Vec::with_capacity(row.len());
        for cell in row {
            decoded.push(decode_d1_value(cell)?);
        }
        rows.push(decoded);
    }
    Ok(D1StatementResult {
        columns: result.columns,
        rows,
        meta: D1Meta {
            duration: result.meta.duration,
            size_after: result.meta.size_after,
            rows_read: result.meta.rows_read,
            rows_written: result.meta.rows_written,
            last_row_id: result.meta.last_row_id,
            changed_db: result.meta.changed_db,
            changes: result.meta.changes,
            served_by_region: result.meta.served_by_region,
            served_by_colo: result.meta.served_by_colo,
            served_by_primary: result.meta.served_by_primary,
            timings: result.meta.timings.map(|t| D1QueryTimings {
                sql_duration_ms: t.sql_duration_ms,
            }),
            total_attempts: result.meta.total_attempts,
        },
    })
}

fn decode_d1_value(value: serde_json::Value) -> Result<D1Value, PlatformError> {
    match value {
        serde_json::Value::Null => Ok(D1Value::Null),
        serde_json::Value::Bool(b) => Ok(D1Value::Integer(i64::from(b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(D1Value::Integer(i))
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u)
                    .map(D1Value::Integer)
                    .or(Ok(D1Value::Real(u as f64)))
            } else if let Some(f) = n.as_f64().filter(|v| v.is_finite()) {
                Ok(D1Value::Real(f))
            } else {
                Err(d1_unavailable())
            }
        }
        serde_json::Value::String(s) => Ok(D1Value::Text(s)),
        serde_json::Value::Array(items) => {
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let byte = item
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(d1_unavailable)?;
                bytes.push(byte);
            }
            Ok(D1Value::Blob(bytes))
        }
        serde_json::Value::Object(_) => Err(d1_unavailable()),
    }
}

fn parse_header_u64(headers: &HeaderMap, name: &'static str) -> u64 {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

fn d1_unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceUnavailable,
        "runtime D1 database service is unavailable",
    )
}

fn d1_result_unknown() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1ResultUnknown,
        "D1 runtime admin response body failed after HTTP success",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime_bridge::d1_test_mock::spawn_mock_d1_admin_transport;

    #[tokio::test]
    async fn d1_admin_query_export_import_restore_stats_delete_round_trip() {
        let (_dir, transport) = spawn_mock_d1_admin_transport().await;
        let db = d1_admin_database_name(InstanceId::generate(), ResourceId::generate());

        let create = transport
            .d1_query(
                &db,
                &[D1Statement {
                    sql: "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, payload BLOB)"
                        .to_owned(),
                    params: vec![],
                }],
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(create.len(), 1);

        let inserted = transport
            .d1_query(
                &db,
                &[D1Statement {
                    sql: "INSERT INTO items(id, name, payload) VALUES (?, ?, ?)".to_owned(),
                    params: vec![
                        D1Value::Integer(1),
                        D1Value::Text("alpha".to_owned()),
                        D1Value::Blob(vec![1, 2, 255]),
                    ],
                }],
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(inserted[0].meta.changes, 1);

        let rows = transport
            .d1_query(
                &db,
                &[D1Statement {
                    sql: "SELECT id, name, payload FROM items".to_owned(),
                    params: vec![],
                }],
                true,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(rows[0].columns, vec!["id", "name", "payload"]);
        assert_eq!(
            rows[0].rows,
            vec![vec![
                D1Value::Integer(1),
                D1Value::Text("alpha".to_owned()),
                D1Value::Blob(vec![1, 2, 255]),
            ]]
        );

        let stats = transport.d1_stats(&db).await.unwrap();
        assert_eq!(stats.num_tables, 1);
        assert!(stats.file_size > 0);

        let exported = transport
            .d1_export(&db, &D1ExportOptions::default())
            .await
            .unwrap();
        let sql_text = std::str::from_utf8(&exported.sql).unwrap();
        assert!(sql_text.contains("CREATE TABLE"));
        assert!(sql_text.contains("alpha"));

        let target = d1_admin_database_name(InstanceId::generate(), ResourceId::generate());
        let imported = transport
            .d1_import(&target, exported.sql.clone())
            .await
            .unwrap();
        assert!(imported.num_queries >= 2);

        let restored = transport.d1_restore(&target, exported.sql).await.unwrap();
        assert!(restored.success);
        assert_eq!(restored.num_tables, 1);

        let deleted = transport.d1_delete(&target).await.unwrap();
        assert!(deleted.success);
        assert_eq!(transport.d1_stats(&target).await.unwrap().num_tables, 0);
    }

    #[tokio::test]
    async fn post_200_d1_restore_body_failure_maps_to_result_unknown_not_limit_error() {
        use axum::Router;
        use axum::routing::post;
        use tokio::net::UnixListener;

        let app = Router::new()
            .route(
                "/internal/admin/d1/restore",
                post(|| async {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        vec![b'x'; 2 * 1024 * 1024],
                    )
                }),
            )
            .route(
                "/internal/admin/d1/import",
                post(|| async {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        "{truncated",
                    )
                }),
            );
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("d1-post200.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let transport = WorkerdTransport::for_test_endpoint(&socket);
        let db = d1_admin_database_name(InstanceId::generate(), ResourceId::generate());

        let restore_err = transport
            .d1_restore_atomic(&db, b"SELECT 1;", true, true, None)
            .await
            .unwrap_err();
        assert_eq!(restore_err.code(), ErrorCode::D1ResultUnknown);

        let import_err = transport
            .d1_import_with_limit(&db, b"SELECT 1;".to_vec(), None, Some("sess-1"))
            .await
            .unwrap_err();
        assert_eq!(import_err.code(), ErrorCode::D1ResultUnknown);
    }
}
