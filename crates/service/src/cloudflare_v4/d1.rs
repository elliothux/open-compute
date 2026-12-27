//! Official Cloudflare v4 D1 catalog and SQL adapter.

use super::extract::{ApiError, ProductWrite, Read, V4Account, V4AccountNoQuery, json_body};
use super::storage::{iso_timestamp, now_ms};
use super::{V4Error, V4ResourceKind, paginated_response, success_response};
use crate::http::HttpState;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use open_compute_core::{BindingKind, InstanceId, RequestId};
use open_compute_storage::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1DatabaseRecord, D1DatabaseRepository, D1Statement,
    D1StatementResult, D1Value,
};
use open_compute_workers::{D1ResourceDriver, ResourceController};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

const KIND: V4ResourceKind = V4ResourceKind::D1Database;

pub(super) fn router() -> Router<HttpState> {
    Router::new()
        .route(
            "/accounts/{account_id}/d1/database",
            post(create_database).get(list_databases),
        )
        .route(
            "/accounts/{account_id}/d1/database/{database_id}",
            get(get_database)
                .put(update_database)
                .patch(update_database)
                .delete(delete_database),
        )
        .route(
            "/accounts/{account_id}/d1/database/{database_id}/query",
            post(query_database),
        )
        .route(
            "/accounts/{account_id}/d1/database/{database_id}/raw",
            post(raw_database),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDatabase {
    name: String,
    jurisdiction: Option<String>,
    primary_location_hint: Option<String>,
    read_replication: Option<ReadReplication>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadReplication {
    mode: String,
}

#[derive(Serialize)]
struct Database {
    uuid: String,
    name: String,
    created_at: String,
    version: &'static str,
    jurisdiction: Option<String>,
    read_replication: Replication,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_tables: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_size: Option<u64>,
}

#[derive(Serialize)]
struct Replication {
    mode: &'static str,
}

impl Database {
    fn from_record(
        authority: &super::accounts::V4InstanceContext,
        record: &D1DatabaseRecord,
    ) -> Result<Self, V4Error> {
        Ok(Self {
            uuid: authority.public_resource_id(KIND, record.resource.id),
            name: record.resource.name.clone(),
            created_at: iso_timestamp(record.resource.created_at_ms)?,
            version: "production",
            jurisdiction: None,
            read_replication: Replication { mode: "disabled" },
            num_tables: None,
            file_size: None,
        })
    }
}

async fn create_database(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<CreateDatabase>(request, req.request_id()).await?;
    if !valid_database_name(&body.name) {
        return Err(req.err(V4Error::InvalidField("/name")));
    }
    if body
        .jurisdiction
        .as_deref()
        .is_some_and(|value| !matches!(value, "eu" | "fedramp" | "us"))
    {
        return Err(req.err(V4Error::InvalidField("/jurisdiction")));
    }
    if body
        .primary_location_hint
        .as_deref()
        .is_some_and(|value| !matches!(value, "wnam" | "enam" | "weur" | "eeur" | "apac" | "oc"))
    {
        return Err(req.err(V4Error::InvalidField("/primary_location_hint")));
    }
    if body
        .read_replication
        .as_ref()
        .is_some_and(|replication| !matches!(replication.mode.as_str(), "auto" | "disabled"))
    {
        return Err(req.err(V4Error::InvalidField("/read_replication/mode")));
    }
    if body.jurisdiction.is_some()
        || body.primary_location_hint.is_some()
        || body
            .read_replication
            .as_ref()
            .is_some_and(|replication| replication.mode == "auto")
    {
        return Err(req.err(V4Error::Unsupported));
    }
    let api = state.d1_api().clone();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let record = tokio::task::spawn_blocking(move || {
        let driver = D1ResourceDriver::new(api.storage(), api.config().database_quota_bytes);
        let created = ResourceController::new(api.storage(), api.pins().clone(), driver)
            .create_direct(
                account_id,
                BindingKind::D1Database,
                &body.name,
                D1_DATABASE_SCHEMA_VERSION,
                request_id,
                now_ms(),
            )
            .map_err(|error| V4Error::from(&error))?;
        D1DatabaseRepository::new(api.storage().db())
            .get(account_id, created.resource_id)
            .map_err(|error| V4Error::from(&error))
    })
    .await
    .map_err(|_| req.err(V4Error::Internal))?
    .map_err(|error| req.err(error))?;
    let database = Database::from_record(state.v4_instance_context(), &record)
        .map_err(|error| req.err(error))?;
    Ok(success_response(req.context(), database))
}

struct ListQuery {
    page: usize,
    per_page: usize,
    name: Option<String>,
}

const fn one() -> usize {
    1
}

const fn twenty() -> usize {
    20
}

async fn list_databases(
    State(state): State<HttpState>,
    req: V4Account<Read>,
) -> Result<Response, ApiError> {
    let context = req.context();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let query = list_query(req.into_query()).map_err(|error| ApiError::new(error, request_id))?;
    if query.page == 0 || query.per_page == 0 || query.per_page > 1000 {
        return Err(ApiError::new(V4Error::InvalidRequest, request_id));
    }
    let records = D1DatabaseRepository::new(state.d1_api().storage().db())
        .list(account_id)
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))?;
    let filtered: Vec<_> = records
        .iter()
        .filter(|record| {
            record.resource.state == open_compute_core::ResourceState::Ready
                && query
                    .name
                    .as_deref()
                    .is_none_or(|name| record.resource.name.contains(name))
        })
        .collect();
    let total = filtered.len();
    let start = query.page.saturating_sub(1).saturating_mul(query.per_page);
    let authority = state.v4_instance_context();
    let databases = filtered
        .into_iter()
        .skip(start)
        .take(query.per_page)
        .map(|record| Database::from_record(authority, record))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ApiError::new(error, request_id))?;
    let count = databases.len();
    Ok(paginated_response(
        context,
        databases,
        super::V4ResultInfo {
            page: query.page,
            per_page: query.per_page,
            count,
            total_count: total,
            total_pages: total.div_ceil(query.per_page),
        },
    ))
}

