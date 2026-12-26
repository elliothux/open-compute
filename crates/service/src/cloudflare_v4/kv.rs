//! Official Cloudflare v4 Workers KV catalog and key-list adapter.

mod bulk;
mod values;

use super::extract::{ApiError, ProductWrite, Read, V4Account, V4AccountNoQuery, json_body};
use super::storage::now_ms;
use super::{V4Error, V4ResourceKind, paginated_response, success_response};
use crate::binding_backend::KvBindingExecutor;
use crate::http::{HttpState, REQUEST_ID_HEADER};
use crate::kv_backend::{KvCommand, KvCommandResult};
use crate::resource_binding::management_binding;
use axum::extract::{Path, Request, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use open_compute_core::{BindingKind, InstanceId, RequestId};
use open_compute_storage::kv::{KV_MAX_LIST_LIMIT, KvNamespaceRecord, KvNamespaceRepository};
use open_compute_workers::{KvResourceDriver, ResourceController};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const KIND: V4ResourceKind = V4ResourceKind::KvNamespace;
const MAX_VALUE_BODY: usize = 25 * 1024 * 1024;
const MAX_BULK_KEYS: usize = 10_000;
const MAX_BULK_BODY: usize = 100 * 1024 * 1024 - 1;

pub(super) fn router() -> Router<HttpState> {
    Router::new()
        .route(
            "/accounts/{account_id}/storage/kv/namespaces",
            post(create_namespace).get(list_namespaces),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}",
            get(get_namespace)
                .put(rename_namespace)
                .delete(delete_namespace),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/keys",
            get(list_keys),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/values/{key_name}",
            get(values::get).put(values::put).delete(values::delete),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/metadata/{key_name}",
            get(values::metadata),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/bulk",
            axum::routing::put(bulk::update),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/bulk/get",
            post(bulk::get),
        )
        .route(
            "/accounts/{account_id}/storage/kv/namespaces/{namespace_id}/bulk/delete",
            post(bulk::delete),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamespaceBody {
    title: String,
}

/// Create body; `mode` admits only `instant`, which single-node SQLite KV already provides.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateNamespaceBody {
    title: String,
    #[serde(default, rename = "mode")]
    _mode: Option<InstantMode>,
}

#[derive(Deserialize)]
enum InstantMode {
    #[serde(rename = "instant")]
    Instant,
}

#[derive(Serialize)]
struct Namespace {
    id: String,
    title: String,
    supports_url_encoding: bool,
}

impl Namespace {
    fn from_record(
        authority: &super::accounts::V4InstanceContext,
        record: &KvNamespaceRecord,
    ) -> Self {
        Self {
            id: authority.public_resource_id(KIND, record.resource.id),
            title: record.resource.name.clone(),
            supports_url_encoding: true,
        }
    }
}

struct NamespaceListQuery {
    page: usize,
    per_page: usize,
    direction: Option<String>,
    order: Option<String>,
}

async fn create_namespace(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<CreateNamespaceBody>(request, req.request_id()).await?;
    if !valid_title(&body.title) {
        return Err(req.err(V4Error::InvalidField("/title")));
    }
    let api = state.kv_api().clone();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let record = tokio::task::spawn_blocking(move || {
        let driver = KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
        let created = ResourceController::new(api.storage(), api.pins().clone(), driver)
            .create_direct(
                account_id,
                BindingKind::KvNamespace,
                &body.title,
                open_compute_storage::kv::KV_SCHEMA_VERSION,
                request_id,
                now_ms(),
            )
            .map_err(|error| V4Error::from(&error))?;
        KvNamespaceRepository::new(api.storage().db())
            .get(account_id, created.resource_id)
            .map_err(|error| V4Error::from(&error))
    })
    .await
    .map_err(|_| req.err(V4Error::Internal))?
    .map_err(|error| req.err(error))?;
    Ok(success_response(
        req.context(),
        Namespace::from_record(state.v4_instance_context(), &record),
    ))
}

async fn list_namespaces(
    State(state): State<HttpState>,
    req: V4Account<Read>,
) -> Result<Response, ApiError> {
    let context = req.context();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let query =
        namespace_list_query(req.into_query()).map_err(|error| ApiError::new(error, request_id))?;
    if query.page == 0
        || query.per_page == 0
        || query.per_page > 1000
        || query
            .order
            .as_deref()
            .is_some_and(|value| !matches!(value, "id" | "title"))
        || query
            .direction
            .as_deref()
            .is_some_and(|value| !matches!(value, "asc" | "desc"))
    {
        return Err(ApiError::new(V4Error::InvalidRequest, request_id));
    }
    let records = KvNamespaceRepository::new(state.kv_api().storage().db())
        .list(account_id)
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))?;
    let total = records.len();
    let authority = state.v4_instance_context();
    let mut values: Vec<_> = records
        .iter()
        .map(|record| Namespace::from_record(authority, record))
        .collect();
    if query.order.as_deref() == Some("id") {
        values.sort_by(|left, right| left.id.cmp(&right.id));
    } else {
        values.sort_by(|left, right| left.title.cmp(&right.title));
    }
    if query.direction.as_deref() == Some("desc") {
        values.reverse();
    }
    let start = query.page.saturating_sub(1).saturating_mul(query.per_page);
    let values: Vec<_> = values
        .into_iter()
        .skip(start)
        .take(query.per_page)
        .collect();
    let count = values.len();
    Ok(paginated_response(
        context,
        values,
        super::V4ResultInfo {
            page: query.page,
            per_page: query.per_page,
            count,
            total_count: total,
            total_pages: total.div_ceil(query.per_page),
        },
    ))
}

