//! Cloudflare Worker binding response projection from immutable Version snapshots.

use crate::cloudflare_v4::V4ResourceKind;
use crate::cloudflare_v4::accounts::V4InstanceContext;
use crate::workers_http::WorkerApiState;
use open_compute_core::{BindingKind, ErrorCode, PlatformError};
use open_compute_storage::ai_search::AiSearchCatalog;
use open_compute_storage::durable_objects::DurableObjectRepository;
use open_compute_storage::queues::QueueRepository;
use open_compute_storage::resources::ResourceRepository;
use open_compute_storage::runtime_features::BuiltinBindingKind;
use open_compute_storage::worker_repository::{VersionSnapshot, WorkerRepository};
use open_compute_storage::workflows::WorkflowRepository;
use open_compute_workers::ServiceDescriptor;

pub(super) fn public_bindings(
    api: &WorkerApiState,
    authority: &V4InstanceContext,
    snapshot: &VersionSnapshot,
) -> Result<Vec<serde_json::Value>, PlatformError> {
    let mut values = Vec::new();
    for (name, bytes) in &snapshot.vars {
        let value = serde_json::from_slice::<serde_json::Value>(bytes).map_err(|_| invariant())?;
        if let Some(text) = value.as_str() {
            values.push(serde_json::json!({"name": name, "type": "plain_text", "text": text}));
        } else {
            values.push(serde_json::json!({"name": name, "type": "json", "json": value}));
        }
    }
    values.extend(
        snapshot
            .secrets
            .keys()
            .map(|name| serde_json::json!({"name": name, "type": "secret_text"})),
    );
    let resources = ResourceRepository::new(api.storage.db());
    let worker_repo = WorkerRepository::new(api.storage.db());
    for binding in &snapshot.bindings {
        let resource = resources.get(snapshot.instance_id, binding.resource_id)?;
        let value = match binding.kind {
            BindingKind::KvNamespace => serde_json::json!({
                "name": binding.name,
                "type": "kv_namespace",
                "namespace_id": authority.public_resource_id(V4ResourceKind::KvNamespace, resource.id),
            }),
            BindingKind::D1Database => serde_json::json!({
                "name": binding.name,
                "type": "d1",
                "database_id": authority.public_resource_id(V4ResourceKind::D1Database, resource.id),
            }),
            BindingKind::DoNamespace => {
                let namespace = DurableObjectRepository::new(&api.storage)
                    .get_namespace(snapshot.instance_id, resource.id)?;
                let mut value = serde_json::json!({
                    "name": binding.name,
                    "type": "durable_object_namespace",
                    "class_name": namespace.class_name,
                    "namespace_id": authority.public_resource_id(V4ResourceKind::DurableObjectNamespace, resource.id),
                });
                if namespace.owner_worker_id != snapshot.worker.id {
                    let owner =
                        worker_repo.get_worker(snapshot.instance_id, namespace.owner_worker_id)?;
                    value.as_object_mut().ok_or_else(invariant)?.insert(
                        "script_name".to_owned(),
                        serde_json::Value::String(owner.name),
                    );
                }
                value
            }
            BindingKind::R2Bucket => {
                named_binding(&binding.name, "r2_bucket", "bucket_name", &resource.name)
            }
            BindingKind::VectorizeIndex => {
                named_binding(&binding.name, "vectorize", "index_name", &resource.name)
            }
            BindingKind::AiSearchNamespace => named_binding(
                &binding.name,
                "ai_search_namespace",
                "namespace",
                &resource.name,
            ),
            BindingKind::AiSearchInstance => {
                let catalog = AiSearchCatalog::new(api.storage.db());
                let instance = catalog.get_instance(snapshot.instance_id, resource.id)?;
                let namespace =
                    catalog.get_namespace(snapshot.instance_id, instance.namespace_resource_id)?;
                serde_json::json!({
                    "name": binding.name,
                    "type": "ai_search",
                    "instance_name": instance.instance_key,
                    "namespace": namespace.resource.name,
                })
            }
            BindingKind::ArtifactsNamespace
            | BindingKind::QueueProducer
            | BindingKind::Workflow => return Err(invariant()),
        };
        values.push(value);
    }
    let artifacts = open_compute_storage::cloudflare_artifacts::CloudflareArtifactsRepository::new(
        api.storage.db(),
    );
    for binding in artifacts.version_bindings(snapshot.version.id)? {
        let namespace = artifacts.namespace(snapshot.instance_id, binding.namespace_id)?;
        values.push(serde_json::json!({
            "name": binding.name,
            "type": "artifacts",
            "namespace": namespace.name,
        }));
    }
    let queues = QueueRepository::new(api.storage.db());
    for binding in &snapshot.queue_bindings {
        let queue = queues.get(snapshot.instance_id, binding.queue_id)?;
        values.push(serde_json::json!({
            "name": binding.name,
            "type": "queue",
            "queue_name": queue.name,
        }));
    }
    let workflows = WorkflowRepository::new(api.storage.db());
    for binding in &snapshot.workflow_bindings {
        let definition =
            workflows.definition(snapshot.instance_id, binding.descriptor.definition_id)?;
        let mut value = serde_json::json!({
            "name": binding.descriptor.name,
            "type": "workflow",
            "workflow_name": definition.name,
            "class_name": binding.descriptor.class_name,
        });
        if let Some(current_version_id) = definition.current_version_id {
            let current = workflows.version(snapshot.instance_id, current_version_id)?;
            if current.target.worker_id != snapshot.worker.id {
                let owner =
                    worker_repo.get_worker(snapshot.instance_id, current.target.worker_id)?;
                value.as_object_mut().ok_or_else(invariant)?.insert(
                    "script_name".to_owned(),
                    serde_json::Value::String(owner.name),
                );
            }
        }
        values.push(value);
    }
    let workers = worker_repo.list_workers(snapshot.instance_id)?;
    for binding in &snapshot.services {
        let props = binding
            .props_json
            .as_deref()
            .map(serde_json::from_slice::<serde_json::Value>)
            .transpose()
            .map_err(|_| invariant())?;
        let descriptor = ServiceDescriptor::new(
            binding.binding_name.clone(),
            binding.target.clone(),
            binding.entrypoint.clone(),
            props,
        )
        .map_err(|_| invariant())?;
        let canonical_props = descriptor
            .props
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| invariant())?;
        if canonical_props != binding.props_json
            || descriptor.sha256().map_err(|_| invariant())? != binding.descriptor_sha256
        {
            return Err(invariant());
        }
        let service = match &binding.target {
            open_compute_storage::services::ServiceTarget::Worker { worker_id } => workers
                .iter()
                .find(|worker| worker.id == *worker_id)
                .map(|worker| worker.name.as_str())
                .ok_or_else(invariant)?,
            open_compute_storage::services::ServiceTarget::Extension { name, .. } => name,
        };
        let mut value = serde_json::json!({
            "name": binding.binding_name,
            "type": "service",
            "service": service,
            "entrypoint": binding.entrypoint,
        });
        if let Some(props) = descriptor.props {
            value
                .as_object_mut()
                .ok_or_else(invariant)?
                .insert("props".to_owned(), props);
        }
        values.push(value);
    }
    values.extend(snapshot.builtin_bindings.iter().map(|binding| {
        let kind = match binding.kind {
            BuiltinBindingKind::WorkerLoader => "worker_loader",
            BuiltinBindingKind::Ai => "ai",
            BuiltinBindingKind::Images => "images",
            BuiltinBindingKind::Browser => "browser",
            BuiltinBindingKind::VersionMetadata => "version_metadata",
            BuiltinBindingKind::WasmModule => "wasm_module",
            BuiltinBindingKind::TextBlob => "text_blob",
            BuiltinBindingKind::DataBlob => "data_blob",
        };
        serde_json::json!({"name": binding.name, "type": kind})
    }));
    Ok(values)
}

