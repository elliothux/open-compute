//! Worker v4 domain adapter over the immutable Version/Deployment authority.

use super::model::{WorkerUploadBinding, WorkerUploadExport, WorkerUploadMetadata};
#[cfg(test)]
use super::multipart::ParsedWorkerUpload;
use super::multipart::{ReadyWorkerUpload, UploadedBundle};
use crate::cloudflare_v4::V4ResourceKind;
use crate::cloudflare_v4::accounts::V4InstanceContext;
use crate::workers_http::WorkerApiState;
use open_compute_core::{
    BindingKind, CanonicalBindingConfig, CanonicalPermissions, ErrorCode, InstanceId,
    PlatformError, RequestId, ResourceId, ResourceState, SecretString, WorkerId,
};
use open_compute_storage::ai_search::AiSearchCatalog;
use open_compute_storage::catalog_page::{CatalogDirection, CatalogSort};
use open_compute_storage::durable_objects::DurableObjectRepository;
use open_compute_storage::queues::QueueRepository;
use open_compute_storage::resources::ResourceRepository;
use open_compute_storage::runtime_features::BuiltinBindingKind;
use open_compute_storage::services::ServiceTarget;
use open_compute_storage::worker_repository::{
    DeploymentSource, EffectiveResourceLimits, VersionSnapshot, WorkerRecord, WorkerRepository,
};
use open_compute_storage::workflows::{WorkflowDefinitionReservation, WorkflowRepository};
use open_compute_workers::{
    CreateVersionOutcome, CreateVersionRequest, ModuleBindingKind, RuntimeValidator,
    ServiceDescriptor, VersionBindingInput, VersionBundle, VersionCachePolicyInput, VersionContent,
    VersionController, VersionModuleBindingInput, VersionRuntimeFeatures, VersionServiceInput,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(super) use super::authority::resolve_instance;
pub(crate) use super::authority::{ensure_worker, worker_by_name};
pub(super) use super::cloning::{CloneVersionOptions, clone_version};
use super::errors::{invalid, invariant};

pub(crate) async fn create_from_upload(
    api: &WorkerApiState,
    account_authority: &V4InstanceContext,
    instance_id: InstanceId,
    worker: &WorkerRecord,
    upload: impl Into<ReadyWorkerUpload>,
    strict_inheritance: bool,
    deployment_source: Option<DeploymentSource>,
    observability: Option<open_compute_storage::worker_repository::WorkerObservabilityPatch>,
    request_id: RequestId,
    now_ms: i64,
) -> Result<CreateVersionOutcome, PlatformError> {
    let upload = upload.into();
    super::do_lifecycle::validate_containers(&upload.metadata)?;
    if !upload.metadata.containers.is_empty() {
        api.require_containers().await?;
    }
    let migration = super::do_lifecycle::prepare(
        api,
        instance_id,
        worker.id,
        &upload.metadata,
        upload.bundle.as_ref().map(UploadedBundle::sha256),
        now_ms,
    )?;
    let result = create_from_prepared_upload(
        api,
        account_authority,
        instance_id,
        worker,
        upload,
        strict_inheritance,
        deployment_source,
        observability,
        request_id,
        now_ms,
        migration.as_ref(),
    )
    .await;
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            if let Some(migration) = &migration {
                migration.rollback(api, worker.id, now_ms)?;
            }
            Err(error)
        }
    }
}

