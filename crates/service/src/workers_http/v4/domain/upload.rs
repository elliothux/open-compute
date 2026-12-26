use super::*;
use serde_json::Value;

mod containers;

pub(in crate::workers_http::v4) struct UploadInput {
    metadata: WorkerUploadMetadata,
    pub(in crate::workers_http::v4) vars: BTreeMap<String, Value>,
    pub(in crate::workers_http::v4) secrets: BTreeMap<String, SecretString>,
    pub(in crate::workers_http::v4) bindings: BTreeMap<String, VersionBindingInput>,
    pub(in crate::workers_http::v4) services: BTreeMap<String, VersionServiceInput>,
    pub(in crate::workers_http::v4) runtime_features: VersionRuntimeFeatures,
    pub(in crate::workers_http::v4) crons: Vec<String>,
    pub(in crate::workers_http::v4) workflow_reservations: Vec<WorkflowDefinitionReservation>,
}

impl UploadInput {
    pub(in crate::workers_http::v4) fn new(
        metadata: WorkerUploadMetadata,
    ) -> Result<Self, PlatformError> {
        let limits = metadata.limits;
        let limits = EffectiveResourceLimits::materialize(
            limits.and_then(|value| value.cpu_ms),
            limits.and_then(|value| value.sub_requests),
        )?;
        Ok(Self::with_limits(metadata, limits))
    }

    pub(in crate::workers_http::v4) fn with_limits(
        metadata: WorkerUploadMetadata,
        limits: EffectiveResourceLimits,
    ) -> Self {
        let mut runtime_features = VersionRuntimeFeatures {
            compatibility_date: metadata.compatibility_date.clone(),
            compatibility_flags: metadata.compatibility_flags.clone(),
            limits,
            annotations: metadata.annotations.clone(),
            ..VersionRuntimeFeatures::default()
        };
        runtime_features
            .annotations
            .insert("workers/triggered_by".to_owned(), "upload".to_owned());
        if let Some(cache) = &metadata.cache_options {
            runtime_features.cache.default.enabled = cache.enabled;
            runtime_features.cache.default.cross_version_cache = cache.cross_version_cache;
        }
        if let Some(exports) = &metadata.exports {
            for (name, export) in exports {
                if let WorkerUploadExport::Worker { cache } = export {
                    let policy = VersionCachePolicyInput {
                        enabled: cache.as_ref().is_some_and(|value| value.enabled),
                        cross_version_cache: false,
                    };
                    if name == "default" {
                        runtime_features.cache.default = policy;
                    } else {
                        runtime_features
                            .cache
                            .entrypoints
                            .insert(name.clone(), policy);
                    }
                }
            }
        }
        Self {
            runtime_features,
            metadata,
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            bindings: BTreeMap::new(),
            services: BTreeMap::new(),
            crons: Vec::new(),
            workflow_reservations: Vec::new(),
        }
    }

