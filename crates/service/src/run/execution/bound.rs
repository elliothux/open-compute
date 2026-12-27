use super::*;

pub(super) struct BoundPlatform {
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
    pub(super) store: ArtifactStore,
    pub(super) package: open_compute_runtime::RuntimePackage,
    pub(super) runtime: open_compute_runtime::VerifiedRuntime,
    pub(super) runtime_lease_path: std::path::PathBuf,
    pub(super) durable_object_storage: std::path::PathBuf,
    pub(super) version_pins: VersionPins,
    pub(super) service_invocations: Arc<ServiceInvocationRegistry>,
    pub(super) host_extension_broker: Arc<HostExtensionBroker>,
    pub(super) supervisor_handle: Arc<Mutex<Option<Arc<WorkerdSupervisor>>>>,
    pub(super) transport: WorkerdTransport,
    pub(super) scheduler_service: Arc<SchedulerService>,
    pub(super) bundle_limits: BundleLimits,
    pub(super) resource_pins: ResourcePins,
    pub(super) r2_backend: Arc<R2BindingService>,
    pub(super) binding_ai_search: Arc<AiSearchBindingService>,
    pub(super) state: HttpState,
    pub(super) instance_id: InstanceId,
    pub(super) shared_routes: http::SharedRoutes,
    pub(super) shutdown_tx: watch::Sender<bool>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
    pub(super) scheduler_shutdown_tx: watch::Sender<bool>,
    pub(super) scheduler_shutdown_rx: watch::Receiver<bool>,
    pub(super) control_descriptor: Option<crate::instance_control::GenerationDescriptor>,
    pub(super) control_update_tx:
        Option<mpsc::UnboundedSender<crate::instance_control::GenerationDescriptor>>,
    pub(super) control_task: Option<tokio::task::JoinHandle<Result<(), PlatformError>>>,
    pub(super) maintenance_task: tokio::task::JoinHandle<Result<(), PlatformError>>,
}