async fn get_database(
    State(state): State<HttpState>,
    req: V4Account<Read>,
    Path((_, database_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let context = req.context();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let fields =
        database_fields(req.into_query()).map_err(|error| ApiError::new(error, request_id))?;
    let record = resolve_database(&state, account_id, &database_id, request_id)?;
    let mut database = Database::from_record(state.v4_instance_context(), &record)
        .map_err(|error| ApiError::new(error, request_id))?;
    if state.d1_api().transport().is_runtime_attached()
        && let Ok(stats) = state
            .d1_api()
            .coordinator()
            .stats(account_id, record.resource.id)
            .await
    {
        database.num_tables = Some(stats.num_tables);
        database.file_size = Some(stats.file_size);
    }
    let database = filtered_database(database, fields.as_deref())
        .map_err(|error| ApiError::new(error, request_id))?;
    Ok(success_response(context, database))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateDatabase {
    read_replication: Option<ReadReplication>,
}

async fn update_database(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, database_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let require_replication = request.method() == axum::http::Method::PUT;
    let record = resolve_database(&state, req.account_id(), &database_id, req.request_id())?;
    let body = json_body::<UpdateDatabase>(request, req.request_id()).await?;
    if require_replication && body.read_replication.is_none() {
        return Err(req.err(V4Error::InvalidField("/read_replication")));
    }
    if body
        .read_replication
        .as_ref()
        .is_some_and(|replication| !matches!(replication.mode.as_str(), "auto" | "disabled"))
    {
        return Err(req.err(V4Error::InvalidField("/read_replication/mode")));
    }
    if body
        .read_replication
        .as_ref()
        .is_some_and(|replication| replication.mode == "auto")
    {
        return Err(req.err(V4Error::Unsupported));
    }
    let database = Database::from_record(state.v4_instance_context(), &record)
        .map_err(|error| req.err(error))?;
    Ok(success_response(req.context(), database))
}

async fn run_fenced_blocking<T, F>(
    fence: open_compute_workers::resource_pins::ResourceFence,
    operation: F,
) -> Result<(open_compute_workers::resource_pins::ResourceFence, T), open_compute_core::PlatformError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, open_compute_core::PlatformError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let output = operation()?;
        Ok((fence, output))
    })
    .await
    .map_err(|_| {
        open_compute_core::PlatformError::new(
            open_compute_core::ErrorCode::ResourceUnavailable,
            "D1 delete transition failed",
        )
    })?
}