    pub(in crate::workers_http::v4) fn apply_inheritance(
        &mut self,
        api: &WorkerApiState,
        previous: Option<&VersionSnapshot>,
        strict: bool,
    ) -> Result<(), PlatformError> {
        let explicit_inheritance = self
            .metadata
            .bindings
            .iter()
            .any(|binding| matches!(binding, WorkerUploadBinding::Inherit { .. }));
        if (!self.metadata.keep_bindings.is_empty() || explicit_inheritance) && !strict {
            return Err(invalid(
                "binding inheritance requires bindings_inherit=strict",
            ));
        }
        let requested = self
            .metadata
            .keep_bindings
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if requested.is_empty() && !explicit_inheritance {
            return Ok(());
        }
        let Some(previous) = previous else {
            if explicit_inheritance {
                return Err(invalid("binding inheritance has no prior Version"));
            }
            // The client supplies keep_bindings for explicitly uploaded
            // secrets even on the first deploy. There is nothing to inherit.
            return Ok(());
        };
        let explicit_names = self
            .metadata
            .bindings
            .iter()
            .filter(|binding| !matches!(binding, WorkerUploadBinding::Inherit { .. }))
            .map(WorkerUploadBinding::name)
            .collect::<BTreeSet<_>>();
        let inherited_names = self
            .metadata
            .bindings
            .iter()
            .filter_map(|binding| match binding {
                WorkerUploadBinding::Inherit { name } => Some(name.as_str()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let inherit_name = |name: &str, kind: &str| {
            !explicit_names.contains(name)
                && (requested.contains(kind) || inherited_names.contains(name))
        };
        for (name, bytes) in &previous.vars {
            let value: Value = serde_json::from_slice(bytes).map_err(|_| invariant())?;
            let kind = if value.is_string() {
                "plain_text"
            } else {
                "json"
            };
            if inherit_name(name, kind) {
                self.vars.insert(name.clone(), value);
            }
        }
        for secret in previous.secrets.values() {
            if inherit_name(&secret.name, "secret_text") {
                let plaintext = api.storage.crypto().decrypt(
                    &secret.envelope,
                    previous.instance_id,
                    previous.worker.id,
                    previous.version.id,
                    &secret.name,
                    &secret.revision_id,
                )?;
                let text = std::str::from_utf8(plaintext.expose()).map_err(|_| invariant())?;
                self.secrets
                    .insert(secret.name.clone(), SecretString::new(text));
            }
        }
        for binding in &previous.bindings {
            let kind = super::super::projection::wrangler_kind(binding.kind);
            if inherit_name(&binding.name, kind) {
                self.bindings.insert(
                    binding.name.clone(),
                    VersionBindingInput {
                        kind: binding.kind,
                        id: binding.resource_id,
                        permissions: binding.permissions,
                        config: binding.config.clone(),
                    },
                );
            }
        }
        for binding in &previous.queue_bindings {
            if inherit_name(&binding.name, "queue") {
                self.bindings.insert(
                    binding.name.clone(),
                    VersionBindingInput {
                        kind: BindingKind::QueueProducer,
                        id: ResourceId::from_uuid(binding.queue_id.as_uuid())
                            .map_err(|_| invariant())?,
                        permissions: CanonicalPermissions::default(),
                        config: CanonicalBindingConfig::default(),
                    },
                );
            }
        }
        for binding in &previous.workflow_bindings {
            if inherit_name(&binding.descriptor.name, "workflow") {
                self.bindings.insert(
                    binding.descriptor.name.clone(),
                    VersionBindingInput {
                        kind: BindingKind::Workflow,
                        id: ResourceId::from_uuid(binding.descriptor.definition_id.as_uuid())
                            .map_err(|_| invariant())?,
                        permissions: CanonicalPermissions::default(),
                        config: CanonicalBindingConfig {
                            workflow_class_name: Some(binding.descriptor.class_name.clone()),
                            workflow_reservation_fence: None,
                            workflow_schedules: binding.descriptor.schedules.clone(),
                        },
                    },
                );
            }
        }
        for service in &previous.services {
            if inherit_name(&service.binding_name, "service") {
                let props = service
                    .props_json
                    .as_deref()
                    .map(serde_json::from_slice)
                    .transpose()
                    .map_err(|_| invariant())?;
                let descriptor = ServiceDescriptor::new(
                    service.binding_name.clone(),
                    service.target.clone(),
                    service.entrypoint.clone(),
                    props,
                )
                .map_err(|_| invariant())?;
                let canonical_props = descriptor
                    .props
                    .as_ref()
                    .map(serde_json::to_vec)
                    .transpose()
                    .map_err(|_| invariant())?;
                if canonical_props != service.props_json
                    || descriptor.sha256().map_err(|_| invariant())? != service.descriptor_sha256
                {
                    return Err(invariant());
                }
                self.services.insert(
                    service.binding_name.clone(),
                    VersionServiceInput {
                        target: service.target.clone(),
                        entrypoint: service.entrypoint.clone(),
                        props: descriptor.props,
                    },
                );
            }
        }
        for binding in &previous.builtin_bindings {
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
            if !inherit_name(&binding.name, kind) {
                continue;
            }
            match binding.kind {
                BuiltinBindingKind::WorkerLoader => {
                    self.runtime_features
                        .worker_loaders
                        .push(binding.name.clone());
                }
                BuiltinBindingKind::Ai => {
                    self.runtime_features.ai = Some(open_compute_workers::VersionAiInput {
                        binding: binding.name.clone(),
                    });
                }
                BuiltinBindingKind::Images => {
                    self.runtime_features.images = Some(open_compute_workers::VersionImagesInput {
                        binding: binding.name.clone(),
                    });
                }
                BuiltinBindingKind::Browser => {
                    api.require_browser()?;
                    self.runtime_features.browsers.push(binding.name.clone());
                }
                BuiltinBindingKind::VersionMetadata => {
                    self.runtime_features.version_metadata =
                        Some(open_compute_workers::VersionVersionMetadataInput {
                            binding: binding.name.clone(),
                            tag: binding.tag.clone(),
                        });
                }
                BuiltinBindingKind::WasmModule
                | BuiltinBindingKind::TextBlob
                | BuiltinBindingKind::DataBlob => {
                    let module = binding.tag.clone().ok_or_else(invariant)?;
                    let kind = match binding.kind {
                        BuiltinBindingKind::WasmModule => ModuleBindingKind::WasmModule,
                        BuiltinBindingKind::TextBlob => ModuleBindingKind::TextBlob,
                        BuiltinBindingKind::DataBlob => ModuleBindingKind::DataBlob,
                        _ => return Err(invariant()),
                    };
                    self.runtime_features.module_bindings.insert(
                        binding.name.clone(),
                        VersionModuleBindingInput { module, kind },
                    );
                }
            }
        }
        for name in inherited_names {
            let found = self
                .runtime_features
                .browsers
                .iter()
                .any(|binding| binding == name)
                || self.vars.contains_key(name)
                || self.secrets.contains_key(name)
                || self.bindings.contains_key(name)
                || self.services.contains_key(name)
                || self.runtime_features.module_bindings.contains_key(name)
                || self
                    .runtime_features
                    .worker_loaders
                    .iter()
                    .any(|binding| binding == name)
                || self
                    .runtime_features
                    .ai
                    .as_ref()
                    .is_some_and(|value| value.binding == name)
                || self
                    .runtime_features
                    .images
                    .as_ref()
                    .is_some_and(|value| value.binding == name)
                || self
                    .runtime_features
                    .version_metadata
                    .as_ref()
                    .is_some_and(|value| value.binding == name);
            if !found {
                return Err(invalid(
                    "inherited binding was not found in the prior Version",
                ));
            }
        }
        Ok(())
    }

    pub(in crate::workers_http::v4) fn apply_explicit_bindings(
        &mut self,
        api: &WorkerApiState,
        account_authority: &V4InstanceContext,
        account: InstanceId,
        worker: WorkerId,
        owner_script: &str,
        migration_tag: Option<&str>,
        allow_declared_do: bool,
        reserve_workflows: bool,
        reservation_owner: Option<&str>,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let bindings = self.metadata.bindings.clone();
        for binding in &bindings {
            let name = binding.name().to_owned();
            match binding {
                WorkerUploadBinding::PlainText { text, .. } => {
                    self.vars.insert(name, Value::String(text.clone()));
                }
                WorkerUploadBinding::Json { json, .. } => {
                    self.vars.insert(name, json.clone());
                }
                WorkerUploadBinding::SecretText { text, .. } => {
                    self.secrets.insert(name, text.clone());
                }
                WorkerUploadBinding::KvNamespace { namespace_id, .. } => self.resource(
                    api,
                    account_authority,
                    account,
                    name,
                    BindingKind::KvNamespace,
                    namespace_id.as_str(),
                )?,
                WorkerUploadBinding::R2Bucket { bucket_name, .. } => self.resource(
                    api,
                    account_authority,
                    account,
                    name,
                    BindingKind::R2Bucket,
                    bucket_name.as_str(),
                )?,
                WorkerUploadBinding::D1 { database_id, .. } => self.resource(
                    api,
                    account_authority,
                    account,
                    name,
                    BindingKind::D1Database,
                    database_id.as_str(),
                )?,
                WorkerUploadBinding::Vectorize { index_name, .. } => self.resource(
                    api,
                    account_authority,
                    account,
                    name,
                    BindingKind::VectorizeIndex,
                    index_name.as_str(),
                )?,
                WorkerUploadBinding::AiSearchNamespace { namespace, .. } => self.resource(
                    api,
                    account_authority,
                    account,
                    name,
                    BindingKind::AiSearchNamespace,
                    namespace.as_str(),
                )?,
                WorkerUploadBinding::AiSearch {
                    instance_name,
                    namespace,
                    ..
                } => {
                    let namespace_name = namespace.as_deref().unwrap_or("default");
                    let namespace = ResourceRepository::new(api.storage.db())
                        .list(account, Some(BindingKind::AiSearchNamespace))?
                        .into_iter()
                        .find(|resource| {
                            resource.state == ResourceState::Ready
                                && resource.name == namespace_name
                        })
                        .ok_or_else(|| invalid("AI Search namespace was not found"))?;
                    let instance = AiSearchCatalog::new(api.storage.db())
                        .get_instance_by_key(account, namespace.id, instance_name)
                        .map_err(|_| invalid("AI Search instance was not found"))?;
                    if instance.resource.state != ResourceState::Ready {
                        return Err(invalid("AI Search instance is unavailable"));
                    }
                    self.bindings.insert(
                        name,
                        VersionBindingInput {
                            kind: BindingKind::AiSearchInstance,
                            id: instance.resource.id,
                            permissions: CanonicalPermissions::default(),
                            config: CanonicalBindingConfig::default(),
                        },
                    );
                }
                WorkerUploadBinding::Artifacts { namespace, .. } => {
                    let namespace =
                        open_compute_storage::cloudflare_artifacts::CloudflareArtifactsRepository::new(api.storage.db())
                            .namespace_by_name(account, namespace)?;
                    self.bindings.insert(
                        name,
                        VersionBindingInput {
                            kind: BindingKind::ArtifactsNamespace,
                            id: namespace.id,
                            permissions: CanonicalPermissions::default(),
                            config: CanonicalBindingConfig::default(),
                        },
                    );
                }
                WorkerUploadBinding::WorkerLoader { .. } => {
                    self.runtime_features.worker_loaders.push(name);
                }
                WorkerUploadBinding::Ai { .. } => {
                    self.runtime_features.ai =
                        Some(open_compute_workers::VersionAiInput { binding: name });
                }
                WorkerUploadBinding::Images { .. } => {
                    self.runtime_features.images =
                        Some(open_compute_workers::VersionImagesInput { binding: name });
                }
                WorkerUploadBinding::Browser { .. } => {
                    api.require_browser()?;
                    self.runtime_features.browsers.push(name);
                }
                WorkerUploadBinding::VersionMetadata { .. } => {
                    self.runtime_features.version_metadata =
                        Some(open_compute_workers::VersionVersionMetadataInput {
                            binding: name,
                            tag: self.metadata.annotations.get("workers/tag").cloned(),
                        });
                }
                WorkerUploadBinding::DurableObjectNamespace {
                    class_name,
                    script_name,
                    ..
                } => {
                    let namespace = if let Some(target_script) = script_name
                        .as_deref()
                        .filter(|script| *script != owner_script)
                    {
                        let target_worker = worker_by_name(api, account, target_script)
                            .map_err(|_| invalid("Durable Object target Script was not found"))?;
                        DurableObjectRepository::new(&api.storage)
                            .namespace_for_worker_upload(
                                account,
                                target_worker.id,
                                class_name,
                                None,
                            )
                            .map_err(|_| invalid("Durable Object namespace was not found"))?
                    } else {
                        match DurableObjectRepository::new(&api.storage)
                            .namespace_for_worker_upload(account, worker, class_name, migration_tag)
                        {
                            Ok(value) => value,
                            Err(error)
                                if allow_declared_do
                                    && super::super::do_lifecycle::declares_live_class(
                                        &self.metadata,
                                        class_name,
                                    ) =>
                            {
                                let _ = error;
                                continue;
                            }
                            Err(_) => {
                                return Err(invalid("Durable Object namespace was not found"));
                            }
                        }
                    };
                    self.bindings.insert(
                        name,
                        VersionBindingInput {
                            kind: BindingKind::DoNamespace,
                            id: namespace.resource.id,
                            permissions: CanonicalPermissions::default(),
                            config: CanonicalBindingConfig::default(),
                        },
                    );
                }
                WorkerUploadBinding::Queue { queue_name, .. } => {
                    let queue = QueueRepository::new(api.storage.db())
                        .list(
                            account,
                            Some(queue_name.as_str()),
                            None,
                            CatalogSort::Name,
                            CatalogDirection::Asc,
                            None,
                            100,
                        )?
                        .items
                        .into_iter()
                        .find(|value| value.name == *queue_name)
                        .ok_or_else(|| invalid("Queue was not found"))?;
                    self.bindings.insert(
                        name,
                        VersionBindingInput {
                            kind: BindingKind::QueueProducer,
                            id: ResourceId::from_uuid(queue.id.as_uuid())
                                .map_err(|_| invariant())?,
                            permissions: CanonicalPermissions::default(),
                            config: CanonicalBindingConfig::default(),
                        },
                    );
                }
                WorkerUploadBinding::Workflow {
                    workflow_name,
                    class_name,
                    script_name,
                    ..
                } => {
                    let repository = WorkflowRepository::new(api.storage.db());
                    if let Some(target_script) = script_name
                        .as_deref()
                        .filter(|script| *script != owner_script)
                    {
                        let target_worker = worker_by_name(api, account, target_script)
                            .map_err(|_| invalid("Workflow target Script was not found"))?;
                        let definition = repository
                            .definitions(
                                account,
                                Some(workflow_name.as_str()),
                                Some(ResourceState::Ready),
                                CatalogSort::Name,
                                CatalogDirection::Asc,
                                None,
                                100,
                            )?
                            .items
                            .into_iter()
                            .find(|value| value.name == *workflow_name)
                            .ok_or_else(|| invalid("Workflow definition was not found"))?;
                        if definition.availability
                            != open_compute_core::ResourceAvailability::Healthy
                        {
                            return Err(invalid("Workflow definition is unavailable"));
                        }
                        let current_version_id = definition
                            .current_version_id
                            .ok_or_else(|| invalid("Workflow definition is not ready"))?;
                        let current = repository
                            .version(account, current_version_id)
                            .map_err(|_| invalid("Workflow definition is not ready"))?;
                        if current.state
                            != open_compute_storage::worker_repository::VersionState::Ready
                            || current.target.definition_id != definition.id
                            || current.target.worker_id != target_worker.id
                        {
                            return Err(invalid(
                                "Workflow target Script does not own this Workflow",
                            ));
                        }
                        let resolved_class_name = match class_name.as_deref() {
                            Some(requested) if requested != current.target.class_name => {
                                return Err(invalid(
                                    "Workflow class name does not match target Workflow",
                                ));
                            }
                            Some(requested) => requested.to_owned(),
                            None => current.target.class_name,
                        };
                        self.bindings.insert(
                            name,
                            VersionBindingInput {
                                kind: BindingKind::Workflow,
                                id: ResourceId::from_uuid(definition.id.as_uuid())
                                    .map_err(|_| invariant())?,
                                permissions: CanonicalPermissions::default(),
                                config: CanonicalBindingConfig {
                                    workflow_class_name: Some(resolved_class_name),
                                    workflow_reservation_fence: None,
                                    workflow_schedules: Vec::new(),
                                },
                            },
                        );
                        continue;
                    }
                    let class_name = class_name
                        .as_deref()
                        .ok_or_else(|| invalid("Workflow class name is required"))?;
                    let existing = repository
                        .definitions(
                            account,
                            Some(workflow_name.as_str()),
                            None,
                            CatalogSort::Name,
                            CatalogDirection::Asc,
                            None,
                            100,
                        )?
                        .items
                        .into_iter()
                        .find(|value| value.name == *workflow_name);
                    if let Some(existing) = &existing {
                        let mut after = 0;
                        loop {
                            let versions =
                                repository.versions(account, existing.id, after, 1000)?;
                            let count = versions.len();
                            if versions.iter().any(|version| {
                                version.target.worker_id != worker
                                    && version.state
                                        == open_compute_storage::worker_repository::VersionState::Ready
                            }) {
                                return Err(PlatformError::new(
                                    ErrorCode::WorkflowNameConflict,
                                    "Workflow definition is already owned by another Worker",
                                ));
                            }
                            let Some(last) = versions.last() else {
                                break;
                            };
                            after = last.version_number;
                            if count < 1000 {
                                break;
                            }
                        }
                    }
                    let (definition, reservation_fence) = if reserve_workflows {
                        let reservation = repository.reserve_definition(
                            account,
                            workflow_name,
                            class_name,
                            reservation_owner.ok_or_else(invariant)?,
                            now_ms,
                        )?;
                        let definition = reservation.definition.clone();
                        let fence = reservation.fence;
                        self.workflow_reservations.push(reservation);
                        (definition, Some(fence))
                    } else {
                        let Some(definition) = existing else {
                            continue;
                        };
                        (definition, None)
                    };
                    self.bindings.insert(
                        name,
                        VersionBindingInput {
                            kind: BindingKind::Workflow,
                            id: ResourceId::from_uuid(definition.id.as_uuid())
                                .map_err(|_| invariant())?,
                            permissions: CanonicalPermissions::default(),
                            config: CanonicalBindingConfig {
                                workflow_class_name: Some(class_name.to_owned()),
                                workflow_reservation_fence: reservation_fence,
                                workflow_schedules: Vec::new(),
                            },
                        },
                    );
                }
                WorkerUploadBinding::Service {
                    service,
                    entrypoint,
                    props,
                    ..
                } => {
                    let target = if api.local_extension_exists(service) {
                        api.local_service_target(
                            service,
                            account,
                            worker,
                            None,
                            entrypoint.as_deref(),
                        )
                        .ok_or_else(|| invalid("Service target is not authorized"))?
                    } else {
                        ServiceTarget::Worker {
                            worker_id: worker_by_name(api, account, service.as_str())?.id,
                        }
                    };
                    self.services.insert(
                        name,
                        VersionServiceInput {
                            target,
                            entrypoint: entrypoint.clone(),
                            props: props.clone(),
                        },
                    );
                }
                WorkerUploadBinding::Assets { .. } => {}
                WorkerUploadBinding::WasmModule { part, .. }
                | WorkerUploadBinding::TextBlob { part, .. }
                | WorkerUploadBinding::DataBlob { part, .. } => {
                    let kind = match binding {
                        WorkerUploadBinding::WasmModule { .. } => ModuleBindingKind::WasmModule,
                        WorkerUploadBinding::TextBlob { .. } => ModuleBindingKind::TextBlob,
                        WorkerUploadBinding::DataBlob { .. } => ModuleBindingKind::DataBlob,
                        _ => return Err(invariant()),
                    };
                    let input = VersionModuleBindingInput {
                        module: part.clone(),
                        kind,
                    };
                    self.runtime_features.module_bindings.insert(name, input);
                }
                WorkerUploadBinding::Inherit { .. } => {}
            }
        }
        Ok(())
    }

    pub(in crate::workers_http::v4) fn release_workflow_reservations(
        &self,
        api: &WorkerApiState,
        account: InstanceId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        release_workflow_reservations(api, account, &self.workflow_reservations, now_ms)
    }

    fn resource(
        &mut self,
        api: &WorkerApiState,
        account_authority: &V4InstanceContext,
        account: InstanceId,
        name: String,
        kind: BindingKind,
        external: &str,
    ) -> Result<(), PlatformError> {
        let candidates = ResourceRepository::new(api.storage.db()).list(account, Some(kind))?;
        let resource = if kind == BindingKind::AiSearchInstance {
            let catalog = AiSearchCatalog::new(api.storage.db());
            let mut matches = Vec::new();
            for candidate in candidates {
                if candidate.state == ResourceState::Ready
                    && catalog.get_instance(account, candidate.id)?.instance_key == external
                {
                    matches.push(candidate);
                }
            }
            if matches.len() > 1 {
                return Err(invalid(
                    "AI Search instance name is ambiguous across namespaces",
                ));
            }
            matches.pop()
        } else {
            candidates.into_iter().find(|resource| {
                resource.state == ResourceState::Ready
                    && match kind {
                        BindingKind::KvNamespace => account_authority.matches_public_resource_id(
                            V4ResourceKind::KvNamespace,
                            resource.id,
                            external,
                        ),
                        BindingKind::D1Database => account_authority.matches_public_resource_id(
                            V4ResourceKind::D1Database,
                            resource.id,
                            external,
                        ),
                        _ => resource.name == external,
                    }
            })
        }
        .ok_or_else(|| invalid("binding resource was not found"))?;
        self.bindings.insert(
            name,
            VersionBindingInput {
                kind,
                id: resource.id,
                permissions: CanonicalPermissions::default(),
                config: CanonicalBindingConfig::default(),
            },
        );
        Ok(())
    }

    pub(in crate::workers_http::v4) async fn content<B: Into<VersionBundle>>(
        &self,
        api: &WorkerApiState,
        instance_id: InstanceId,
        script_name: &str,
        bundle: Option<B>,
        reservation_id: Option<&str>,
        now_ms: i64,
    ) -> Result<
        (
            VersionContent,
            Option<super::super::assets::AssetReservation>,
        ),
        PlatformError,
    > {
        let asset_binding = self
            .metadata
            .bindings
            .iter()
            .filter_map(|binding| match binding {
                WorkerUploadBinding::Assets { name } => Some(name.clone()),
                _ => None,
            })
            .next();
        let redeemed = self
            .metadata
            .assets
            .as_ref()
            .map(|assets| {
                super::super::assets::redeem_assets(
                    api,
                    &assets.jwt,
                    instance_id,
                    script_name,
                    reservation_id,
                    asset_binding,
                    &assets.config,
                    now_ms,
                )
            })
            .transpose()?;
        let (assets, session) = match redeemed {
            Some((assets, session)) => (Some(assets), Some(session)),
            None => (None, None),
        };
        match bundle.map(Into::into) {
            Some(bundle) => Ok((VersionContent::Worker { bundle, assets }, session)),
            None => Ok((
                VersionContent::AssetsOnly {
                    assets: assets.ok_or_else(|| invalid("Worker bundle is missing"))?,
                },
                session,
            )),
        }
    }
}