pub(super) async fn run(platform: BoundPlatform) -> Result<(), PlatformError> {
    let BoundPlatform {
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
        browser,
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
        store,
        package,
        runtime,
        runtime_lease_path,
        durable_object_storage,
        version_pins,
        service_invocations,
        host_extension_broker,
        supervisor_handle,
        transport,
        scheduler_service,
        bundle_limits,
        resource_pins,
        r2_backend,
        binding_ai_search,
        state,
        instance_id,
        shared_routes,
        shutdown_tx,
        shutdown_rx,
        scheduler_shutdown_tx,
        scheduler_shutdown_rx,
        control_descriptor,
        control_update_tx,
        control_task,
        maintenance_task,
    } = platform;

    let daemon_status = opts.daemon_api.clone().map(|api| (api, instance_id));
    let route_lease = shared_routes.insert(
        instance_id,
        state.clone(),
        loaded
            .config
            .public_gateway
            .as_ref()
            .map(|config| config.base_domain.as_str()),
    )?;

    let runtime_source = RuntimeSource::new(
        storage.clone(),
        store.clone(),
        bundle_limits,
        crate::runtime_bridge::python_runtime_pin(&runtime),
    )?
    .with_d1_limits(&loaded.config.d1)
    .with_cache(cache.clone())
    .with_cache_fail_open(loaded.config.response_cache.fail_open);
    transport.configure_python_preparation(
        crate::runtime_bridge::python_preparation::PythonPreparation {
            storage: storage.clone(),
            artifacts: store.clone(),
            source: runtime_source.clone(),
            package,
            runtime_config: loaded.config.runtime.clone(),
            durable_objects: loaded.config.durable_objects.clone(),
            services: callback_services(
                &runtime_source_addr,
                &binding_backend_addr,
                &observability_backend_addr,
            )?,
            broker: host_extension_broker.clone(),
            serial: tokio::sync::Mutex::new(()),
        },
    )?;
    let mut shutdown_source = shutdown_rx.clone();
    let source_containers = state.container_service().cloned();
    let runtime_source_task = tokio::spawn(async move {
        serve_runtime_source(
            runtime_source_listener,
            runtime_source,
            source_containers,
            async move {
                let _ = shutdown_source.changed().await;
            },
        )
        .await
    });
    let mut shutdown_binding = shutdown_rx.clone();
    let binding_storage = storage.clone();
    let binding_metrics = metrics.clone();
    let binding_do_config = loaded.config.durable_objects.clone();
    let binding_queue_config = loaded.config.queues.clone();
    let binding_workflow_config = loaded.config.workflows.clone();
    let binding_service_invocations = service_invocations.clone();
    let binding_images = images.clone();
    let binding_document_parser = document_parser.clone();
    let binding_artifacts = artifact_api(
        &storage,
        &loaded.config.artifacts,
        opts.artifact_requests()?,
    )?;
    let binding_health = health.clone();
    let binding_browser = browser.clone();
    let scheduler_store_for_startup = scheduler_store.clone();
    let binding_backend_task = tokio::spawn(async move {
        serve_binding_backend_with_ai_search_and_snapshot_pins(
            binding_backend_listener,
            binding_storage,
            resource_pins,
            Some(binding_metrics),
            Some(r2_backend),
            binding_do_config,
            binding_queue_config,
            binding_workflow_config,
            Some(scheduler_store),
            binding_service_invocations,
            Some(binding_images),
            binding_document_parser,
            binding_ai_search,
            Some(binding_artifacts),
            Some(binding_health),
            binding_browser,
            async move {
                let _ = shutdown_binding.changed().await;
            },
        )
        .await
    });
    let mut shutdown_observability = shutdown_rx.clone();
    let observability_backend_service = observability.clone();
    let observability_backend_task = tokio::spawn(async move {
        serve_observability_backend(
            observability_backend_listener,
            observability_backend_service,
            async move {
                let _ = shutdown_observability.changed().await;
            },
        )
        .await
    });
    let host_extension_socket_registry = host_extension_broker.socket_registry();
    let broker = host_extension_broker.clone();
    let broker_shutdown = shutdown_rx.clone();
    let host_extension_broker_task = tokio::spawn(async move { broker.run(broker_shutdown).await });
    let directory_services = vec![
        DirectoryServicePath::local("do-storage", &durable_object_storage)?,
        DirectoryServicePath::cache_dir(&workerd_cache_dir)?,
        DirectoryServicePath::kv_do_storage(&workerd_kv_dirs.do_storage)?,
        DirectoryServicePath::kv_blobs(&workerd_kv_dirs.blobs)?,
        DirectoryServicePath::d1_do_storage(&workerd_d1_dir)?,
        DirectoryServicePath::assets_disk(&workerd_assets_dir)?,
    ];
    #[cfg(unix)]
    let supervisor = Arc::new(WorkerdSupervisor::new_with_host_extension_broker(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: loaded.config.runtime.clone(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(runtime_lease_path),
        },
        callback_services(
            &runtime_source_addr,
            &binding_backend_addr,
            &observability_backend_addr,
        )?
        .to_vec(),
        directory_services,
        host_extension_socket_registry,
    ));
    #[cfg(windows)]
    let supervisor = Arc::new(WorkerdSupervisor::new_with_mtls(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: loaded.config.runtime.clone(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(runtime_lease_path),
        },
        callback_services(
            &runtime_source_addr,
            &binding_backend_addr,
            &observability_backend_addr,
        )?
        .to_vec(),
        directory_services,
        Some(host_extension_socket_registry),
        mtls,
    ));
    *supervisor_handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(supervisor.clone());
    let daemon_shutdown = opts.shutdown.clone().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "instance shutdown channel is missing",
        )
    })?;
    if !*daemon_shutdown.borrow() {
        let should_boot_eagerly = match loaded.config.runtime.startup_mode {
            open_compute_core::config::WorkerStartupMode::Eager => true,
            open_compute_core::config::WorkerStartupMode::Lazy => has_immediate_runtime_work(
                &storage,
                &scheduler_store_for_startup,
                &pending_cache_purges,
            )?,
        };
        if should_boot_eagerly {
            supervisor.start();
        } else {
            supervisor.mark_dormant();
        }
    }
    record(&opts, "supervisor");
    metrics.inc_start(StartResult::Success, StartStage::Supervisor);
    let (build_shutdown_tx, build_shutdown_rx) = watch::channel(*scheduler_shutdown_rx.borrow());
    let build_scheduler_task = crate::builds::scheduler::spawn_build_scheduler(
        state.clone(),
        instance_id,
        supervisor_handle,
        build_shutdown_rx,
    );
    let scheduler_task = Some(tokio::spawn(async move {
        let mut build_scheduler_task = build_scheduler_task;
        let result = scheduler_service.run(scheduler_shutdown_rx).await;
        let _ = build_shutdown_tx.send(true);
        if !build_scheduler_task.is_finished()
            && tokio::time::timeout(Duration::from_secs(10), &mut build_scheduler_task)
                .await
                .is_err()
        {
            tracing::warn!("build scheduler exceeded shutdown grace; aborting");
            build_scheduler_task.abort();
            let _ = build_scheduler_task.await;
        }
        result
    }));

    let (fatal_tx, fatal_rx) = if opts.stop_on_instance_error {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let supervisor_watch = spawn_supervisor_watch(SupervisorWatch {
        receiver: supervisor.subscribe(),
        health: health.clone(),
        metrics: metrics.clone(),
        storage: storage.clone(),
        service_invocations,
        version_pins: version_pins.clone(),
        images,
        browser: browser.clone(),
        transport,
        pending_cache_purges,
        descriptor: control_descriptor,
        diagnostics_root: loaded.config.data.path.clone(),
        supervisor: supervisor.clone(),
        control_update_tx,
        daemon_status,
        fatal_tx,
    });

    let run_err = wait_instance_and_servers(
        &health,
        &supervisor,
        supervisor_watch,
        browser,
        daemon_shutdown,
        shutdown_rx,
        fatal_rx,
        route_lease,
        shutdown_tx,
        scheduler_shutdown_tx,
        runtime_source_task,
        binding_backend_task,
        observability_backend_task,
        host_extension_broker_task,
        control_task,
        maintenance_task,
        scheduler_task,
    )
    .await;
    drop(cache);
    drop(store);
    drop(storage);
    match run_err {
        None => Ok(()),
        Some(err) => Err(err),
    }
}

