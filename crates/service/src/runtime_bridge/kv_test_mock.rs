//! In-memory `/internal/admin/kv/*` Unix-socket mock server for service unit tests.

use super::WorkerdTransport;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;

#[derive(Clone)]
struct MockEntry {
    value: Vec<u8>,
    expiration_ms: Option<i64>,
    metadata: Option<Value>,
}

#[derive(Default)]
struct MockState {
    namespaces: BTreeMap<String, BTreeMap<String, MockEntry>>,
    mutation_version: u64,
}

type MockStore = Arc<Mutex<MockState>>;

/// Spawn a faithful in-memory `/internal/admin/kv/*` mock server and return a bound `WorkerdTransport`.
pub(crate) async fn spawn_mock_kv_admin_transport() -> (tempfile::TempDir, WorkerdTransport) {
    let store: MockStore = Arc::new(Mutex::new(MockState::default()));
    let app = Router::new()
        .route("/internal/admin/kv/keys", post(keys))
        .route("/internal/admin/kv/values/get", post(values_get))
        .route("/internal/admin/kv/metadata/get", post(metadata_get))
        .route("/internal/admin/kv/values/put", post(values_put))
        .route("/internal/admin/kv/values/delete", post(values_delete))
        .route("/internal/admin/kv/bulk/put", post(bulk_put))
        .route("/internal/admin/kv/bulk/get", post(bulk_get))
        .route("/internal/admin/kv/bulk/delete", post(bulk_delete))
        .route(
            "/internal/admin/kv/namespace/delete",
            post(namespace_delete),
        )
        .route("/internal/admin/kv/export", post(export_entries))
        .route("/internal/admin/kv/import", post(import_entries))
        .with_state(store);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("kv-admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (dir, WorkerdTransport::for_test_endpoint(&socket))
}

fn now_ms() -> i64 {
    open_compute_core::wall_time_ms()
}

fn is_live(entry: &MockEntry, now: i64) -> bool {
    entry.expiration_ms.is_none_or(|exp| exp > now)
}

fn resolve_expiration_ms(expiration: Option<u64>, expiration_ttl: Option<u64>) -> Option<i64> {
    if let Some(ttl) = expiration_ttl {
        return Some(now_ms().saturating_add(i64::try_from(ttl).unwrap_or(0) * 1000));
    }
    expiration.map(|sec| i64::try_from(sec).unwrap_or(0) * 1000)
}

async fn keys(State(store): State<MockStore>, axum::Json(body): axum::Json<Value>) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let prefix = body["prefix"].as_str().unwrap_or_default();
    let limit = usize::try_from(body["limit"].as_u64().unwrap_or(1000)).unwrap_or(1000);
    let cursor = body["cursor"].as_str().map(str::to_owned);
    let now = now_ms();
    let guard = store.lock().unwrap();
    let mut matched = Vec::new();
    if let Some(map) = guard.namespaces.get(ns) {
        for (k, entry) in map {
            if !k.starts_with(prefix) || !is_live(entry, now) {
                continue;
            }
            if let Some(ref cur) = cursor
                && k <= cur
            {
                continue;
            }
            matched.push((k.clone(), entry.clone()));
        }
    }
    let has_more = matched.len() > limit;
    matched.truncate(limit);
    let next_cursor = if has_more {
        matched.last().map(|(k, _)| k.clone())
    } else {
        None
    };
    let keys: Vec<Value> = matched
        .into_iter()
        .map(|(name, entry)| {
            let mut obj = serde_json::Map::new();
            obj.insert("name".to_owned(), Value::String(name));
            if let Some(exp) = entry.expiration_ms {
                obj.insert("expiration".to_owned(), Value::from(exp / 1000));
            }
            if let Some(meta) = entry.metadata {
                obj.insert("metadata".to_owned(), meta);
            }
            Value::Object(obj)
        })
        .collect();
    axum::Json(serde_json::json!({
        "keys": keys,
        "list_complete": !has_more,
        "cursor": next_cursor,
    }))
    .into_response()
}

