use super::startup::{ObjectPlatform, PreparedPlatform, RuntimePlatform, StoredPlatform};
use super::*;

pub(super) struct ComposedPlatform {
    pub(super) loaded: LoadedConfig,
    pub(super) opts: RunInner,
    pub(super) metrics: Arc<MetricsRegistry>,
    pub(super) health: HealthCoordinator,
    pub(super) storage: Arc<PlatformStorage>,
    pub(super) scheduler_store: Arc<open_compute_storage::scheduler::SchedulerStore>,
    pub(super) observability: Arc<ObservabilityService>,
    pub(super) cache: Arc<ArtifactCache>,
    pub(super) workerd_cache_dir: std::path::PathBuf,
    pub(super) workerd_kv_dirs: crate::workerd_kv::WorkerdKvDirs,
    pub(super) workerd_d1_dir: std::path::PathBuf,
    pub(super) workerd_assets_dir: std::path::PathBuf,
    pub(super) pending_cache_purges: Vec<(InstanceId, open_compute_core::WorkerId)>,
    pub(super) images: Arc<ImageBindingService>,
    pub(super) browser: Option<Arc<crate::browser::BrowserService>>,
    pub(super) document_parser: Arc<DocumentParserBindingService>,
    #[cfg(unix)]
    pub(super) runtime_source_listener: http::PrivateUnixListener,
    #[cfg(unix)]
    pub(super) runtime_source_addr: std::path::PathBuf,
    #[cfg(unix)]
    pub(super) binding_backend_listener: http::PrivateUnixListener,
    #[cfg(unix)]
    pub(super) binding_backend_addr: std::path::PathBuf,
    #[cfg(unix)]
    pub(super) observability_backend_listener: http::PrivateUnixListener,
    #[cfg(unix)]
    pub(super) observability_backend_addr: std::path::PathBuf,
    #[cfg(windows)]
    pub(super) runtime_source_listener: http::LoopbackMtlsListener,
    #[cfg(windows)]
    pub(super) runtime_source_addr: SocketAddr,
    #[cfg(windows)]
    pub(super) binding_backend_listener: http::LoopbackMtlsListener,
    #[cfg(windows)]
    pub(super) binding_backend_addr: SocketAddr,
    #[cfg(windows)]
    pub(super) observability_backend_listener: http::LoopbackMtlsListener,
    #[cfg(windows)]
    pub(super) observability_backend_addr: SocketAddr,
    #[cfg(windows)]
    pub(super) mtls: Arc<open_compute_runtime::mtls::GenerationMtls>,
    pub(super) compiler: StaticConfigCompiler,
    pub(super) maintenance_backend: open_compute_artifacts::ObjectBackend,
    pub(super) maintenance_object_storage: open_compute_core::ObjectStorageConfig,
    pub(super) r2_objects: R2ObjectStore,
    pub(super) store: ArtifactStore,
    pub(super) snapshot_pins: Arc<SnapshotPins>,
    pub(super) package: open_compute_runtime::RuntimePackage,
    pub(super) runtime: open_compute_runtime::VerifiedRuntime,
    pub(super) runtime_lease_path: std::path::PathBuf,
    pub(super) durable_object_storage: std::path::PathBuf,
    pub(super) public_addr: SocketAddr,
    pub(super) admin_addr: Option<SocketAddr>,
    pub(super) version_pins: VersionPins,
    pub(super) service_invocations: Arc<ServiceInvocationRegistry>,
    pub(super) host_extension_broker: Arc<HostExtensionBroker>,
    pub(super) supervisor_handle: Arc<Mutex<Option<Arc<WorkerdSupervisor>>>>,
    pub(super) transport: WorkerdTransport,
    pub(super) scheduler_service: Arc<SchedulerService>,
    pub(super) bundle_limits: BundleLimits,
    pub(super) resource_pins: ResourcePins,
    pub(super) r2_backend: Arc<R2BindingService>,
    pub(super) maintenance_do_lifecycle: DurableObjectLifecycleService,
    pub(super) binding_ai_search: Arc<AiSearchBindingService>,
    pub(super) generation_startup_id: StartupId,
    pub(super) dashboard_auth: Arc<crate::dashboard_auth::DashboardAuth>,
    pub(super) state: HttpState,
}