struct SupervisorWatch {
    receiver: watch::Receiver<open_compute_runtime::supervisor::SupervisorSnapshot>,
    health: HealthCoordinator,
    metrics: Arc<MetricsRegistry>,
    storage: Arc<PlatformStorage>,
    service_invocations: Arc<ServiceInvocationRegistry>,
    version_pins: VersionPins,
    images: Arc<ImageBindingService>,
    browser: Option<Arc<crate::browser::BrowserService>>,
    transport: WorkerdTransport,
    pending_cache_purges: Vec<(InstanceId, open_compute_core::WorkerId)>,
    descriptor: Option<crate::instance_control::GenerationDescriptor>,
    diagnostics_root: std::path::PathBuf,
    supervisor: Arc<WorkerdSupervisor>,
    control_update_tx: Option<mpsc::UnboundedSender<crate::instance_control::GenerationDescriptor>>,
    daemon_status: Option<(daemon_control::DaemonApi, InstanceId)>,
    fatal_tx: Option<tokio::sync::oneshot::Sender<PlatformError>>,
}

fn spawn_supervisor_watch(mut watch: SupervisorWatch) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut generation_resources = RuntimeGenerationResources::new(
            watch.service_invocations.as_ref().clone(),
            watch.version_pins.clone(),
        );
        let mut recorded_startup_id = None;
        loop {
            let snapshot = watch.receiver.borrow().clone();
            if let (Some(startup_id), Some(exit), Some(diagnostics)) = (
                snapshot.last_exit_startup_id,
                snapshot.last_exit.as_ref(),
                watch.supervisor.last_diagnostics(),
            ) && recorded_startup_id != Some(startup_id)
            {
                let timestamp_ms = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .and_then(|duration| i64::try_from(duration.as_millis()).ok())
                    .unwrap_or(i64::MAX);
                let mut deployments = watch.version_pins.active_deployments();
                deployments.sort_unstable_by_key(ToString::to_string);
                deployments.dedup();
                let attribution = if exit.code_name != ErrorCode::RuntimeExitedInFlight.as_str() {
                    "not_applicable"
                } else if let [deployment_id] = deployments.as_slice() {
                    match WorkerRepository::new(watch.storage.db()).quarantine_active_deployment(
                        *deployment_id,
                        "RUNTIME_UNEXPECTED_EXIT",
                        RequestId::generate(),
                        timestamp_ms,
                    ) {
                        Ok(true) => "deployment_quarantined",
                        Ok(false) => "attribution_stale",
                        Err(error) => {
                            tracing::error!(
                                code = error.code().as_str(),
                                "failed to quarantine attributed deployment"
                            );
                            "attribution_failed"
                        }
                    }
                } else if deployments.len() > 1 {
                    "attribution_ambiguous"
                } else {
                    "unattributed"
                };
                if let Err(error) = crate::runtime_diagnostics::record(
                    &watch.diagnostics_root,
                    timestamp_ms,
                    startup_id,
                    exit,
                    &diagnostics,
                    attribution,
                ) {
                    tracing::error!(
                        code = error.code().as_str(),
                        "failed to persist workerd incident diagnostics"
                    );
                } else {
                    recorded_startup_id = Some(startup_id);
                }
            }
            watch.metrics.observe_supervisor(&snapshot);
            let generation_update = generation_resources.observe(&snapshot);
            if snapshot.state == SupervisorState::Running && !watch.pending_cache_purges.is_empty()
            {
                let mut remaining = Vec::new();
                for (purge_instance, purge_worker) in watch.pending_cache_purges.drain(..) {
                    if let Err(error) = watch
                        .transport
                        .purge_worker_cache(purge_instance, purge_worker)
                        .await
                    {
                        tracing::warn!(
                            code = error.code().as_str(),
                            "failed to purge recovered force-deleted Worker cache via runtime bridge"
                        );
                        remaining.push((purge_instance, purge_worker));
                    }
                }
                watch.pending_cache_purges = remaining;
            }
            if snapshot.state == SupervisorState::Running
                && generation_update.child_changed
                && DurableObjectRepository::new(&watch.storage)
                    .count_live_objects()
                    .is_ok_and(|count| count > 0)
            {
                watch
                    .metrics
                    .inc_do_facet_reload(DoFacetReloadReason::Restart);
            }
            if generation_update.resources_cleared {
                if let Some(browser) = &watch.browser
                    && let Err(error) = browser.invalidate_sessions().await
                {
                    tracing::error!(
                        code = error.code().as_str(),
                        "failed to fence browser sessions after runtime generation transition"
                    );
                }
                watch.metrics.set_service_invocation_counts(0, 0, 0);
                if let Err(error) = watch.images.clear_sessions() {
                    tracing::error!(
                        code = error.code().as_str(),
                        "failed to clear image sessions after runtime generation transition"
                    );
                }
            }
            if let Err(error) = watch.health.apply_supervisor(&snapshot) {
                tracing::error!(
                    code = error.code().as_str(),
                    "runtime health transition failed"
                );
            }
            if let Some((api, id)) = &watch.daemon_status {
                match snapshot.state {
                    SupervisorState::Dormant | SupervisorState::Running => {
                        let _ = api.mark(id, "running", None);
                    }
                    SupervisorState::Failed => {
                        let _ = api.mark(id, "failed", Some(ErrorCode::RuntimeUnavailable));
                    }
                    _ => {}
                }
            }
            if let (Some(base), Some(tx)) = (&watch.descriptor, &watch.control_update_tx) {
                let mut descriptor = base.clone();
                descriptor.readiness = match snapshot.state {
                    SupervisorState::Dormant | SupervisorState::Running => "ready",
                    SupervisorState::BackingOff => "degraded",
                    SupervisorState::Failed => "failed",
                    _ => "starting",
                }
                .to_owned();
                descriptor.published_at = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .and_then(|duration| u64::try_from(duration.as_millis()).ok())
                    .unwrap_or(u64::MAX);
                let _ = tx.send(descriptor);
            }
            if snapshot.state == SupervisorState::Failed
                && let Some(tx) = watch.fatal_tx.take()
            {
                let _ = tx.send(PlatformError::new(
                    ErrorCode::RuntimeUnavailable,
                    "runtime supervisor failed after exhausting retries",
                ));
            }
            if watch.receiver.changed().await.is_err() {
                break;
            }
        }
    })
}