/// Fence calls, reject unresolved restore intents, transition to `Deleting`, wipe the workerd
/// DO actor, and tombstone the D1 database. Moving `ResourceFence` into `spawn_blocking` keeps it
/// held across the transition even if the awaiting future is cancelled mid-task, and holding it
/// across every subsequent `.await` ensures timeouts, cancellations, and errors release only this
/// caller's fence.
pub(crate) async fn guarded_delete_d1_database(
    api: &crate::D1ApiState,
    account_id: InstanceId,
    resource_id: open_compute_core::ResourceId,
    request_id: RequestId,
    delete_now: i64,
) -> Result<(), open_compute_core::PlatformError> {
    let fence = api
        .pins()
        .acquire_fence(resource_id, api.delete_drain_timeout())
        .await?;
    let transition_storage = api.storage().clone();
    let (_fence, ()) = run_fenced_blocking(fence, move || {
        if open_compute_storage::d1::D1SnapshotRepository::new(transition_storage.db())
            .active_restore(account_id, resource_id)?
            .is_some()
        {
            return Err(open_compute_core::PlatformError::new(
                open_compute_core::ErrorCode::D1Overloaded,
                "D1 database has an unresolved restore fence",
            ));
        }
        open_compute_storage::resources::ResourceRepository::new(transition_storage.db())
            .begin_delete(account_id, resource_id, delete_now)
    })
    .await?;
    api.coordinator()
        .delete_database_data(account_id, resource_id)
        .await?;
    let driver = D1ResourceDriver::new(api.storage(), api.config().database_quota_bytes);
    ResourceController::new(api.storage(), api.pins().clone(), driver)
        .delete(
            account_id,
            resource_id,
            request_id,
            delete_now,
            api.delete_drain_timeout(),
        )
        .await
}

async fn delete_database(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, database_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let record =
        resolve_database_for_delete(&state, req.account_id(), &database_id, req.request_id())?;
    let api = state.d1_api().clone();
    let account_id = req.account_id();
    let resource_id = record.resource.id;
    // Check referrers before fencing so referenced databases are never disrupted.
    let referrers = open_compute_storage::resources::ResourceRepository::new(api.storage().db())
        .referrers(resource_id)
        .map_err(|error| req.platform_err(&error))?;
    if !referrers.is_empty() {
        return Err(req.platform_err(&open_compute_core::PlatformError::new(
            open_compute_core::ErrorCode::ResourceReferenced,
            "resource still has retained referrers",
        )));
    }
    guarded_delete_d1_database(&api, account_id, resource_id, req.request_id(), now_ms())
        .await
        .map_err(|error| req.platform_err(&error))?;
    Ok(success_response(req.context(), ()))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum QueryBody {
    Single(Statement),
    Batch(BatchStatements),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchStatements {
    batch: Vec<Statement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    sql: String,
    #[serde(default)]
    params: Vec<String>,
}

impl QueryBody {
    fn statements(self) -> Vec<D1Statement> {
        let statements = match self {
            Self::Single(statement) => vec![statement],
            Self::Batch(BatchStatements { batch }) => batch,
        };
        statements
            .into_iter()
            .map(|statement| D1Statement {
                sql: statement.sql,
                params: statement.params.into_iter().map(D1Value::Text).collect(),
            })
            .collect()
    }
}

async fn query_database(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, database_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    run_query(state, req, database_id, request, false).await
}

async fn raw_database(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, database_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    run_query(state, req, database_id, request, true).await
}

async fn run_query(
    state: HttpState,
    req: V4AccountNoQuery<ProductWrite>,
    database_id: String,
    request: Request,
    raw: bool,
) -> Result<Response, ApiError> {
    let record = resolve_database(&state, req.account_id(), &database_id, req.request_id())?;
    let body = json_body::<QueryBody>(request, req.request_id()).await?;
    let results = state
        .d1_api()
        .coordinator()
        .cloudflare_v4_query(req.account_id(), record.resource.id, body.statements(), raw)
        .await
        .map_err(|error| req.platform_err(&error))?;
    if raw {
        let results = results
            .into_iter()
            .map(raw_result)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| req.err(error))?;
        Ok(success_response(req.context(), results))
    } else {
        let results = results
            .into_iter()
            .map(object_result)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| req.err(error))?;
        Ok(success_response(req.context(), results))
    }
}

