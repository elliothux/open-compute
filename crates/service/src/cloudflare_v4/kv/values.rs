//! Official KV raw-value and metadata operations routed via `WorkerdTransport`.

use super::{MAX_VALUE_BODY, resolve_ready_namespace};
use crate::cloudflare_v4::extract::{ApiError, ProductWrite, Read, V4Account, V4AccountNoQuery};
use crate::cloudflare_v4::storage::now_ms;
use crate::cloudflare_v4::{V4Error, success_response};
use crate::http::{HttpState, REQUEST_ID_HEADER};
use crate::runtime_bridge::{KvAdminPutValueRequest, kv_admin_namespace_name};
use axum::body::to_bytes;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use open_compute_core::RequestId;
use open_compute_storage::kv::KV_MAX_METADATA_BYTES;
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) async fn get(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, namespace_id, key_name)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    if open_compute_storage::kv::validate_key(&key_name).is_err() {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    let entry = state
        .kv_api()
        .transport()
        .kv_get_value(&namespace, &key_name)
        .await
        .map_err(|error| req.err(V4Error::from(&error)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    let mut response = (StatusCode::OK, entry.value).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Some(expiration) = entry.expiration {
        let value = HeaderValue::from_str(&expiration.to_string())
            .map_err(|_| req.err(V4Error::Internal))?;
        response.headers_mut().insert("expiration", value);
    }
    attach_request_id(&mut response, req.request_id());
    Ok(response)
}

pub(super) async fn metadata(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((_, namespace_id, key_name)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    if open_compute_storage::kv::validate_key(&key_name).is_err() {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    let metadata = state
        .kv_api()
        .transport()
        .kv_get_metadata(&namespace, &key_name)
        .await
        .map_err(|error| req.err(V4Error::from(&error)))?
        .ok_or_else(|| req.err(V4Error::NotFound))?;
    Ok(success_response(req.context(), metadata))
}

#[derive(Default)]
struct ExpirationQuery {
    expiration: Option<u64>,
    expiration_ttl: Option<u64>,
}

pub(super) async fn put(
    State(state): State<HttpState>,
    req: V4Account<ProductWrite>,
    Path((_, namespace_id, key_name)): Path<(String, String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let context = req.context();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let query =
        expiration_query(req.into_query()).map_err(|error| ApiError::new(error, request_id))?;
    if open_compute_storage::kv::validate_key(&key_name).is_err() {
        return Err(ApiError::new(V4Error::InvalidRequest, request_id));
    }
    if query.expiration_ttl.is_none()
        && let Some(expiration) = query.expiration
    {
        let now_seconds = u64::try_from(now_ms() / 1000)
            .map_err(|_| ApiError::new(V4Error::Internal, request_id))?;
        let minimum_expiration = now_seconds
            .checked_add(60)
            .ok_or_else(|| ApiError::new(V4Error::Internal, request_id))?;
        if expiration < minimum_expiration {
            return Err(ApiError::new(V4Error::InvalidRequest, request_id));
        }
    }
    let record = resolve_ready_namespace(&state, account_id, &namespace_id, request_id)?;
    let mut content_types = request.headers().get_all(header::CONTENT_TYPE).iter();
    let content_type = match content_types.next() {
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| ApiError::new(V4Error::InvalidRequest, request_id))?
                .to_owned(),
        ),
        None => None,
    };
    if content_types.next().is_some() {
        return Err(ApiError::new(V4Error::InvalidRequest, request_id));
    }
    let multipart = match content_type.as_deref() {
        Some(value) if value.starts_with("multipart/form-data;") => true,
        Some(value) if value.starts_with("multipart/form-data") => {
            return Err(ApiError::new(V4Error::InvalidRequest, request_id));
        }
        _ => false,
    };
    let (value, metadata, _metadata_present) = if multipart {
        read_multipart(request)
            .await
            .map_err(|error| ApiError::new(error, request_id))?
    } else {
        let bytes = to_bytes(request.into_body(), MAX_VALUE_BODY)
            .await
            .map_err(|_| ApiError::new(V4Error::InvalidRequest, request_id))?;
        (bytes.to_vec(), None, false)
    };
    let metadata_json = match metadata.as_ref() {
        Some(value) if !value.is_null() => Some(
            open_compute_storage::kv::canonical_metadata(value)
                .map_err(|_| ApiError::new(V4Error::InvalidRequest, request_id))?,
        ),
        _ => None,
    };
    let namespace = kv_admin_namespace_name(account_id, record.resource.id);
    state
        .kv_api()
        .transport()
        .kv_put_value(KvAdminPutValueRequest {
            namespace,
            key: &key_name,
            value,
            expiration: query.expiration,
            expiration_ttl: query.expiration_ttl,
            metadata_json,
        })
        .await
        .map_err(|error| ApiError::new(V4Error::from(&error), request_id))?;
    Ok(success_response(context, ()))
}

pub(super) async fn delete(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((_, namespace_id, key_name)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    if open_compute_storage::kv::validate_key(&key_name).is_err() {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let record =
        resolve_ready_namespace(&state, req.account_id(), &namespace_id, req.request_id())?;
    let namespace = kv_admin_namespace_name(req.account_id(), record.resource.id);
    state
        .kv_api()
        .transport()
        .kv_delete_value(&namespace, &key_name)
        .await
        .map_err(|error| req.err(V4Error::from(&error)))?;
    Ok(success_response(req.context(), ()))
}

async fn read_multipart(request: Request) -> Result<(Vec<u8>, Option<Value>, bool), V4Error> {
    let mut multipart = Multipart::from_request(request, &())
        .await
        .map_err(|_| V4Error::InvalidRequest)?;
    let mut value = None;
    let mut metadata = None;
    let mut metadata_present = false;
    let mut direct_metadata = false;
    let mut metadata_bytes = 0_usize;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| V4Error::InvalidRequest)?
    {
        let name = field.name().map(str::to_owned);
        let content_type = field.content_type().map(str::to_owned);
        match name.as_deref() {
            Some("value") if value.is_none() => {
                let bytes = field.bytes().await.map_err(|_| V4Error::InvalidRequest)?;
                if bytes.len() > MAX_VALUE_BODY {
                    return Err(V4Error::Official(
                        crate::cloudflare_v4::wire::V4OfficialError::RequestTooLarge,
                    ));
                }
                value = Some(bytes.to_vec());
            }
            Some("metadata") if !metadata_present => {
                if !valid_metadata_content_type(content_type.as_deref(), true) {
                    return Err(V4Error::InvalidRequest);
                }
                let bytes = field.bytes().await.map_err(|_| V4Error::InvalidRequest)?;
                metadata_bytes = metadata_bytes
                    .checked_add(bytes.len())
                    .ok_or(V4Error::InvalidRequest)?;
                if metadata_bytes > KV_MAX_METADATA_BYTES {
                    return Err(V4Error::InvalidRequest);
                }
                metadata =
                    Some(serde_json::from_slice(&bytes).map_err(|_| V4Error::InvalidRequest)?);
                metadata_present = true;
                direct_metadata = true;
            }
            Some(name) if name.starts_with("metadata[") && !direct_metadata => {
                if !valid_metadata_content_type(content_type.as_deref(), false) {
                    return Err(V4Error::InvalidRequest);
                }
                let path = metadata_path(name)?;
                let bytes = field.bytes().await.map_err(|_| V4Error::InvalidRequest)?;
                metadata_bytes = metadata_bytes
                    .checked_add(bytes.len())
                    .ok_or(V4Error::InvalidRequest)?;
                if metadata_bytes > KV_MAX_METADATA_BYTES {
                    return Err(V4Error::InvalidRequest);
                }
                let text =
                    String::from_utf8(bytes.to_vec()).map_err(|_| V4Error::InvalidRequest)?;
                let metadata = metadata.get_or_insert(Value::Null);
                insert_metadata(metadata, &path, Value::String(text))?;
                metadata_present = true;
            }
            _ => return Err(V4Error::InvalidRequest),
        }
    }
    if let Some(metadata) = metadata.as_ref() {
        open_compute_storage::kv::canonical_metadata(metadata)
            .map_err(|_| V4Error::InvalidRequest)?;
    }
    Ok((
        value.ok_or(V4Error::InvalidRequest)?,
        metadata,
        metadata_present,
    ))
}

fn valid_metadata_content_type(content_type: Option<&str>, direct_json: bool) -> bool {
    match content_type {
        None => true,
        Some(value) => {
            let mut parts = value.split(';').map(str::trim);
            let media_type = parts.next();
            let charset_valid = parts.all(|part| part.eq_ignore_ascii_case("charset=utf-8"));
            charset_valid
                && (media_type == Some("text/plain")
                    || direct_json && media_type == Some("application/json"))
        }
    }
}

fn metadata_path(name: &str) -> Result<Vec<String>, V4Error> {
    let mut remainder = name
        .strip_prefix("metadata")
        .ok_or(V4Error::InvalidRequest)?;
    let mut path = Vec::new();
    while !remainder.is_empty() {
        let value = remainder
            .strip_prefix('[')
            .and_then(|value| value.split_once(']'))
            .ok_or(V4Error::InvalidRequest)?;
        if value.0.contains(['[', ']']) {
            return Err(V4Error::InvalidRequest);
        }
        path.push(value.0.to_owned());
        remainder = value.1;
    }
    if path.is_empty()
        || path
            .iter()
            .enumerate()
            .any(|(index, segment)| segment.is_empty() && index + 1 != path.len())
    {
        return Err(V4Error::InvalidRequest);
    }
    Ok(path)
}

fn insert_metadata(target: &mut Value, path: &[String], value: Value) -> Result<(), V4Error> {
    let (segment, rest) = path.split_first().ok_or(V4Error::InvalidRequest)?;
    if segment.is_empty() {
        if !rest.is_empty() {
            return Err(V4Error::InvalidRequest);
        }
        if target.is_null() {
            *target = Value::Array(Vec::new());
        }
        target
            .as_array_mut()
            .ok_or(V4Error::InvalidRequest)?
            .push(value);
        return Ok(());
    }
    if target.is_null() {
        *target = Value::Object(serde_json::Map::new());
    }
    let object = target.as_object_mut().ok_or(V4Error::InvalidRequest)?;
    if rest.is_empty() {
        if object.insert(segment.clone(), value).is_some() {
            return Err(V4Error::InvalidRequest);
        }
        return Ok(());
    }
    let child = object.entry(segment.clone()).or_insert(Value::Null);
    insert_metadata(child, rest, value)
}

fn expiration_query(mut values: BTreeMap<String, String>) -> Result<ExpirationQuery, V4Error> {
    let parse = |value: Option<String>| {
        value
            .map(|value| value.parse().map_err(|_| V4Error::InvalidRequest))
            .transpose()
    };
    let expiration = parse(values.remove("expiration"))?;
    let expiration_ttl = parse(values.remove("expiration_ttl"))?;
    if !values.is_empty() || expiration_ttl.is_some_and(|value| value < 60) {
        return Err(V4Error::InvalidRequest);
    }
    Ok(ExpirationQuery {
        expiration,
        expiration_ttl,
    })
}

fn attach_request_id(response: &mut Response, request_id: RequestId) {
    if let Ok(value) = HeaderValue::from_str(&request_id.to_string()) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
}

#[cfg(test)]
mod tests {
    use super::{insert_metadata, metadata_path};
    use serde_json::json;

    #[test]
    fn sdk_metadata_paths_reject_duplicates_and_hierarchy_conflicts() {
        let mut value = serde_json::Value::Null;
        insert_metadata(
            &mut value,
            &metadata_path("metadata[nested][key]").unwrap(),
            json!("v"),
        )
        .unwrap();
        assert_eq!(value, json!({"nested": {"key": "v"}}));
        assert!(
            insert_metadata(
                &mut value,
                &metadata_path("metadata[nested][key]").unwrap(),
                json!("other")
            )
            .is_err()
        );
        assert!(
            insert_metadata(
                &mut value,
                &metadata_path("metadata[nested][key][child]").unwrap(),
                json!("other")
            )
            .is_err()
        );
    }
}