async fn values_get(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let key = body["key"].as_str().unwrap_or_default();
    let now = now_ms();
    let guard = store.lock().unwrap();
    let Some(entry) = guard
        .namespaces
        .get(ns)
        .and_then(|map| map.get(key))
        .filter(|entry| is_live(entry, now))
        .cloned()
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = (StatusCode::OK, entry.value).into_response();
    if let Some(exp) = entry.expiration_ms {
        let secs = (exp / 1000).to_string();
        resp.headers_mut().insert(
            HeaderName::from_static("x-open-compute-kv-expiration"),
            HeaderValue::from_str(&secs).unwrap(),
        );
    }
    resp
}

async fn metadata_get(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let key = body["key"].as_str().unwrap_or_default();
    let now = now_ms();
    let guard = store.lock().unwrap();
    let Some(entry) = guard
        .namespaces
        .get(ns)
        .and_then(|map| map.get(key))
        .filter(|entry| is_live(entry, now))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    axum::Json(serde_json::json!({
        "metadata": entry.metadata.clone().unwrap_or(Value::Null),
    }))
    .into_response()
}

async fn values_put(State(store): State<MockStore>, request: Request) -> Response {
    let ns = request
        .headers()
        .get("x-open-compute-kv-namespace")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let key_b64 = request
        .headers()
        .get("x-open-compute-kv-key-base64")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let key = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(key_b64)
            .unwrap(),
    )
    .unwrap();
    let expiration = request
        .headers()
        .get("x-open-compute-kv-expiration")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let expiration_ttl = request
        .headers()
        .get("x-open-compute-kv-expiration-ttl")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let metadata = request
        .headers()
        .get("x-open-compute-kv-metadata-base64")
        .and_then(|v| v.to_str().ok())
        .map(|b64| {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            serde_json::from_slice::<Value>(&raw).unwrap()
        });
    let value = to_bytes(request.into_body(), 26 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    let mut guard = store.lock().unwrap();
    guard.namespaces.entry(ns).or_default().insert(
        key,
        MockEntry {
            value,
            expiration_ms: resolve_expiration_ms(expiration, expiration_ttl),
            metadata,
        },
    );
    guard.mutation_version = guard.mutation_version.saturating_add(1);
    axum::Json(serde_json::json!({"success": true})).into_response()
}

async fn values_delete(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let key = body["key"].as_str().unwrap_or_default();
    let mut guard = store.lock().unwrap();
    if guard
        .namespaces
        .get_mut(ns)
        .and_then(|map| map.remove(key))
        .is_some()
    {
        guard.mutation_version = guard.mutation_version.saturating_add(1);
    }
    axum::Json(serde_json::json!({"success": true})).into_response()
}

async fn bulk_put(State(store): State<MockStore>, axum::Json(body): axum::Json<Value>) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default().to_owned();
    let items = body["items"].as_array().cloned().unwrap_or_default();
    let mut guard = store.lock().unwrap();
    let map = guard.namespaces.entry(ns).or_default();
    let mut ok = 0_usize;
    for item in items {
        let key = item["key"].as_str().unwrap().to_owned();
        let value = base64::engine::general_purpose::STANDARD
            .decode(item["value_base64"].as_str().unwrap())
            .unwrap();
        let expiration = item["expiration"].as_u64();
        let expiration_ttl = item["expiration_ttl"].as_u64();
        let metadata = item.get("metadata").cloned().filter(|v| !v.is_null());
        map.insert(
            key,
            MockEntry {
                value,
                expiration_ms: resolve_expiration_ms(expiration, expiration_ttl),
                metadata,
            },
        );
        ok += 1;
    }
    if ok > 0 {
        guard.mutation_version = guard.mutation_version.saturating_add(1);
    }
    axum::Json(serde_json::json!({
        "successful_key_count": ok,
        "unsuccessful_keys": [],
    }))
    .into_response()
}

