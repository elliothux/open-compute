//! Vectorize index catalog and lifecycle routes.

use super::{ready_index, valid_index_name};
use crate::cloudflare_v4::extract::{ApiError, ProductWrite, Read, V4AccountNoQuery, json_body};
use crate::cloudflare_v4::storage::{iso_timestamp, now_ms};
use crate::cloudflare_v4::{V4Error, success_response};
use crate::http::HttpState;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use open_compute_core::BindingKind;
use open_compute_storage::vectorize::{
    VECTORIZE_SCHEMA_VERSION, VectorizeIndexRecord, VectorizeIndexRepository,
};
use open_compute_workers::{ResourceController, VectorizeIndexSpec, VectorizeResourceDriver};
use serde::{Deserialize, Serialize};

const DEFAULT_VECTOR_QUOTA: u64 = 100_000;
const DEFAULT_VECTOR_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIndex {
    name: String,
    config: IndexConfig,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IndexConfig {
    Dimensions { dimensions: u32, metric: String },
    Preset { preset: String },
}

#[derive(Serialize)]
struct Index<'a> {
    name: &'a str,
    config: DimensionConfig<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    created_on: String,
    modified_on: String,
}

#[derive(Serialize)]
struct DimensionConfig<'a> {
    dimensions: u32,
    metric: &'a str,
}

pub(super) async fn create(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    request: Request,
) -> Result<Response, ApiError> {
    let body = json_body::<CreateIndex>(request, req.request_id()).await?;
    if !valid_index_name(&body.name) {
        return Err(req.err(V4Error::InvalidRequest));
    }
    let (dimensions, metric) = resolve_config(body.config).map_err(|error| req.err(error))?;
    let api = state.search_api().clone();
    let account_id = req.account_id();
    let request_id = req.request_id();
    let record = tokio::task::spawn_blocking(move || {
        let driver = VectorizeResourceDriver::new(
            api.storage(),
            VectorizeIndexSpec {
                dimensions,
                metric,
                quota_vectors: DEFAULT_VECTOR_QUOTA,
                quota_bytes: DEFAULT_VECTOR_BYTES,
            },
            api.busy_timeout_ms(),
        )
        .with_description(body.description);
        let created = ResourceController::new(api.storage(), api.pins().clone(), driver)
            .create_direct(
                account_id,
                BindingKind::VectorizeIndex,
                &body.name,
                VECTORIZE_SCHEMA_VERSION,
                request_id,
                now_ms(),
            )
            .map_err(|error| V4Error::from(&error))?;
        VectorizeIndexRepository::new(api.storage().db())
            .get(account_id, created.resource_id)
            .map_err(|error| V4Error::from(&error))
    })
    .await
    .map_err(|_| req.err(V4Error::Internal))?
    .map_err(|error| req.err(error))?;
    response(req.context(), &record)
}

pub(super) async fn list(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
) -> Result<Response, ApiError> {
    let records = VectorizeIndexRepository::new(state.search_api().storage().db())
        .list(req.account_id())
        .map_err(|error| req.platform_err(&error))?;
    let indexes = records
        .iter()
        .filter(|record| record.resource.state == open_compute_core::ResourceState::Ready)
        .map(value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| req.err(error))?;
    Ok(success_response(req.context(), indexes))
}

pub(super) async fn get(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<Read>,
    Path((account_id, index_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (_, _, record) =
        ready_index(&state, &account_id, &index_name).map_err(|error| req.err(error))?;
    response(req.context(), &record)
}

pub(super) async fn delete(
    State(state): State<HttpState>,
    req: V4AccountNoQuery<ProductWrite>,
    Path((account_id, index_name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (_, api, record) =
        ready_index(&state, &account_id, &index_name).map_err(|error| req.err(error))?;
    let now = now_ms();
    ResourceController::new(
        api.storage(),
        api.pins().clone(),
        VectorizeResourceDriver::recovery(api.storage(), api.busy_timeout_ms()),
    )
    .delete(
        record.resource.instance_id,
        record.resource.id,
        req.request_id(),
        now,
        api.delete_drain_timeout(),
    )
    .await
    .map_err(|error| req.platform_err(&error))?;
    Ok(success_response(req.context(), Option::<()>::None))
}

fn response(
    context: crate::cloudflare_v4::V4RequestContext,
    record: &VectorizeIndexRecord,
) -> Result<Response, ApiError> {
    let value = value(record).map_err(|error| ApiError::new(error, context.request_id()))?;
    Ok(success_response(context, value))
}

fn value(record: &VectorizeIndexRecord) -> Result<Index<'_>, V4Error> {
    let timestamp = iso_timestamp(record.resource.created_at_ms)?;
    Ok(Index {
        name: &record.resource.name,
        config: DimensionConfig {
            dimensions: record.dimensions,
            metric: &record.metric,
        },
        description: record.description.as_deref(),
        created_on: timestamp.clone(),
        modified_on: timestamp,
    })
}

fn resolve_config(config: IndexConfig) -> Result<(u32, String), V4Error> {
    let (dimensions, metric) = match config {
        IndexConfig::Dimensions { dimensions, metric } => (dimensions, metric),
        IndexConfig::Preset { preset } => (
            match preset.as_str() {
                "@cf/baai/bge-small-en-v1.5" => 384,
                "@cf/baai/bge-base-en-v1.5" | "cohere/embed-multilingual-v2.0" => 768,
                "@cf/baai/bge-large-en-v1.5" => 1024,
                "openai/text-embedding-ada-002" => 1536,
                _ => return Err(V4Error::InvalidRequest),
            },
            "cosine".to_owned(),
        ),
    };
    if !(1..=1536).contains(&dimensions)
        || !matches!(metric.as_str(), "cosine" | "euclidean" | "dot-product")
    {
        return Err(V4Error::InvalidRequest);
    }
    Ok((dimensions, metric))
}