fn has_immediate_runtime_work(
    storage: &PlatformStorage,
    scheduler_store: &open_compute_storage::scheduler::SchedulerStore,
    pending_cache_purges: &[(InstanceId, open_compute_core::WorkerId)],
) -> Result<bool, PlatformError> {
    if !pending_cache_purges.is_empty() {
        return Ok(true);
    }
    if !DurableObjectRepository::new(storage)
        .pending_alarm_repairs(None, 1)?
        .is_empty()
    {
        return Ok(true);
    }
    let now_ms = open_compute_core::wall_time_ms();
    let alarm = scheduler_store.workload_summary(now_ms)?;
    if alarm.ready > 0 || alarm.claimed > 0 {
        return Ok(true);
    }
    let queue_consumer = scheduler_store.queue_consumer_workload_summary(now_ms)?;
    if queue_consumer.ready > 0 || queue_consumer.claimed > 0 {
        return Ok(true);
    }
    let cron = scheduler_store.cron_workload_summary(now_ms)?;
    if cron.ready > 0 || cron.claimed > 0 {
        return Ok(true);
    }
    let workflow = scheduler_store.workflow_workload_summary(now_ms)?;
    Ok(workflow.ready > 0 || workflow.claimed > 0)
}

fn artifact_api(
    storage: &Arc<PlatformStorage>,
    config: &open_compute_core::ArtifactsConfig,
    requests: Arc<Semaphore>,
) -> Result<Arc<crate::artifact_api::ArtifactApiState>, PlatformError> {
    crate::artifact_api::ArtifactApiState::new(Arc::clone(storage), config.clone(), requests)
        .map(Arc::new)
}