async fn create_from_prepared_upload(
    api: &WorkerApiState,
    account_authority: &V4InstanceContext,
    instance_id: InstanceId,
    worker: &WorkerRecord,
    upload: ReadyWorkerUpload,
    strict_inheritance: bool,
    deployment_source: Option<DeploymentSource>,
    observability: Option<open_compute_storage::worker_repository::WorkerObservabilityPatch>,
    request_id: RequestId,
    now_ms: i64,
    migration: Option<&super::do_lifecycle::PreparedDoMigration>,
) -> Result<CreateVersionOutcome, PlatformError> {
    let mut input = UploadInput::new(upload.metadata)?;
    let previous = worker
        .active_version_id
        .map(|version| {
            WorkerRepository::new(api.storage.db()).version_snapshot(
                instance_id,
                worker.id,
                version,
                false,
            )
        })
        .transpose()?;
    input.apply_containers(
        api,
        instance_id,
        worker.id,
        migration.map(super::do_lifecycle::PreparedDoMigration::tag),
    )?;
    input.apply_inheritance(api, previous.as_ref(), strict_inheritance)?;
    let reservation_owner = request_id.to_string();
    if let Err(error) = input.apply_explicit_bindings(
        api,
        account_authority,
        instance_id,
        worker.id,
        &worker.name,
        migration.map(super::do_lifecycle::PreparedDoMigration::tag),
        false,
        true,
        Some(&reservation_owner),
        now_ms,
    ) {
        input.release_workflow_reservations(api, instance_id, now_ms)?;
        return Err(error);
    }
    let (content, asset_session) = match input
        .content(
            api,
            instance_id,
            &worker.name,
            upload.bundle.map(UploadedBundle::into_version_bundle),
            Some(&reservation_owner),
            now_ms,
        )
        .await
    {
        Ok(value) => value,
        Err(error) => {
            input.release_workflow_reservations(api, instance_id, now_ms)?;
            return Err(error);
        }
    };
    let idempotency_key = match &asset_session {
        Some(reservation) => format!(
            "v4-assets/{}",
            reservation.operation_id.as_deref().ok_or_else(invariant)?
        ),
        None => format!("v4/{request_id}"),
    };
    let validator: Arc<dyn RuntimeValidator> = Arc::new(api.transport.clone());
    let mut controller = VersionController::new(
        &api.storage,
        api.artifacts.clone(),
        validator,
        api.bundle_limits,
    )
    .with_queue_consumer_limit(api.max_queue_consumer_concurrency);
    if let Some(migration) = migration {
        controller = controller.with_durable_object_migration(migration.plan().clone());
    }
    let workflow_reservations = std::mem::take(&mut input.workflow_reservations);
    controller = controller.with_workflow_reservations(workflow_reservations.clone());
    let manifest_assets = match &content {
        VersionContent::AssetsOnly { assets } => Some(&assets.manifest),
        VersionContent::Worker {
            assets: Some(assets),
            ..
        } => Some(&assets.manifest),
        VersionContent::Worker { assets: None, .. } => None,
    };
    if let Some(manifest) = manifest_assets
        && let Err(error) = crate::workerd_assets::materialize_manifest_assets(
            api.storage.data_dir().root(),
            &api.artifacts,
            None,
            manifest,
        )
        .await
    {
        if let Some(session) = asset_session {
            let _ = super::assets::release_assets(api, &session, now_ms);
        }
        let _ = release_workflow_reservations(api, instance_id, &workflow_reservations, now_ms);
        return Err(error);
    }
    let outcome = controller
        .create_version(CreateVersionRequest {
            instance_id,
            worker_id: worker.id,
            idempotency_key,
            content,
            vars: input.vars,
            secrets: input.secrets,
            bindings: input.bindings,
            services: input.services,
            runtime_features: input.runtime_features,
            queue_consumers: Vec::new(),
            crons: input.crons,
            deployment_source,
            observability,
            request_id,
            now_ms,
        })
        .await;
    match outcome {
        Ok(outcome) => {
            if let Some(session) = asset_session {
                super::assets::consume_assets(api, &session, now_ms)?;
            }
            Ok(outcome)
        }
        Err(error) => {
            if let Some(session) = asset_session
                && error.code() != ErrorCode::IdempotencyConflict
            {
                super::assets::release_assets(api, &session, now_ms)?;
            }
            release_workflow_reservations(api, instance_id, &workflow_reservations, now_ms)?;
            Err(error)
        }
    }
}

pub(super) async fn validate_new_upload(
    api: &WorkerApiState,
    account_authority: &V4InstanceContext,
    instance_id: InstanceId,
    script_name: &str,
    upload: &ReadyWorkerUpload,
    strict_inheritance: bool,
    now_ms: i64,
) -> Result<(), PlatformError> {
    super::do_lifecycle::validate_containers(&upload.metadata)?;
    if !upload.metadata.containers.is_empty() {
        api.require_containers().await?;
    }
    let mut input = UploadInput::new(upload.metadata.clone())?;
    input.apply_inheritance(api, None, strict_inheritance)?;
    input.apply_explicit_bindings(
        api,
        account_authority,
        instance_id,
        WorkerId::generate(),
        script_name,
        None,
        true,
        false,
        None,
        now_ms,
    )?;
    input
        .content(
            api,
            instance_id,
            script_name,
            upload
                .bundle
                .clone()
                .map(UploadedBundle::into_version_bundle),
            None,
            now_ms,
        )
        .await?;
    Ok(())
}

mod upload;

pub(super) use upload::UploadInput;

pub(super) fn release_workflow_reservations(
    api: &WorkerApiState,
    account: InstanceId,
    reservations: &[WorkflowDefinitionReservation],
    now_ms: i64,
) -> Result<(), PlatformError> {
    let repository = WorkflowRepository::new(api.storage.db());
    for reservation in reservations {
        repository.release_definition_reservation(account, reservation, now_ms)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "domain_tests.rs"]
mod tests;
