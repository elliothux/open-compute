use super::*;
use open_compute_storage::containers::ContainerAuthority;

mod debug;
mod secrets;
mod workflows;

/// P0.2 version orchestrator over typed P0.1 capabilities.
pub struct VersionController<'a> {
    pub(super) storage: &'a PlatformStorage,
    pub(super) artifacts: ArtifactStore,
    pub(super) validator: Arc<dyn RuntimeValidator>,
    pub(super) bundle_limits: BundleLimits,
    pub(super) max_queue_consumer_concurrency: u32,
    pub(super) durable_object_migration: Option<DurableObjectMigrationPlan>,
    pub(super) workflow_reservations: Vec<WorkflowDefinitionReservation>,
}

impl<'a> VersionController<'a> {
    /// Bind storage, immutable artifacts, and a real runtime validator.
    #[must_use]
    pub fn new(
        storage: &'a PlatformStorage,
        artifacts: ArtifactStore,
        validator: Arc<dyn RuntimeValidator>,
        bundle_limits: BundleLimits,
    ) -> Self {
        Self {
            storage,
            artifacts,
            validator,
            bundle_limits,
            max_queue_consumer_concurrency: DEFAULT_MAX_QUEUE_CONSUMER_CONCURRENCY,
            durable_object_migration: None,
            workflow_reservations: Vec::new(),
        }
    }

    /// Apply the validated operator-local Queue consumer concurrency ceiling.
    #[must_use]
    pub fn with_queue_consumer_limit(mut self, maximum: u32) -> Self {
        self.max_queue_consumer_concurrency = maximum.max(1);
        self
    }

    /// Attach the prepared Durable Object plan published by this Version's ready transition.
    #[must_use]
    pub fn with_durable_object_migration(mut self, plan: DurableObjectMigrationPlan) -> Self {
        self.durable_object_migration = Some(plan);
        self
    }

    /// Attach the fenced Workflow definitions published before the Worker becomes ready.
    #[must_use]
    pub fn with_workflow_reservations(
        mut self,
        reservations: Vec<WorkflowDefinitionReservation>,
    ) -> Self {
        self.workflow_reservations = reservations;
        self
    }

    /// Execute upload, immutable DB transaction, runtime validation, and optional promotion.
    pub async fn create_version(
        &self,
        request: CreateVersionRequest,
    ) -> Result<CreateVersionOutcome, PlatformError> {
        self.create_version_with_id(request, None).await
    }

    /// Finalize a resumable upload using the version identity persisted before validation.
    pub async fn finalize_upload(
        &self,
        request: CreateVersionRequest,
        version_id: VersionId,
    ) -> Result<CreateVersionOutcome, PlatformError> {
        self.create_version_with_id(request, Some(version_id)).await
    }