fn recover_force_delete_intents(
    storage: &PlatformStorage,
) -> Result<Vec<(InstanceId, open_compute_core::WorkerId)>, PlatformError> {
    let repository = WorkerRepository::new(storage.db());
    let instance_id = storage.identity().instance_id;
    let mut purged_workers = Vec::new();
    for intent in repository.force_delete_intents()? {
        let versions = repository
            .list_versions(instance_id, intent.worker_id)?
            .into_iter()
            .filter(|version| version.deleted_at_ms.is_none())
            .map(|version| version.id)
            .collect::<Vec<_>>();
        repository.finish_force_delete(
            instance_id,
            intent.worker_id,
            &versions,
            intent.request_id,
            open_compute_core::wall_time_ms(),
        )?;
        purged_workers.push((instance_id, intent.worker_id));
    }
    Ok(purged_workers)
}

fn worker_bundle_limits(max_total_module_bytes: u64) -> Result<BundleLimits, PlatformError> {
    BundleLimits::from_config_max_total_module_bytes(max_total_module_bytes)
}

fn compose_extensions(
    storage: &Arc<PlatformStorage>,
    pins: &VersionPins,
    extensions: Arc<LocalExtensionRegistry>,
    redactor: Redactor,
) -> Result<(Arc<ServiceInvocationRegistry>, Arc<HostExtensionBroker>), PlatformError> {
    let service_invocations = Arc::new(
        ServiceInvocationRegistry::new(storage.clone(), pins.clone())
            .with_local_extensions(extensions.clone()),
    );
    let host_extension_broker = Arc::new(HostExtensionBroker::new(
        HostExtensionBrokerRegistry::new(),
        extensions,
        service_invocations.clone(),
        storage,
        redactor,
    )?);
    Ok((service_invocations, host_extension_broker))
}

fn compose_scheduler(
    storage: &Arc<PlatformStorage>,
    scheduler_store: &Arc<open_compute_storage::scheduler::SchedulerStore>,
    transport: &WorkerdTransport,
    config: &open_compute_core::PlatformConfig,
    metrics: &Arc<MetricsRegistry>,
    health: &HealthCoordinator,
) -> Result<Arc<SchedulerService>, PlatformError> {
    let scheduler_service = Arc::new(
        SchedulerService::new(
            scheduler_store.clone(),
            storage.clone(),
            transport.clone(),
            config.scheduler.clone(),
            config.workflows.clone(),
            Arc::new(SystemSchedulerClock),
        )
        .with_metrics(metrics.clone())
        .with_health(health.clone()),
    );
    scheduler_service.repair_workflows(32)?;
    Ok(scheduler_service)
}

fn compose_browser(
    storage: &Arc<PlatformStorage>,
    config: &open_compute_core::PlatformConfig,
    env: &InstanceEnv,
    transport: &WorkerdTransport,
    control_address: SocketAddr,
    metrics: &Arc<MetricsRegistry>,
) -> Result<Option<Arc<crate::browser::BrowserService>>, PlatformError> {
    if !config.browser.as_ref().is_some_and(|config| {
        matches!(
            config.backend,
            open_compute_core::BrowserBackendConfig::Managed { .. }
        )
    }) {
        open_compute_runtime::browser::BrowserManager::recover_orphans(
            &storage.data_dir().runtime_dir().join("browser"),
        )?;
    }
    config
        .browser
        .clone()
        .map(|browser| {
            crate::browser::BrowserService::new_with_env(
                storage.clone(),
                browser,
                Some(transport.clone()),
                config.ai.clone(),
                Some(control_address),
                metrics.clone(),
                env.clone(),
            )
        })
        .transpose()
}