pub(super) fn wrangler_kind(kind: BindingKind) -> &'static str {
    match kind {
        BindingKind::KvNamespace => "kv_namespace",
        BindingKind::R2Bucket => "r2_bucket",
        BindingKind::D1Database => "d1",
        BindingKind::DoNamespace => "durable_object_namespace",
        BindingKind::VectorizeIndex => "vectorize",
        BindingKind::AiSearchNamespace => "ai_search_namespace",
        BindingKind::AiSearchInstance => "ai_search",
        BindingKind::ArtifactsNamespace => "artifacts",
        BindingKind::QueueProducer => "queue",
        BindingKind::Workflow => "workflow",
    }
}

fn named_binding(name: &str, kind: &str, identifier: &str, value: &str) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "name".to_owned(),
        serde_json::Value::String(name.to_owned()),
    );
    object.insert(
        "type".to_owned(),
        serde_json::Value::String(kind.to_owned()),
    );
    object.insert(
        identifier.to_owned(),
        serde_json::Value::String(value.to_owned()),
    );
    serde_json::Value::Object(object)
}

fn invariant() -> PlatformError {
    PlatformError::new(
        ErrorCode::VersionInvariantViolation,
        "persisted Version authority is inconsistent",
    )
}

#[cfg(test)]
#[path = "projection_tests.rs"]
mod tests;

/// Project persisted declarations used by the official cf durable-object scheduler.
pub(super) fn public_containers(
    api: &WorkerApiState,
    snapshot: &VersionSnapshot,
) -> Result<Vec<serde_json::Value>, PlatformError> {
    let declarations = open_compute_storage::containers::ContainerAuthority::new(api.storage.db())
        .version_declarations(snapshot.instance_id, snapshot.version.id)?;
    let namespaces = DurableObjectRepository::new(&api.storage);
    declarations.into_iter().map(|declaration| {
        let namespace = namespaces.get_namespace(snapshot.instance_id, declaration.namespace_resource_id)?;
        Ok(serde_json::json!({"name":declaration.application_name,"class_name":namespace.class_name,"images":declaration.images}))
    }).collect()
}