async fn get_namespace(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, namespace_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = resolve_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    Ok(success_response(
        req.context(),
        Namespace::from_record(state.v4_instance_context(), &record),
    ))
}

async fn rename_namespace(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, namespace_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let record = resolve_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let body = json_body::<NamespaceBody>(request, req.request_id()).await?;
    if !valid_title(&body.title) {
        return Err(req.err(V4Error::InvalidField("/title")));
    }
    let api = state.kv_api().clone();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let record = tokio::task::spawn_blocking(move || {
        let driver = KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
        ResourceController::new(api.storage(), api.pins().clone(), driver)
            .rename(
                account_id,
                record.resource.id,
                &body.title,
                request_id,
                now_ms(),
            )
            .map_err(|error| V4Error::from(&error))?;
        KvNamespaceRepository::new(api.storage().db())
            .get(account_id, record.resource.id)
            .map_err(|error| V4Error::from(&error))
    })
    .await
    .map_err(|_| req.err(V4Error::Internal))?
    .map_err(|error| req.err(error))?;
    Ok(success_response(
        req.context(),
        Namespace::from_record(state.v4_instance_context(), &record),
    ))
}

async fn delete_namespace(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, namespace_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record = resolve_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let api = state.kv_api().clone();
    let request_id = req.request_id();
    let driver = KvResourceDriver::new(api.storage(), api.config().namespace_quota_bytes);
    let controller = ResourceController::new(api.storage(), api.pins().clone(), driver);
    let now = now_ms();
    // Close any cached SQLite pool handles before quarantine/rename on Windows.
    api.executor().evict_handle(record.resource.id);
    let result = controller
        .delete(
            req.account_id(),
            record.resource.id,
            request_id,
            now,
            api.delete_drain_timeout(),
        )
        .await;
    api.executor().evict_handle(record.resource.id);
    result.map_err(|error| req.platform_err(&error))?;
    Ok(success_response(req.context(), ()))
}

struct KeyListQuery {
    prefix: Option<String>,
    cursor: Option<String>,
    limit: Option<u16>,
}

#[derive(Serialize)]
struct KeyInfo {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiration: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Value>,
}