async fn bulk_get(State(store): State<MockStore>, axum::Json(body): axum::Json<Value>) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let keys = body["keys"].as_array().cloned().unwrap_or_default();
    let now = now_ms();
    let guard = store.lock().unwrap();
    let entries: Vec<Value> = keys
        .into_iter()
        .map(|k| {
            let key = k.as_str().unwrap_or_default();
            match guard
                .namespaces
                .get(ns)
                .and_then(|map| map.get(key))
                .filter(|entry| is_live(entry, now))
            {
                None => Value::Null,
                Some(entry) => serde_json::json!({
                    "value_base64": base64::engine::general_purpose::STANDARD.encode(&entry.value),
                    "expiration": entry.expiration_ms.map(|ms| ms / 1000),
                    "metadata": entry.metadata,
                }),
            }
        })
        .collect();
    axum::Json(serde_json::json!({"entries": entries})).into_response()
}

async fn bulk_delete(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let keys = body["keys"].as_array().cloned().unwrap_or_default();
    let mut guard = store.lock().unwrap();
    let mut ok = 0_usize;
    for k in keys {
        if let Some(key) = k.as_str() {
            if let Some(map) = guard.namespaces.get_mut(ns) {
                map.remove(key);
            }
            ok += 1;
        }
    }
    if ok > 0 {
        guard.mutation_version = guard.mutation_version.saturating_add(1);
    }
    axum::Json(serde_json::json!({
        "successful_key_count": ok,
        "unsuccessful_keys": [],
    }))
    .into_response()
}

async fn namespace_delete(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let mut guard = store.lock().unwrap();
    let deleted = guard
        .namespaces
        .remove(ns)
        .map_or(0_u64, |map| u64::try_from(map.len()).unwrap_or(0));
    if deleted > 0 {
        guard.mutation_version = guard.mutation_version.saturating_add(1);
    }
    axum::Json(serde_json::json!({"success": true, "deleted_keys": deleted})).into_response()
}

async fn export_entries(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default();
    let now = now_ms();
    let guard = store.lock().unwrap();
    let entries: Vec<Value> = guard
        .namespaces
        .get(ns)
        .into_iter()
        .flat_map(|map| map.iter())
        .filter(|(_, entry)| is_live(entry, now))
        .map(|(key, entry)| {
            serde_json::json!({
                "key": key,
                "value_base64": base64::engine::general_purpose::STANDARD.encode(&entry.value),
                "expiration_ms": entry.expiration_ms,
                "metadata_json": entry.metadata.as_ref().map(|v| serde_json::to_string(v).unwrap()),
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "entries": entries,
        "list_complete": true,
        "mutation_version": guard.mutation_version,
        "as_of_ms": now,
    }))
    .into_response()
}

async fn import_entries(
    State(store): State<MockStore>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let ns = body["namespace"].as_str().unwrap_or_default().to_owned();
    let entries = body["entries"].as_array().cloned().unwrap_or_default();
    let now = now_ms();
    let mut guard = store.lock().unwrap();
    let map = guard.namespaces.entry(ns).or_default();
    let mut imported = 0_u64;
    let mut skipped_expired = 0_u64;
    for entry in entries {
        let expiration_ms = entry["expiration_ms"].as_i64();
        if expiration_ms.is_some_and(|exp| exp <= now) {
            skipped_expired += 1;
            continue;
        }
        let key = entry["key"].as_str().unwrap().to_owned();
        let value = base64::engine::general_purpose::STANDARD
            .decode(entry["value_base64"].as_str().unwrap())
            .unwrap();
        let metadata = entry["metadata_json"]
            .as_str()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap());
        map.insert(
            key,
            MockEntry {
                value,
                expiration_ms,
                metadata,
            },
        );
        imported += 1;
    }
    if imported > 0 {
        guard.mutation_version = guard.mutation_version.saturating_add(1);
    }
    axum::Json(serde_json::json!({
        "imported": imported,
        "skipped_expired": skipped_expired,
    }))
    .into_response()
}