#[derive(Serialize)]
struct ObjectResult {
    success: bool,
    results: Vec<Map<String, Value>>,
    meta: open_compute_storage::d1::D1Meta,
}

#[derive(Serialize)]
struct RawResult {
    success: bool,
    results: RawRows,
    meta: open_compute_storage::d1::D1Meta,
}

#[derive(Serialize)]
struct RawRows {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

fn object_result(result: D1StatementResult) -> Result<ObjectResult, V4Error> {
    let rows = result
        .rows
        .into_iter()
        .map(|row| {
            result
                .columns
                .iter()
                .cloned()
                .zip(row.into_iter().map(value))
                .map(|(column, value)| value.map(|value| (column, value)))
                .collect()
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ObjectResult {
        success: true,
        results: rows,
        meta: result.meta,
    })
}

fn raw_result(result: D1StatementResult) -> Result<RawResult, V4Error> {
    Ok(RawResult {
        success: true,
        results: RawRows {
            columns: result.columns,
            rows: result
                .rows
                .into_iter()
                .map(|row| row.into_iter().map(value).collect())
                .collect::<Result<Vec<_>, _>>()?,
        },
        meta: result.meta,
    })
}

fn value(value: D1Value) -> Result<Value, V4Error> {
    Ok(match value {
        D1Value::Null => Value::Null,
        D1Value::Integer(value) => Value::from(value),
        D1Value::Real(value) => serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or(V4Error::Internal)?,
        D1Value::Text(value) => Value::String(value),
        D1Value::Blob(value) => Value::Array(value.into_iter().map(Value::from).collect()),
    })
}

fn valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'_' | b'-'))
        })
}

fn database_fields(mut values: BTreeMap<String, String>) -> Result<Option<Vec<String>>, V4Error> {
    let fields = values.remove("fields").map(|value| {
        value
            .split(',')
            .map(|field| {
                if matches!(
                    field,
                    "uuid"
                        | "name"
                        | "created_at"
                        | "version"
                        | "jurisdiction"
                        | "num_tables"
                        | "file_size"
                        | "running_in_region"
                        | "read_replication"
                ) {
                    Ok(field.to_owned())
                } else {
                    Err(V4Error::InvalidRequest)
                }
            })
            .collect::<Result<Vec<_>, _>>()
    });
    if !values.is_empty() {
        return Err(V4Error::InvalidRequest);
    }
    let fields = fields.transpose()?;
    if fields.as_ref().is_some_and(Vec::is_empty) {
        return Err(V4Error::InvalidRequest);
    }
    Ok(fields)
}

fn filtered_database(database: Database, fields: Option<&[String]>) -> Result<Value, V4Error> {
    let mut value = serde_json::to_value(database).map_err(|_| V4Error::Internal)?;
    if let Some(fields) = fields {
        let object = value.as_object_mut().ok_or(V4Error::Internal)?;
        object.retain(|key, _| fields.iter().any(|field| field == key));
    }
    Ok(value)
}