async fn list_keys(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Path((_, namespace_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let account_id = req.account_id();
    let request_id = req.request_id();
    let query =
        key_list_query(req.into_query()).map_err(|error| ApiError::new(error, request_id))?;
    let limit = query.limit.unwrap_or(1000);
    if limit == 0 || limit > KV_MAX_LIST_LIMIT {
        return Err(ApiError::new(V4Error::InvalidRequest, request_id));
    }
    let record = resolve_namespace(&state, account_id, &namespace_id, request_id)?;
    let api = state.kv_api();
    let binding = management_binding(
        api.storage(),
        account_id,
        record.resource.id,
        BindingKind::KvNamespace,
    )
    .map_err(|error| ApiError::new(V4Error::from(&error), request_id))?;
    let result = api
        .executor()
        .execute(
            &binding,
            KvCommand::List {
                prefix: query.prefix.unwrap_or_default(),
                limit,
                cursor: query.cursor,
            },
        )
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))?;
    let KvCommandResult::List { rows, cursor, .. } = result else {
        return Err(ApiError::new(V4Error::Internal, request_id));
    };
    let keys = rows
        .into_iter()
        .map(|row| {
            Ok(KeyInfo {
                name: String::from_utf8(row.key).map_err(|_| V4Error::Internal)?,
                expiration: row
                    .expires_at_ms
                    .map(|value| u64::try_from(value / 1000).map_err(|_| V4Error::Internal))
                    .transpose()?,
                metadata: row
                    .metadata_json
                    .as_deref()
                    .map(|value| serde_json::from_slice(value).map_err(|_| V4Error::Internal))
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>, V4Error>>()
        .map_err(|error| ApiError::new(error, request_id))?;
    Ok(cursor_response(request_id, keys, cursor))
}

pub(super) fn resolve_namespace(
    state: &HttpState,
    account_id: InstanceId,
    namespace_id: &str,
    request_id: RequestId,
) -> Result<KvNamespaceRecord, ApiError> {
    KvNamespaceRepository::new(state.kv_api().storage().db())
        .get_by_public_id(account_id, namespace_id)
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))
}

#[derive(Serialize)]
struct CursorEnvelope<T> {
    success: bool,
    result: T,
    result_info: CursorInfo,
    errors: [Value; 0],
    messages: [Value; 0],
}

#[derive(Serialize)]
struct CursorInfo {
    count: usize,
    cursor: String,
}

fn cursor_response<T: Serialize>(
    request_id: RequestId,
    values: Vec<T>,
    cursor: Option<String>,
) -> Response {
    let count = values.len();
    let mut response = Json(CursorEnvelope {
        success: true,
        result: values,
        result_info: CursorInfo {
            count,
            cursor: cursor.unwrap_or_default(),
        },
        errors: [],
        messages: [],
    })
    .into_response();
    attach_request_id(&mut response, request_id);
    response
}

fn attach_request_id(response: &mut Response, request_id: RequestId) {
    if let Ok(value) = HeaderValue::from_str(&request_id.to_string()) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
}

fn valid_title(title: &str) -> bool {
    !title.is_empty() && title.len() <= 512
}

fn namespace_list_query(
    mut values: BTreeMap<String, String>,
) -> Result<NamespaceListQuery, V4Error> {
    let page = take_usize(&mut values, "page")?.unwrap_or(1);
    let per_page = take_usize(&mut values, "per_page")?.unwrap_or(20);
    let direction = values.remove("direction");
    let order = values.remove("order");
    if !values.is_empty() {
        return Err(V4Error::InvalidRequest);
    }
    Ok(NamespaceListQuery {
        page,
        per_page,
        direction,
        order,
    })
}

fn key_list_query(mut values: BTreeMap<String, String>) -> Result<KeyListQuery, V4Error> {
    let prefix = values.remove("prefix");
    let cursor = values.remove("cursor");
    let limit = values
        .remove("limit")
        .map(|value| value.parse().map_err(|_| V4Error::InvalidRequest))
        .transpose()?;
    if !values.is_empty() {
        return Err(V4Error::InvalidRequest);
    }
    Ok(KeyListQuery {
        prefix,
        cursor,
        limit,
    })
}

fn take_usize(values: &mut BTreeMap<String, String>, key: &str) -> Result<Option<usize>, V4Error> {
    values
        .remove(key)
        .map(|value| value.parse().map_err(|_| V4Error::InvalidRequest))
        .transpose()
}