#[cfg(unix)]
fn callback_services(
    runtime_source_addr: &std::path::Path,
    binding_backend_addr: &std::path::Path,
    observability_backend_addr: &std::path::Path,
) -> Result<[ExternalServiceAddress; 3], PlatformError> {
    Ok([
        ExternalServiceAddress::unix("runtime-source", runtime_source_addr)?,
        ExternalServiceAddress::unix("binding-backend", binding_backend_addr)?,
        ExternalServiceAddress::unix("observability-backend", observability_backend_addr)?,
    ])
}

#[cfg(windows)]
fn callback_services(
    runtime_source_addr: &SocketAddr,
    binding_backend_addr: &SocketAddr,
    observability_backend_addr: &SocketAddr,
) -> Result<[ExternalServiceAddress; 3], PlatformError> {
    Ok([
        ExternalServiceAddress::loopback_https(
            "runtime-source",
            *runtime_source_addr,
            open_compute_runtime::mtls::RUNTIME_SOURCE_DNS_SAN,
        )?,
        ExternalServiceAddress::loopback_https(
            "binding-backend",
            *binding_backend_addr,
            open_compute_runtime::mtls::BINDING_BACKEND_DNS_SAN,
        )?,
        ExternalServiceAddress::loopback_https(
            "observability-backend",
            *observability_backend_addr,
            open_compute_runtime::mtls::OBSERVABILITY_BACKEND_DNS_SAN,
        )?,
    ])
}