async fn compose_queues(
    storage: &Arc<PlatformStorage>,
    scheduler: &Arc<SchedulerService>,
    config: &open_compute_core::PlatformConfig,
    metrics: &Arc<MetricsRegistry>,
) -> Result<QueueApiState, PlatformError> {
    let api = QueueApiState::new(
        storage.clone(),
        scheduler.clone(),
        config.queues.max_consumer_concurrency,
    )
    .with_metrics(metrics.clone())
    .with_default_max_backlog_bytes(config.queues.default_max_backlog_bytes);
    api.reconcile_pending().await?;
    Ok(api)
}

async fn compose_r2(
    storage: &Arc<PlatformStorage>,
    pins: &ResourcePins,
    objects: &R2ObjectStore,
    config: &open_compute_core::PlatformConfig,
    metrics: &Arc<MetricsRegistry>,
) -> Result<(Arc<R2BindingService>, R2ApiState), PlatformError> {
    let backend = Arc::new(
        R2BindingService::new(
            storage.clone(),
            pins.clone(),
            objects.clone(),
            config.r2.clone(),
        )?
        .with_metrics(metrics.clone()),
    );
    let api = R2ApiState::new(
        storage.clone(),
        objects.clone(),
        pins.clone(),
        config.r2.clone(),
        Duration::from_millis(config.workers.delete_drain_timeout_ms),
    )
    .with_binding(backend.clone());
    api.reconcile_pending().await?;
    Ok((backend, api))
}

async fn compose_containers(
    config: &open_compute_core::PlatformConfig,
    runtime: &open_compute_runtime::VerifiedRuntime,
    redactor: &Redactor,
    storage: &Arc<PlatformStorage>,
    store: &ArtifactStore,
    cache: &Arc<ArtifactCache>,
    observability: &Arc<ObservabilityService>,
) -> Option<(
    Arc<crate::ContainerService>,
    open_compute_runtime::ContainerProviderConfig,
)> {
    let containers = config.containers.as_ref()?;
    let qualified = async {
        runtime
            .check_container_protocol(
                Duration::from_millis(config.runtime.startup_timeout_ms),
                redactor,
            )
            .await?;
        let provider =
            crate::container_broker::QualifiedContainerProvider::preflight(containers).await?;
        let native_config = open_compute_runtime::ContainerProviderConfig::new(
            containers.broker_socket.clone(),
            provider.sidecar_image().to_owned(),
        )?;
        Ok::<_, PlatformError>((provider, native_config))
    }
    .await;
    match qualified {
        Ok((provider, native_config)) => Some((
            Arc::new(
                crate::ContainerService::new(
                    storage.clone(),
                    store.clone(),
                    cache.clone(),
                    provider,
                )
                .with_observability(observability.clone(), redactor.clone()),
            ),
            native_config,
        )),
        Err(error) => {
            tracing::warn!(error_code = ?error.code(), "Container provider qualification failed");
            None
        }
    }
}

