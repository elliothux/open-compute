//! Official KV bulk read, write, and delete operations routed via `WorkerdTransport`.

use super::{MAX_BULK_BODY, MAX_BULK_KEYS, MAX_VALUE_BODY, resolve_ready_namespace};
use crate::cloudflare_v4::extract::{
    ApiError, ProductWrite, Read, V4AccountNoQuery, json_body, json_body_with_limit,
};
use crate::cloudflare_v4::storage::now_ms;
use crate::cloudflare_v4::{V4Error, success_response};
use crate::http::HttpState;
use crate::runtime_bridge::{KvAdminBulkPutItem, kv_admin_namespace_name};
use axum::extract::{Path, Request, State};
use axum::response::Response;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const BULK_PUT_CHUNK_ITEMS: usize = 500;
const BULK_PUT_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const BULK_DELETE_CHUNK_KEYS: usize = 1_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkPut {
    key: String,
    value: String,
    #[serde(default)]
    base64: bool,
    expiration: Option<u64>,
    expiration_ttl: Option<u64>,
    #[serde(default)]
    metadata: Option<Value>,
}

pub(super) async fn update(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, namespace_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let values =
        json_body_with_limit::<Vec<BulkPut>>(request, req.request_id(), MAX_BULK_BODY).await?;
    if values.len() > MAX_BULK_KEYS {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let now_seconds = u64::try_from(now_ms() / 1000).map_err(|_| req.err(V4Error::Internal))?;
    let minimum_expiration = now_seconds
        .checked_add(60)
        .ok_or_else(|| req.err(V4Error::Internal))?;
    let mut items = Vec::with_capacity(values.len());
    for value in values {
        if open_compute_storage::kv::validate_key(&value.key).is_err()
            || value.expiration_ttl.is_some_and(|ttl| ttl < 60)
            || value.expiration_ttl.is_none()
                && value
                    .expiration
                    .is_some_and(|expiration| expiration < minimum_expiration)
        {
            return Err(req.err(V4Error::InvalidRequest));
        }
        let bytes = if value.base64 {
            base64::engine::general_purpose::STANDARD
                .decode(value.value)
                .map_err(|_| req.err(V4Error::InvalidRequest))?
        } else {
            value.value.into_bytes()
        };
        if bytes.len() > MAX_VALUE_BODY
            || value.metadata.as_ref().is_some_and(|metadata| {
                open_compute_storage::kv::canonical_metadata(metadata).is_err()
            })
        {
            return Err(req.err(V4Error::InvalidRequest));
        }
        items.push(KvAdminBulkPutItem {
            key: value.key,
            value_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            expiration: value.expiration,
            expiration_ttl: value.expiration_ttl,
            metadata: value.metadata.filter(|metadata| !metadata.is_null()),
        });
    }
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    let mut successful_key_count = 0_usize;
    let mut unsuccessful_keys = Vec::new();
    let mut chunk = Vec::new();
    let mut chunk_bytes = 0_usize;
    for item in items {
        let item_bytes = item.key.len().saturating_add(item.value_base64.len());
        if !chunk.is_empty()
            && (chunk.len() >= BULK_PUT_CHUNK_ITEMS
                || chunk_bytes.saturating_add(item_bytes) > BULK_PUT_CHUNK_BYTES)
        {
            let res = state
                .kv_api()
                .transport()
                .kv_bulk_put(&namespace, &chunk)
                .await
                .map_err(|error| req.err(V4Error::from(&error)))?;
            successful_key_count = successful_key_count.saturating_add(res.successful_key_count);
            unsuccessful_keys.extend(res.unsuccessful_keys);
            chunk.clear();
            chunk_bytes = 0;
        }
        chunk_bytes = chunk_bytes.saturating_add(item_bytes);
        chunk.push(item);
    }
    if !chunk.is_empty() {
        let res = state
            .kv_api()
            .transport()
            .kv_bulk_put(&namespace, &chunk)
            .await
            .map_err(|error| req.err(V4Error::from(&error)))?;
        successful_key_count = successful_key_count.saturating_add(res.successful_key_count);
        unsuccessful_keys.extend(res.unsuccessful_keys);
    }
    Ok(success_response(
        req.context(),
        BulkMutationResult {
            successful_key_count,
            unsuccessful_keys,
        },
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkGet {
    keys: Vec<String>,
    #[serde(default)]
    r#type: BulkType,
    #[serde(default, rename = "withMetadata")]
    with_metadata: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BulkType {
    #[default]
    Text,
    Json,
}

pub(super) async fn get(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, namespace_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let body = json_body::<BulkGet>(request, req.request_id()).await?;
    if body.keys.len() > 100
        || body
            .keys
            .iter()
            .any(|key| open_compute_storage::kv::validate_key(key).is_err())
    {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    let entries = if body.keys.is_empty() {
        Vec::new()
    } else {
        state
            .kv_api()
            .transport()
            .kv_bulk_get(&namespace, &body.keys)
            .await
            .map_err(|error| req.err(V4Error::from(&error)))?
    };
    if entries.len() != body.keys.len() {
        return Err(req.err(V4Error::Internal));
    }
    let mut values = BTreeMap::new();
    for (key, entry) in body.keys.into_iter().zip(entries) {
        let value = match entry {
            None => Value::Null,
            Some(entry) => {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(&entry.value_base64)
                    .map_err(|_| req.err(V4Error::Internal))?;
                let parsed = match body.r#type {
                    BulkType::Text => String::from_utf8(raw).map(Value::String).ok(),
                    BulkType::Json => serde_json::from_slice(&raw).ok(),
                }
                .ok_or_else(|| req.err(V4Error::InvalidRequest))?;
                if body.with_metadata {
                    serde_json::json!({
                        "value": parsed,
                        "metadata": entry.metadata,
                        "expiration": entry.expiration,
                    })
                } else {
                    parsed
                }
            }
        };
        values.insert(key, value);
    }
    Ok(success_response(
        req.context(),
        serde_json::json!({ "values": values }),
    ))
}

pub(super) async fn delete(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, namespace_id)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let keys = json_body::<Vec<String>>(request, req.request_id()).await?;
    if keys.len() > MAX_BULK_KEYS
        || keys
            .iter()
            .any(|key| open_compute_storage::kv::validate_key(key).is_err())
    {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    let mut successful_key_count = 0_usize;
    let mut unsuccessful_keys = Vec::new();
    for chunk in keys.chunks(BULK_DELETE_CHUNK_KEYS) {
        let res = state
            .kv_api()
            .transport()
            .kv_bulk_delete(&namespace, chunk)
            .await
            .map_err(|error| req.err(V4Error::from(&error)))?;
        successful_key_count = successful_key_count.saturating_add(res.successful_key_count);
        unsuccessful_keys.extend(res.unsuccessful_keys);
    }
    Ok(success_response(
        req.context(),
        BulkMutationResult {
            successful_key_count,
            unsuccessful_keys,
        },
    ))
}

#[derive(Serialize)]
struct BulkMutationResult {
    successful_key_count: usize,
    unsuccessful_keys: Vec<String>,
}

#[cfg(test)]
#[path = "bulk_tests.rs"]
mod tests;