    async fn create_version_with_id(
        &self,
        mut request: CreateVersionRequest,
        version_id: Option<VersionId>,
    ) -> Result<CreateVersionOutcome, PlatformError> {
        validate_idempotency_key(&request.idempotency_key)?;
        let raw_content = std::mem::replace(
            &mut request.content,
            VersionContent::Worker {
                bundle: VersionBundle::Bytes(Vec::new()),
                assets: None,
            },
        );
        let content = PreparedContent::prepare_owned(raw_content, self.bundle_limits)?;
        let (canonical_vars, stored_vars) = canonicalize_vars(request.vars.clone())?;
        validate_secret_set(&request.secrets, &canonical_vars)?;
        validate_binding_set(&request.bindings, &canonical_vars, &request.secrets)?;
        validate_service_set(
            &request.services,
            &canonical_vars,
            &request.secrets,
            &request.bindings,
        )?;
        if let Some(bundle) = content.bundle() {
            validate_injection_module_collisions(bundle.manifest())?;
        }
        validate_asset_content(&request, &content, &canonical_vars)?;
        validate_product_counts(&request)?;
        let repo = WorkerRepository::new(self.storage.db());
        // Authentication/instance scoping happens before reserving a key, so a
        // nonexistent target cannot strand a running idempotency row.
        repo.get_worker(request.instance_id, request.worker_id)?;
        let fingerprint_input = request_fingerprint(
            &request,
            &content,
            &canonical_vars,
            version_id,
            self.durable_object_migration.as_ref(),
        )?;
        let fingerprint = self
            .storage
            .crypto()
            .fingerprint_request(&fingerprint_input);
        let reservation = repo.reserve_idempotency(
            request.instance_id,
            "version.create",
            &request.idempotency_key,
            self.storage.crypto().fingerprint_key_id(),
            &fingerprint,
            request.now_ms,
            request.now_ms.saturating_add(IDEMPOTENCY_TTL_MS),
        )?;
        let recover_running = matches!(reservation, IdempotencyReservation::Running);
        match reservation {
            IdempotencyReservation::Complete(response) => {
                return Ok(CreateVersionOutcome::Replay(response));
            }
            IdempotencyReservation::Running if version_id.is_none() => {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "the same idempotent operation is still running",
                ));
            }
            IdempotencyReservation::Running | IdempotencyReservation::Reserved => {}
        }

        let fixed_version_id = version_id.unwrap_or_else(VersionId::generate);
        let migration_preflight = self
            .durable_object_migration
            .as_ref()
            .map(|plan| {
                DurableObjectRepository::new(self.storage).validate_worker_migration_version(
                    request.worker_id,
                    fixed_version_id,
                    plan,
                )
            })
            .transpose();
        let operation = if let Err(error) = migration_preflight {
            Err(error)
        } else if recover_running {
            self.resume_reserved(
                &request,
                content,
                canonical_vars,
                stored_vars,
                fixed_version_id,
            )
            .await
        } else {
            self.create_reserved(
                &request,
                content,
                canonical_vars,
                stored_vars,
                fixed_version_id,
            )
            .await
        };
        match operation {
            Ok(result) => {
                let response = serde_json::to_vec(&serde_json::json!({
                    "version": result.version.to_api_json(),
                    "deployment": result.deployment,
                }))
                .map_err(|_| invariant())?;
                repo.complete_idempotency_with_version_ref(
                    request.instance_id,
                    "version.create",
                    &request.idempotency_key,
                    &fingerprint,
                    &response,
                    result.version.id,
                    &idempotency_ref_id(
                        request.instance_id,
                        "version.create",
                        &request.idempotency_key,
                    ),
                    request.now_ms,
                )?;
                Ok(CreateVersionOutcome::Applied(result))
            }
            Err(error) => {
                self.release_unused_workflow_reservations(&request);
                repo.fail_idempotency(
                    request.instance_id,
                    "version.create",
                    &request.idempotency_key,
                    &fingerprint,
                )?;
                Err(error)
            }
        }
    }

    async fn create_reserved(
        &self,
        request: &CreateVersionRequest,
        mut content: PreparedContent,
        canonical_vars: BTreeMap<String, serde_json::Value>,
        stored_vars: BTreeMap<String, Vec<u8>>,
        version_id: VersionId,
    ) -> Result<CreateVersionResult, PlatformError> {
        let repo = WorkerRepository::new(self.storage.db());
        let compatibility_flags = validate_compatibility(&request.runtime_features)?;
        let _admission = self.storage.reserve_mutation(content.admission_bytes()?)?;
        let (stored_secrets, secret_descriptors) = self.encrypt_secrets(
            request.instance_id,
            request.worker_id,
            version_id,
            &request.secrets,
        )?;
        let PreparedBindings {
            descriptors: binding_descriptors,
            rows: stored_bindings,
            artifact_rows: stored_artifact_bindings,
            queue_descriptors: queue_binding_descriptors,
            queue_rows: stored_queue_bindings,
            workflow_descriptors: workflow_binding_descriptors,
            workflow_rows: stored_workflow_bindings,
            durable_object_classes,
            service_descriptors,
            service_rows,
        } = self.prepare_bindings(request, version_id)?;
        let queue_consumers = self.prepare_queue_consumers(request)?;
        let cron = prepare_cron_config(request, &workflow_binding_descriptors)?;
        let (cache_policy, mut cache_rows, builtin_descriptors, builtin_rows) =
            prepare_runtime_features(&request.runtime_features)?;
        let mut builtin_names = HashSet::new();
        for descriptor in &builtin_descriptors {
            if !builtin_names.insert(descriptor.name.as_str())
                || canonical_vars.contains_key(&descriptor.name)
                || request.secrets.contains_key(&descriptor.name)
                || request.bindings.contains_key(&descriptor.name)
                || request.services.contains_key(&descriptor.name)
                || content
                    .assets()
                    .and_then(|assets| assets.routing.routing().binding.as_deref())
                    == Some(descriptor.name.as_str())
            {
                return Err(PlatformError::new(
                    ErrorCode::BindingTypeMismatch,
                    "runtime binding names must be unique",
                ));
            }
            let expected_type = match descriptor.kind {
                BuiltinBindingDescriptorKindV1::WasmModule => Some(crate::ModuleType::Wasm),
                BuiltinBindingDescriptorKindV1::TextBlob => Some(crate::ModuleType::Text),
                BuiltinBindingDescriptorKindV1::DataBlob => Some(crate::ModuleType::Data),
                _ => None,
            };
            if let Some(expected_type) = expected_type {
                let module_name = descriptor.tag.as_deref().ok_or_else(invariant)?;
                if !content.bundle().is_some_and(|bundle| {
                    bundle.manifest().modules.iter().any(|module| {
                        module.name == module_name && module.module_type == expected_type
                    })
                }) {
                    return Err(PlatformError::new(
                        ErrorCode::BundleInvalid,
                        "service-worker module binding does not match a canonical bundle part",
                    ));
                }
            }
        }
        let resource_limits = request.runtime_features.limits;
        let descriptor = WorkerCodeDescriptor::new_with_validated_assets(
            request.instance_id,
            request.worker_id,
            version_id,
            request.now_ms,
            request.runtime_features.compatibility_date.clone(),
            compatibility_flags.clone(),
            resource_limits,
            content
                .bundle()
                .map(|bundle| (bundle.sha256(), bundle.manifest())),
            content
                .assets()
                .map(|assets| (&assets.manifest, &assets.routing)),
            canonical_vars,
            secret_descriptors,
            binding_descriptors,
            queue_binding_descriptors,
            workflow_binding_descriptors,
            service_descriptors,
            cache_policy,
            builtin_descriptors,
        )?;
        if content.kind() == VersionContentKind::AssetsOnly {
            cache_rows.clear();
        }
        let descriptor = descriptor.with_containers(request.runtime_features.containers.clone())?;
        let descriptor_hash = descriptor.sha256()?;
        let artifact_reservation = self.artifacts.reserve_version_artifact().await;
        let bundle_identity = if let Some(bundle) = content.bundle() {
            let size = bundle.size()?;
            let artifact = bundle.store(&self.artifacts).await?;
            if artifact.sha256_bytes() != &bundle.sha256() || artifact.size() != size {
                return Err(PlatformError::new(
                    ErrorCode::ArtifactIntegrityError,
                    "ArtifactStore returned a different immutable artifact",
                ));
            }
            Some((bundle.sha256(), size, bundle.manifest().main_module.clone()))
        } else {
            None
        };
        let prepared_assets = self.prepare_assets(content.take_assets()).await?;
        let version = repo.insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id: request.instance_id,
                worker_id: request.worker_id,
                content_kind: content.kind(),
                artifact_sha256: bundle_identity.as_ref().map(|value| value.0),
                artifact_size: bundle_identity.as_ref().map(|value| value.1),
                artifact_schema_version: bundle_identity
                    .as_ref()
                    .map(|_| WORKER_BUNDLE_SCHEMA_VERSION),
                main_module: bundle_identity.as_ref().map(|value| value.2.clone()),
                worker_code_sha256: descriptor_hash,
                compatibility_date: request.runtime_features.compatibility_date.clone(),
                compatibility_flags,
                resource_limits,
                vars: stored_vars,
                secrets: stored_secrets,
                request_id: request.request_id,
                now_ms: request.now_ms,
            },
            &open_compute_storage::worker_repository::NewVersionProducts {
                annotations: Some(&request.runtime_features.annotations),
                assets: prepared_assets.as_ref().map(|value| &value.0),
                asset_object_refs: prepared_assets
                    .as_ref()
                    .map_or(&[], |value| value.1.as_slice()),
                bindings: &stored_bindings,
                artifact_bindings: &stored_artifact_bindings,
                queue_bindings: &stored_queue_bindings,
                workflow_bindings: &stored_workflow_bindings,
                services: &service_rows,
                cache_policies: &cache_rows,
                builtin_bindings: &builtin_rows,
                containers: &request.runtime_features.containers,
                durable_object_migration: self.durable_object_migration.as_ref(),
                queue_consumers: &queue_consumers,
                cron: (content.kind() == VersionContentKind::Worker).then_some(&cron),
            },
            self.storage.hardening().max_versions_per_worker,
        )?;
        drop(artifact_reservation);
        let queue_entrypoints: Vec<Option<String>> = queue_consumers
            .iter()
            .map(|consumer| consumer.entrypoint.clone())
            .collect();
        let cache_entrypoints = request
            .runtime_features
            .cache
            .entrypoints
            .iter()
            .filter(|(_, policy)| policy.enabled)
            .map(|(name, _)| Some(name.clone()));
        let queue_entrypoints = queue_entrypoints
            .into_iter()
            .chain(cache_entrypoints)
            .collect();
        self.finish_reserved(request, version, durable_object_classes, queue_entrypoints)
            .await
    }

    async fn resume_reserved(
        &self,
        request: &CreateVersionRequest,
        content: PreparedContent,
        canonical_vars: BTreeMap<String, serde_json::Value>,
        stored_vars: BTreeMap<String, Vec<u8>>,
        version_id: VersionId,
    ) -> Result<CreateVersionResult, PlatformError> {
        let repo = WorkerRepository::new(self.storage.db());
        let version =
            match repo.get_worker_version(request.instance_id, request.worker_id, version_id) {
                Ok(version) => version,
                Err(error) if error.code() == ErrorCode::VersionNotFound => {
                    return self
                        .create_reserved(request, content, canonical_vars, stored_vars, version_id)
                        .await;
                }
                Err(error) => return Err(error),
            };
        if version.content_kind != content.kind() || version.deleted_at_ms.is_some() {
            return Err(invariant());
        }
        let mut durable_object_classes = Vec::new();
        for binding in BindingRepository::new(self.storage.db()).version_bindings(version_id)? {
            if binding.kind == BindingKind::DoNamespace {
                let namespace = DurableObjectRepository::new(self.storage)
                    .get_namespace(request.instance_id, binding.resource_id)?;
                if namespace.owner_worker_id == request.worker_id {
                    durable_object_classes.push(namespace.class_name);
                }
            }
        }
        durable_object_classes.sort();
        durable_object_classes.dedup();
        let queue_declarations =
            QueueConsumerRepository::new(self.storage.db()).version_declarations(version_id)?;
        let mut queue_entrypoints = queue_declarations
            .into_iter()
            .map(|consumer| consumer.entrypoint)
            .collect::<Vec<_>>();
        let (cache_policies, _) = open_compute_storage::runtime_features::version_runtime_features(
            self.storage.db(),
            version_id,
        )?;
        queue_entrypoints.extend(
            cache_policies
                .into_iter()
                .filter(|policy| policy.enabled && policy.entrypoint.is_some())
                .map(|policy| policy.entrypoint),
        );
        self.finish_reserved(request, version, durable_object_classes, queue_entrypoints)
            .await
    }

    async fn finish_reserved(
        &self,
        request: &CreateVersionRequest,
        mut version: VersionRecord,
        mut durable_object_classes: Vec<String>,
        queue_entrypoints: Vec<Option<String>>,
    ) -> Result<CreateVersionResult, PlatformError> {
        let repo = WorkerRepository::new(self.storage.db());
        if version.state == VersionState::Rejected {
            let code = version
                .rejection_code
                .as_deref()
                .and_then(ErrorCode::from_stable_str)
                .unwrap_or(ErrorCode::BundleRuntimeInvalid);
            return Err(PlatformError::new(
                code,
                "version validation previously failed",
            ));
        }
        if version.state == VersionState::Staging {
            repo.begin_validation(version.id)?;
            version.state = VersionState::Validating;
        }
        let candidate = ValidationCandidate {
            instance_id: request.instance_id,
            worker_id: request.worker_id,
            version_id: version.id,
            worker_code_sha256: version.worker_code_sha256,
        };
        let validation = if version.state == VersionState::Validating
            && version.content_kind == VersionContentKind::Worker
        {
            self.validator.validate(candidate.clone()).await
        } else {
            Ok(())
        };
        if let Err(err) = validation {
            let code = stable_validation_code(&err);
            repo.mark_rejected(version.id, VersionState::Validating, code, request.now_ms)?;
            return Err(PlatformError::new(
                code,
                "real workerd validation rejected the version",
            ));
        }
        if version.state == VersionState::Validating {
            let namespaces = DurableObjectRepository::new(self.storage);
            for declaration in ContainerAuthority::new(self.storage.db())
                .version_declarations(request.instance_id, version.id)?
            {
                let namespace = namespaces
                    .get_namespace(request.instance_id, declaration.namespace_resource_id)?;
                if namespace.owner_worker_id != request.worker_id {
                    return Err(invariant());
                }
                durable_object_classes.push(namespace.class_name);
            }
            durable_object_classes.sort();
            durable_object_classes.dedup();
        }
        for class_name in durable_object_classes {
            if version.state != VersionState::Validating {
                break;
            }
            if let Err(error) = self
                .validator
                .validate_durable_object_class(candidate.clone(), class_name)
                .await
            {
                let code = if error.code() == ErrorCode::DoClassNotFound {
                    ErrorCode::DoClassNotFound
                } else {
                    stable_validation_code(&error)
                };
                repo.mark_rejected(version.id, VersionState::Validating, code, request.now_ms)?;
                return Err(PlatformError::new(
                    code,
                    "real workerd validation rejected a Durable Object class",
                ));
            }
        }
        for entrypoint in &queue_entrypoints {
            if version.state == VersionState::Validating
                && let Some(entrypoint) = entrypoint
                && let Err(error) = self
                    .validator
                    .validate_entrypoint(candidate.clone(), entrypoint.clone())
                    .await
            {
                let code = stable_validation_code(&error);
                repo.mark_rejected(version.id, VersionState::Validating, code, request.now_ms)?;
                return Err(PlatformError::new(
                    code,
                    "real workerd validation rejected a named entrypoint",
                ));
            }
        }
        let staged_workflows = if version.state == VersionState::Validating {
            self.stage_and_validate_reserved_workflows(request, &version, &repo)
                .await?
        } else {
            Vec::new()
        };
        if version.state == VersionState::Validating {
            let mut seen = HashSet::with_capacity(staged_workflows.len());
            let validating_ids: Vec<_> = staged_workflows
                .iter()
                .filter(|workflow| workflow.state == VersionState::Validating)
                .map(|workflow| workflow.target.workflow_version_id)
                .filter(|id| seen.insert(*id))
                .collect();
            if let Err(error) = repo.mark_ready_with_publications(
                request.instance_id,
                version.id,
                request.worker_id,
                self.durable_object_migration.as_ref(),
                &validating_ids,
                request.now_ms,
            ) {
                if !staged_workflows.is_empty() || !self.workflow_reservations.is_empty() {
                    let workflows = WorkflowRepository::new(self.storage.db());
                    self.reject_and_release_workflows(
                        request,
                        &version,
                        &staged_workflows,
                        workflows,
                    );
                }
                let _ = repo.mark_rejected(
                    version.id,
                    VersionState::Validating,
                    error.code(),
                    request.now_ms,
                );
                return Err(error);
            }
            version.state = VersionState::Ready;
            version.ready_at_ms = Some(request.now_ms);
        }
        let deployment = if let Some(source) = request.deployment_source {
            let worker = repo.get_worker(request.instance_id, request.worker_id)?;
            if worker.active_version_id == Some(version.id) {
                let deployment_id = worker.active_deployment_id.ok_or_else(invariant)?;
                return Ok(CreateVersionResult {
                    version,
                    deployment: Some(repo.get_worker_deployment(
                        request.instance_id,
                        request.worker_id,
                        deployment_id,
                    )?),
                });
            }
            for route in repo.list_worker_routes(request.instance_id, request.worker_id)? {
                if let Some(entrypoint) = route.entrypoint {
                    self.validator
                        .validate_entrypoint(candidate.clone(), entrypoint)
                        .await?;
                }
            }
            self.promote(
                request.instance_id,
                request.worker_id,
                version.id,
                source,
                &BTreeMap::new(),
                request.observability.as_ref(),
                request.request_id,
                request.now_ms,
            )
            .await?;
            let worker = repo.get_worker(request.instance_id, request.worker_id)?;
            let deployment_id = worker.active_deployment_id.ok_or_else(invariant)?;
            Some(repo.get_worker_deployment(
                request.instance_id,
                request.worker_id,
                deployment_id,
            )?)
        } else {
            None
        };
        let result = CreateVersionResult {
            version,
            deployment,
        };
        Ok(result)
    }

    /// Admit a deployment, then atomically switch traffic, Queue consumers, and Cron schedules.
    pub async fn promote(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        source: DeploymentSource,
        annotations: &BTreeMap<String, String>,
        observability: Option<&WorkerObservabilityPatch>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<DeploymentRecord, PlatformError> {
        let repo = WorkerRepository::new(self.storage.db());
        let worker = repo.get_worker(instance_id, worker_id)?;
        let version = repo.get_version(instance_id, worker_id, version_id)?;
        let candidate = ValidationCandidate {
            instance_id,
            worker_id,
            version_id,
            worker_code_sha256: version.worker_code_sha256,
        };
        let admission = self
            .validator
            .validate_deployment_guarded(candidate.clone())
            .await?;
        let admitted_generation = admission.startup_id();
        if self.validator.current_generation() != Some(admitted_generation) {
            return Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "workerd generation changed before deployment commit",
            ));
        }
        let referenced_do_classes = DurableObjectRepository::new(self.storage)
            .externally_referenced_classes_for_owner(worker_id)?;
        for (_, class_name) in &referenced_do_classes {
            self.validator
                .validate_durable_object_class(candidate.clone(), class_name.clone())
                .await
                .map_err(|error| {
                    let code = if error.code() == ErrorCode::DoClassNotFound {
                        ErrorCode::DoClassNotFound
                    } else {
                        stable_validation_code(&error)
                    };
                    PlatformError::new(
                        code,
                        "deployment target does not satisfy externally referenced Durable Object classes",
                    )
                })?;
        }
        if worker.active_version_id == Some(version_id) && observability.is_none() {
            return repo.get_worker_deployment(
                instance_id,
                worker_id,
                worker.active_deployment_id.ok_or_else(invariant)?,
            );
        }
        let loader_changed = version_has_worker_loader(self.storage.db(), version_id)?
            || worker
                .active_version_id
                .map(|active| version_has_worker_loader(self.storage.db(), active))
                .transpose()?
                .unwrap_or(false);
        if loader_changed {
            self.validator
                .revoke_worker_loader_prefix(
                    worker_loader_generation_prefix(
                        instance_id,
                        worker_id,
                        worker.route_generation,
                    ),
                    admitted_generation,
                )
                .await?;
        }
        let splits = [open_compute_storage::worker_repository::DeploymentSplit {
            version_id,
            weight_percent: 100,
        }];
        let committed = repo.publish_deployment_with_do_refs(
            &open_compute_storage::worker_repository::PublishDeploymentInput {
                instance_id,
                worker_id,
                splits: &splits,
                expected_active: None,
                expected_route_generation: Some(worker.route_generation),
                source,
                annotations,
                observability,
                request_id,
                now_ms,
                runtime_startup_id: admitted_generation,
            },
            Some(&referenced_do_classes),
        );
        let (_, deployment) = match committed {
            Ok(value) => value,
            Err(error) => {
                if loader_changed {
                    self.validator
                        .recover_worker_loader_revocation(admitted_generation)
                        .await?;
                }
                return Err(error);
            }
        };
        if self.validator.current_generation() != Some(admitted_generation) {
            repo.quarantine_active_deployment(
                deployment.id,
                "RUNTIME_GENERATION_CHANGED",
                request_id,
                now_ms,
            )?;
            return Err(PlatformError::new(
                ErrorCode::RuntimeUnavailable,
                "workerd generation changed while deployment admission committed",
            ));
        }
        drop(admission);

        Ok(deployment)
    }

    async fn prepare_assets(
        &self,
        assets: Option<PreparedAssets>,
    ) -> Result<Option<(NewVersionAssets, Vec<NewVersionObjectRef>)>, PlatformError> {
        let Some(assets) = assets else {
            return Ok(None);
        };
        let (manifest, manifest_bytes, manifest_digest, logical_total_bytes) =
            assets.manifest.into_parts();
        let (routing, routing_config_json) = assets.routing.into_parts();
        let manifest_ref = self
            .artifacts
            .put_verified(
                stream::once(async {
                    Ok::<Bytes, std::io::Error>(Bytes::from(manifest_bytes.clone()))
                }),
                &hex::encode(manifest_digest),
                manifest_bytes.len() as u64,
            )
            .await
            .map_err(|error| map_asset_store_error(&error))?;
        if manifest_ref.sha256_bytes() != &manifest_digest {
            return Err(PlatformError::new(
                ErrorCode::AssetIntegrityError,
                "asset manifest identity changed during upload",
            ));
        }
        let mut refs = vec![NewVersionObjectRef {
            kind: VersionObjectKind::AssetManifest,
            sha256: manifest_digest,
            size: manifest_bytes.len() as u64,
        }];
        let mut seen = BTreeMap::<[u8; 32], u64>::new();
        for entry in &manifest.entries {
            let object = entry.artifact_ref()?;
            if let Some(size) = seen.insert(*object.sha256_bytes(), object.size()) {
                if size != object.size() {
                    return Err(PlatformError::new(
                        ErrorCode::AssetManifestInvalid,
                        "one asset digest declares conflicting lengths",
                    ));
                }
                continue;
            }
            self.artifacts
                .download_verified(&object, &mut std::io::sink())
                .await
                .map_err(|error| map_asset_store_error(&error))?;
            refs.push(NewVersionObjectRef {
                kind: VersionObjectKind::AssetBlob,
                sha256: *object.sha256_bytes(),
                size: object.size(),
            });
        }
        Ok(Some((
            NewVersionAssets {
                manifest_sha256: manifest_digest,
                manifest_json: manifest_bytes,
                routing_config_json,
                binding_name: routing.binding,
                logical_file_count: u32::try_from(manifest.entries.len())
                    .map_err(|_| invariant())?,
                logical_total_bytes,
            },
            refs,
        )))
    }
}