pub(super) async fn compose(prepared: PreparedPlatform) -> Result<ComposedPlatform, PlatformError> {
    open_compute_core::OperatorProxyPolicy::from_process_env()?;
    let PreparedPlatform {
        base,
        cache,
        workerd_cache_dir,
        workerd_kv_dirs,
        workerd_d1_dir,
        workerd_assets_dir,
        images,
        document_parser,
        runtime_source_listener,
        runtime_source_addr,
        binding_backend_listener,
        binding_backend_addr,
        observability_backend_listener,
        observability_backend_addr,
        #[cfg(windows)]
        mtls,
        mut compiler,
    } = prepared;
    let ObjectPlatform {
        base,
        maintenance_backend,
        maintenance_object_storage,
        r2_objects,
        ai_search_objects,
        store,
        snapshot_pins,
    } = base;
    let RuntimePlatform {
        base,
        redactor,
        package,
        runtime,
        runtime_lease_path,
        durable_object_storage,
    } = base;
    let StoredPlatform {
        loaded,
        opts,
        metrics,
        health,
        storage,
        scheduler_store,
        observability,
        local_extensions,
    } = base;
    let public_addr = opts.shared_public_addr.ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "shared public listener is missing",
        )
    })?;
    let admin_addr = opts.shared_admin_addr;

    let version_pins = VersionPins::new();
    let (service_invocations, host_extension_broker) = compose_extensions(
        &storage,
        &version_pins,
        local_extensions.clone(),
        redactor.clone(),
    )?;
    let supervisor_handle: Arc<Mutex<Option<Arc<WorkerdSupervisor>>>> = Arc::new(Mutex::new(None));
    let transport = WorkerdTransport::new(supervisor_handle.clone())
        .with_version_pins(version_pins.clone())
        .with_service_invocations(service_invocations.as_ref().clone());
    let browser = compose_browser(
        &storage,
        &loaded.config,
        &loaded.env,
        &transport,
        admin_addr.unwrap_or(public_addr),
        &metrics,
    )?;
    let scheduler_service = compose_scheduler(
        &storage,
        &scheduler_store,
        &transport,
        &loaded.config,
        &metrics,
        &health,
    )?;
    let bundle_limits = worker_bundle_limits(loaded.config.workers.max_total_module_bytes)?;
    let resource_pins = ResourcePins::new();
    let (r2_backend, r2_api) = compose_r2(
        &storage,
        &resource_pins,
        &r2_objects,
        &loaded.config,
        &metrics,
    )
    .await?;
    let d1_api = D1ApiState::new(
        storage.clone(),
        store.clone(),
        resource_pins.clone(),
        transport.clone(),
        loaded.config.d1.clone(),
        loaded.config.hardening.max_resources_per_kind,
        Duration::from_millis(loaded.config.workers.delete_drain_timeout_ms),
    )
    .with_metrics(metrics.clone());
    let do_lifecycle = DurableObjectLifecycleService::new(
        storage.clone(),
        transport.clone(),
        loaded.config.durable_objects.clone(),
    )
    .with_metrics(metrics.clone())
    .with_scheduler(Some(scheduler_store.clone()));
    let queue_api = compose_queues(&storage, &scheduler_service, &loaded.config, &metrics).await?;
    let workflow_api = crate::workflow_http::WorkflowApiState::new(
        storage.clone(),
        scheduler_store.clone(),
        transport.clone(),
        loaded.config.workflows.clone(),
    );
    let maintenance_do_lifecycle = do_lifecycle.clone();
    let binding_ai_search = Arc::new(
        AiSearchBindingService::new(
            storage.clone(),
            resource_pins.clone(),
            loaded.config.ai.clone(),
            ai_search_objects,
            snapshot_pins.clone(),
            document_parser.clone(),
        )?
        .with_r2_source_backing(r2_objects.clone(), loaded.config.r2.clone())
        .with_env(loaded.env.clone())
        .with_metrics(metrics.clone()),
    );
    let pending_cache_purges = recover_force_delete_intents(&storage)?;
    let containers = if let Some((service, native_config)) = compose_containers(
        &loaded.config,
        &runtime,
        &redactor,
        &storage,
        &store,
        &cache,
        &observability,
    )
    .await
    {
        compiler = compiler.with_container_provider(native_config);
        Some(service)
    } else {
        None
    };
    let worker_api = WorkerApiState::new(
        storage.clone(),
        store.clone(),
        transport.clone(),
        version_pins.clone(),
        bundle_limits,
        Duration::from_millis(loaded.config.workers.delete_drain_timeout_ms),
    )
    .with_version_retention(
        loaded.config.workers.version_min_retention_ms,
        loaded.config.workers.retain_ready_versions,
        loaded.config.workers.retain_rejected_versions,
    )
    .with_browser(browser.clone())
    .with_containers(containers.clone())
    .with_local_extensions(local_extensions)
    .with_queue_consumer_limit(loaded.config.queues.max_consumer_concurrency)
    .with_observability(observability.clone());
    let generation_startup_id = StartupId::generate();
    let dashboard_auth = opts.dashboard_auth.clone().unwrap_or_else(|| {
        Arc::new(crate::dashboard_auth::DashboardAuth::new(
            generation_startup_id,
        ))
    });
    let capability_limits = platform_capabilities(&loaded.config)?.limits;
    let products = http::HttpProducts {
        v4_instance_context: Arc::new(crate::cloudflare_v4::accounts::V4InstanceContext::new(
            storage.identity().instance_id,
            storage.identity().created_at_ms,
        )),
        platform_storage: storage.clone(),
        worker_api: Arc::new(worker_api),
        kv_api: Arc::new(
            KvApiState::new(
                storage.clone(),
                store.clone(),
                resource_pins.clone(),
                transport.clone(),
                loaded.config.kv.clone(),
                loaded.config.hardening.max_resources_per_kind,
                Duration::from_millis(loaded.config.workers.delete_drain_timeout_ms),
            )
            .with_snapshot_pins(snapshot_pins.clone()),
        ),
        r2_api: Arc::new(r2_api),
        d1_api: Arc::new(d1_api),
        artifact_api: Arc::new(crate::artifact_api::ArtifactApiState::new(
            storage.clone(),
            loaded.config.artifacts.clone(),
            opts.artifact_requests()?,
        )?),
        queue_api: Arc::new(queue_api),
        workflow_api: Arc::new(workflow_api),
        scheduler: scheduler_service.clone(),
        cache_images_api: Arc::new(CacheImagesApiState::new(
            storage.clone(),
            transport.clone(),
            images.clone(),
            store.clone(),
            loaded.config.workers.clone(),
            snapshot_pins.clone(),
            metrics.clone(),
        )),
        search_api: Arc::new(
            SearchApiState::new(
                storage.clone(),
                resource_pins.clone(),
                loaded.config.data.sqlite_busy_timeout_ms,
                Duration::from_millis(loaded.config.workers.delete_drain_timeout_ms),
            )
            .with_ai_search(binding_ai_search.clone()),
        ),
    };
    let state = HttpState::new_with_env(
        health.clone(),
        metrics.clone(),
        loaded.config.metrics.enabled,
        loaded.config.dashboard.enabled,
        &opts.daemon_server,
        &loaded.config.auth,
        &opts.daemon_env,
        &loaded.env,
        products,
    )?
    .with_capability_limits(capability_limits)
    .with_dashboard_auth(dashboard_auth.clone())
    .with_browser(browser.clone())
    .with_containers(containers);
    state.validate_composed()?;
    let _ =
        crate::builds::scheduler::reconcile_push_intents(&state, storage.identity().instance_id)?;
    let _ = crate::builds::scheduler::reconcile_running_deploy_operations(
        &state,
        storage.identity().instance_id,
    )?;

    Ok(ComposedPlatform {
        browser,
        loaded,
        opts,
        metrics,
        health,
        storage,
        scheduler_store,
        observability,
        cache,
        workerd_cache_dir,
        workerd_kv_dirs,
        workerd_d1_dir,
        workerd_assets_dir,
        pending_cache_purges,
        images,
        document_parser,
        runtime_source_listener,
        runtime_source_addr,
        binding_backend_listener,
        binding_backend_addr,
        observability_backend_listener,
        observability_backend_addr,
        #[cfg(windows)]
        mtls,
        compiler,
        maintenance_backend,
        maintenance_object_storage,
        r2_objects,
        store,
        snapshot_pins,
        package,
        runtime,
        runtime_lease_path,
        durable_object_storage,
        public_addr,
        admin_addr,
        version_pins,
        service_invocations,
        host_extension_broker,
        supervisor_handle,
        transport,
        scheduler_service,
        bundle_limits,
        resource_pins,
        r2_backend,
        maintenance_do_lifecycle,
        binding_ai_search,
        generation_startup_id,
        dashboard_auth,
        state,
    })
}