fn list_query(mut values: BTreeMap<String, String>) -> Result<ListQuery, V4Error> {
    let parse = |value: Option<String>, default| {
        value
            .map(|value| value.parse().map_err(|_| V4Error::InvalidRequest))
            .transpose()
            .map(|value| value.unwrap_or(default))
    };
    let page = parse(values.remove("page"), one())?;
    let per_page = parse(values.remove("per_page"), twenty())?;
    let name = values.remove("name");
    if !values.is_empty() {
        return Err(V4Error::InvalidRequest);
    }
    Ok(ListQuery {
        page,
        per_page,
        name,
    })
}

fn resolve_database(
    state: &HttpState,
    account_id: InstanceId,
    database_id: &str,
    request_id: RequestId,
) -> Result<D1DatabaseRecord, ApiError> {
    D1DatabaseRepository::new(state.d1_api().storage().db())
        .get_by_public_id(account_id, database_id)
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))
}

fn resolve_database_for_delete(
    state: &HttpState,
    account_id: InstanceId,
    database_id: &str,
    request_id: RequestId,
) -> Result<D1DatabaseRecord, ApiError> {
    D1DatabaseRepository::new(state.d1_api().storage().db())
        .get_by_public_id_for_delete(account_id, database_id)
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))
}

#[cfg(test)]
mod tests {
    use super::{QueryBody, valid_database_name, value};
    use open_compute_storage::d1::D1Value;

    #[test]
    fn database_names_and_non_finite_values_fail_closed() {
        assert!(valid_database_name("db-name_1"));
        assert!(!valid_database_name("-db"));
        assert!(!valid_database_name("db.name"));
        assert!(value(D1Value::Real(f64::NAN)).is_err());
        assert!(value(D1Value::Real(f64::INFINITY)).is_err());
    }

    #[test]
    fn batch_shape_rejects_unknown_fields_and_matches_frozen_empty_array_contract() {
        assert!(
            serde_json::from_value::<QueryBody>(serde_json::json!({
                "batch": [],
                "unknown": true
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<QueryBody>(serde_json::json!({ "batch": [] })).is_ok());
    }

    #[tokio::test]
    async fn run_fenced_blocking_keeps_fence_held_after_caller_cancellation() {
        use open_compute_core::{ErrorCode, ResourceId};
        use open_compute_workers::ResourcePins;
        use std::sync::mpsc;
        use std::time::Duration;

        let pins = ResourcePins::new();
        let resource_id = ResourceId::generate();
        let fence = pins
            .acquire_fence(resource_id, Duration::from_secs(1))
            .await
            .unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (exited_tx, exited_rx) = tokio::sync::oneshot::channel();

        let fut = super::run_fenced_blocking(fence, move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            let _ = exited_tx.send(());
            Ok(())
        });
        let mut pinned = Box::pin(fut);
        tokio::select! {
            _ = &mut pinned => panic!("blocking closure returned before release"),
            res = entered_rx => res.unwrap(),
        }
        drop(pinned);

        assert_eq!(
            pins.try_pin(resource_id).unwrap_err().code(),
            ErrorCode::ResourceNotReady
        );

        release_tx.send(()).unwrap();
        exited_rx.await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            if let Ok(pin) = pins.try_pin(resource_id) {
                drop(pin);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fence was not released after blocking task exited"
            );
            tokio::task::yield_now().await;
        }

        // Returning an error drops the fence inside the blocking thread.
        let fence = pins
            .acquire_fence(resource_id, Duration::from_secs(1))
            .await
            .unwrap();
        let err = super::run_fenced_blocking::<(), _>(fence, || {
            Err(open_compute_core::PlatformError::new(
                ErrorCode::D1Overloaded,
                "blocked",
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::D1Overloaded);
        assert!(pins.try_pin(resource_id).is_ok());
    }
}
