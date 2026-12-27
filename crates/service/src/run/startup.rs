use super::*;

pub(super) struct StoredPlatform {
    pub(super) loaded: LoadedConfig,
    pub(super) opts: RunInner,
    pub(super) metrics: Arc<MetricsRegistry>,
    pub(super) health: HealthCoordinator,
    pub(super) storage: Arc<PlatformStorage>,
    pub(super) scheduler_store: Arc<open_compute_storage::scheduler::SchedulerStore>,
    pub(super) observability: Arc<ObservabilityService>,
    pub(super) local_extensions: Arc<LocalExtensionRegistry>,
}

pub(super) struct RuntimePlatform {
    pub(super) base: StoredPlatform,
    pub(super) redactor: Redactor,
    pub(super) package: open_compute_runtime::RuntimePackage,
    pub(super) runtime: open_compute_runtime::VerifiedRuntime,
    pub(super) runtime_lease_path: std::path::PathBuf,
    pub(super) durable_object_storage: std::path::PathBuf,
}

pub(super) struct ObjectPlatform {
    pub(super) base: RuntimePlatform,
    pub(super) maintenance_backend: open_compute_artifacts::ObjectBackend,
    pub(super) maintenance_object_storage: open_compute_core::ObjectStorageConfig,
    pub(super) r2_objects: R2ObjectStore,
    pub(super) ai_search_objects: AiSearchObjectStore,
    pub(super) store: ArtifactStore,
    pub(super) snapshot_pins: Arc<SnapshotPins>,
}

pub(super) struct PreparedPlatform {
    pub(super) base: ObjectPlatform,
    pub(super) cache: Arc<ArtifactCache>,
    pub(super) workerd_cache_dir: std::path::PathBuf,
    pub(super) workerd_kv_dirs: crate::workerd_kv::WorkerdKvDirs,
    pub(super) workerd_d1_dir: std::path::PathBuf,
    pub(super) workerd_assets_dir: std::path::PathBuf,
    pub(super) images: Arc<ImageBindingService>,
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
}

pub(super) async fn prepare(
    loaded: LoadedConfig,
    opts: RunInner,
) -> Result<PreparedPlatform, PlatformError> {
    let stored = open_storage(initialize(loaded, opts)?).await?;
    let runtime = verify_runtime(stored).await?;
    let objects = connect_objects(runtime).await?;
    let cached = open_cache(objects).await?;
    bind_private_runtime(cached).await
}

struct InitialPlatform {
    loaded: LoadedConfig,
    opts: RunInner,
    metrics: Arc<MetricsRegistry>,
    health: HealthCoordinator,
}

fn initialize(loaded: LoadedConfig, opts: RunInner) -> Result<InitialPlatform, PlatformError> {
    crate::operator_log::register_instance_env(&loaded.env);
    let metrics = Arc::new(MetricsRegistry::new(
        &loaded.config.metrics,
        env!("CARGO_PKG_VERSION"),
        "unknown",
    )?);
    metrics.set_object_backend(loaded.config.object_storage.kind());
    record(&opts, "config");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(&opts, FailAfter::Config, &metrics, StartStage::Config)?;
    metrics.inc_start(StartResult::Success, StartStage::Config);
    if let Ok(capabilities) = platform_capabilities(&loaded.config)
        && let Ok(release_metadata) = platform_release_metadata_from_release(capabilities.release)
    {
        metrics.set_release_identity(
            &release_metadata.release.workerd_lock_sha256,
            &release_metadata.conformance_result,
        )?;
    }
    let health = HealthCoordinator::new();
    health.set_component(
        ComponentName::Process,
        ComponentState::Healthy,
        Some(ReadinessReason::Ready),
    )?;
    Ok(InitialPlatform {
        loaded,
        opts,
        metrics,
        health,
    })
}

async fn open_storage(initial: InitialPlatform) -> Result<StoredPlatform, PlatformError> {
    let storage_started = Instant::now();
    let expected_workerd = open_compute_runtime::embedded_runtime_lock()
        .ok()
        .map(|(lock, _)| lock.expected_version_output);
    let result = tokio::task::spawn_blocking({
        let config = initial.loaded.config.clone();
        let env = initial.loaded.env.clone();
        move || {
            // Check existing DO workerd marker before storage_bootstrap runs its single
            // shared preflight_data_root + migration pass, avoiding a duplicate SQLite backup.
            if let Some(workerd_version) = expected_workerd.as_deref() {
                let marker = config.data.path.join("do").join("format.json");
                if marker.is_file()
                    && let Ok(bytes) = std::fs::read(&marker)
                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                    && let Some(inst) = value.get("instanceId").and_then(serde_json::Value::as_str)
                {
                    open_compute_storage::data_dir::inspect_durable_object_storage(
                        &config.data.path,
                        inst,
                        workerd_version,
                    )?;
                }
            }
            storage_bootstrap::bootstrap_with_env(&config, &env)
        }
    })
    .await;
    let (storage, scheduler_store) = match result {
        Ok(Ok(storage)) => storage,
        Ok(Err(error)) => return storage_failure(&initial.metrics, error),
        Err(_) => {
            return storage_failure(
                &initial.metrics,
                PlatformError::new(ErrorCode::MigrationFailed, "storage bootstrap task failed"),
            );
        }
    };
    if let Some(expected) = initial.opts.expected_instance_id
        && storage.identity().instance_id != expected
    {
        return storage_failure(
            &initial.metrics,
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "storage instance identity does not match portable metadata",
            ),
        );
    }
    let observability = open_observability(&initial, &storage)?;
    let local_extensions = Arc::new(LocalExtensionRegistry::load_with_env(
        &initial.loaded.config.extensions,
        &initial.loaded.config.private_services,
        &initial.loaded.env,
    )?);
    let workers = WorkerRepository::new(storage.db());
    for name in local_extensions.names() {
        if workers.live_worker_name_exists(name)? {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "local extension name conflicts with an existing Worker",
            ));
        }
    }
    inspect_storage(&initial, &storage, storage_started)?;
    mark_storage_healthy(&initial.health)?;
    Ok(StoredPlatform {
        loaded: initial.loaded,
        opts: initial.opts,
        metrics: initial.metrics,
        health: initial.health,
        storage,
        scheduler_store,
        observability,
        local_extensions,
    })
}

fn storage_failure<T>(metrics: &MetricsRegistry, error: PlatformError) -> Result<T, PlatformError> {
    metrics.inc_start(StartResult::Failure, StartStage::Storage);
    Err(error)
}

fn open_observability(
    initial: &InitialPlatform,
    storage: &Arc<PlatformStorage>,
) -> Result<Arc<ObservabilityService>, PlatformError> {
    let store = storage
        .data_dir()
        .ensure_observability_db()
        .and_then(|path| {
            ObservabilityStore::open(
                &path,
                storage.identity().instance_id,
                initial.loaded.config.data.sqlite_busy_timeout_ms,
                initial.loaded.config.observability.retention_ms,
                initial.loaded.config.observability.max_database_bytes,
            )
        });
    let store = Some(Arc::new(store?));
    Ok(ObservabilityService::new(
        storage.clone(),
        store,
        initial.loaded.config.observability.clone(),
        initial.metrics.clone(),
    ))
}

fn inspect_storage(
    initial: &InitialPlatform,
    storage: &Arc<PlatformStorage>,
    started: Instant,
) -> Result<(), PlatformError> {
    refresh_p1_metrics(
        storage,
        &initial.metrics,
        initial.loaded.config.hardening.emergency_reserve_bytes,
    )?;
    initial.metrics.set_schema_version(
        u64::try_from(open_compute_storage::migrations::current_schema_version()).unwrap_or(0),
    );
    load_offline_metrics_receipts(storage.data_dir(), &initial.metrics);
    update_operations_health(
        storage.data_dir(),
        initial.loaded.config.hardening.snapshot_stale_after_ms,
        &initial.health,
    )?;
    initial
        .metrics
        .observe_sqlite(SqliteOp::Open, started.elapsed());
    initial
        .metrics
        .observe_sqlite(SqliteOp::Migrate, started.elapsed());
    record(&initial.opts, "storage");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(
        &initial.opts,
        FailAfter::Storage,
        &initial.metrics,
        StartStage::Storage,
    )?;
    initial
        .metrics
        .inc_start(StartResult::Success, StartStage::Storage);
    Ok(())
}

fn mark_storage_healthy(health: &HealthCoordinator) -> Result<(), PlatformError> {
    for component in [
        ComponentName::DataDir,
        ComponentName::ControlDb,
        ComponentName::MasterKey,
        ComponentName::Scheduler,
        ComponentName::VectorizeStorage,
        ComponentName::VectorizeMutations,
        ComponentName::AiSearchStorage,
        ComponentName::AiSearchIndexing,
        ComponentName::AiModels,
    ] {
        health.set_component(
            component,
            ComponentState::Healthy,
            Some(ReadinessReason::Ready),
        )?;
    }
    Ok(())
}

#[allow(
    clippy::manual_let_else,
    reason = "test-only package materialization returns a value"
)]
async fn verify_runtime(base: StoredPlatform) -> Result<RuntimePlatform, PlatformError> {
    let mut redactor = Redactor::new();
    base.loaded.env.register_with_redactor(&mut redactor);
    let runtime_lease_path = base.storage.data_dir().runtime_dir().join("child.lease");
    let package = match base.opts.shared_package.clone() {
        Some(package) => package,
        None => {
            #[cfg(any(test, feature = "test-support"))]
            {
                let runtime_dir = base.storage.data_dir().runtime_dir();
                tokio::task::spawn_blocking(move || {
                    open_compute_runtime::materialize_embedded_runtime(&runtime_dir)
                })
                .await
                .map_err(|_| {
                    PlatformError::new(
                        ErrorCode::RuntimeInvalid,
                        "embedded runtime materialization task failed",
                    )
                })??
            }
            #[cfg(not(any(test, feature = "test-support")))]
            {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "shared runtime package is unavailable",
                ));
            }
        }
    };
    let result = package
        .verify(
            Duration::from_millis(base.loaded.config.runtime.startup_timeout_ms),
            &redactor,
            &runtime_lease_path,
        )
        .await;
    let runtime = match result {
        Ok(runtime) => runtime,
        Err(error) => {
            base.metrics
                .inc_start(StartResult::Failure, StartStage::RuntimeVerify);
            return Err(error);
        }
    };
    base.metrics.set_workerd_version(runtime.version_output())?;
    let durable_object_storage = base.storage.data_dir().prepare_durable_object_storage(
        &base.storage.identity().instance_id.to_string(),
        runtime.version_output(),
    )?;
    update_do_storage_health(
        &base.storage,
        &base.loaded.config.durable_objects,
        &base.health,
        &base.metrics,
    )?;
    record(&base.opts, "runtime_verify");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(
        &base.opts,
        FailAfter::RuntimeVerify,
        &base.metrics,
        StartStage::RuntimeVerify,
    )?;
    base.metrics
        .inc_start(StartResult::Success, StartStage::RuntimeVerify);
    Ok(RuntimePlatform {
        base,
        redactor,
        package,
        runtime,
        runtime_lease_path,
        durable_object_storage,
    })
}

async fn connect_objects(mut base: RuntimePlatform) -> Result<ObjectPlatform, PlatformError> {
    let connected = crate::object_storage::connect_object_backend_with_env(
        &base.base.loaded.config,
        base.base.storage.identity(),
        &base.base.loaded.env,
    )
    .map_err(|error| object_failure(&base.base.metrics, error))?;
    if let Some(credentials) = &connected.credentials {
        base.redactor
            .register_secret_string(credentials.access_key_id());
        base.redactor
            .register_secret_string(credentials.secret_access_key());
        crate::operator_log::register_secret(credentials.access_key_id());
        crate::operator_log::register_secret(credentials.secret_access_key());
    }
    let backend = connected.backend;
    preflight_objects(&base, &backend).await?;
    set_object_health(&base, &backend)?;
    let snapshot_pins = Arc::new(load_pins(&base, &backend).await);
    let maintenance_backend = backend.clone();
    let maintenance_object_storage = base.base.loaded.config.object_storage.clone();
    let r2_objects = R2ObjectStore::new(backend.clone());
    let ai_search_objects = AiSearchObjectStore::new(backend.clone());
    let store = ArtifactStore::new(backend);
    Ok(ObjectPlatform {
        base,
        maintenance_backend,
        maintenance_object_storage,
        r2_objects,
        ai_search_objects,
        store,
        snapshot_pins,
    })
}

fn object_failure(metrics: &MetricsRegistry, error: PlatformError) -> PlatformError {
    metrics.inc_start(StartResult::Failure, StartStage::ObjectStorage);
    error
}

async fn preflight_objects(
    base: &RuntimePlatform,
    backend: &open_compute_artifacts::ObjectBackend,
) -> Result<(), PlatformError> {
    backend
        .recover()
        .await
        .map_err(PlatformError::from)
        .map_err(|error| object_failure(&base.base.metrics, error))?;
    let outcome = preflight_object_storage(
        backend,
        base.base.storage.identity().instance_id,
        StartupId::generate(),
    )
    .await
    .map_err(|error| object_failure(&base.base.metrics, error))?;
    base.base.metrics.observe_preflight_success(&outcome);
    preflight_r2(
        backend,
        base.base.storage.identity().instance_id,
        StartupId::generate(),
    )
    .await
    .map_err(|error| object_failure(&base.base.metrics, error))?;
    base.base
        .storage
        .bind_object_authority(backend.kind(), &backend.authority_sha256())
        .map_err(|error| object_failure(&base.base.metrics, error))?;
    record(&base.base.opts, "object_storage");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(
        &base.base.opts,
        FailAfter::ObjectStorage,
        &base.base.metrics,
        StartStage::ObjectStorage,
    )?;
    base.base
        .metrics
        .inc_start(StartResult::Success, StartStage::ObjectStorage);
    Ok(())
}

fn set_object_health(
    base: &RuntimePlatform,
    backend: &open_compute_artifacts::ObjectBackend,
) -> Result<(), PlatformError> {
    let state = match &base.base.loaded.config.object_storage {
        open_compute_core::ObjectStorageConfig::Local(local) => match backend.available_bytes() {
            Ok(Some(available)) if available < local.free_space_hard_bytes => {
                return Err(PlatformError::new(
                    ErrorCode::ObjectStorageCapacity,
                    "local object authority free space is below the hard limit",
                ));
            }
            Ok(Some(available)) if available < local.free_space_soft_bytes => {
                (ComponentState::Degraded, ReadinessReason::DiskSoftLimit)
            }
            Ok(Some(_)) => (ComponentState::Healthy, ReadinessReason::Ready),
            Ok(None) | Err(_) => (
                ComponentState::Degraded,
                ReadinessReason::ObjectStorageDegraded,
            ),
        },
        open_compute_core::ObjectStorageConfig::S3(_) => {
            (ComponentState::Healthy, ReadinessReason::Ready)
        }
    };
    base.base
        .health
        .set_component(ComponentName::ObjectStorage, state.0, Some(state.1))
}

async fn load_pins(
    base: &RuntimePlatform,
    backend: &open_compute_artifacts::ObjectBackend,
) -> SnapshotPins {
    match load_snapshot_pins(
        &base.base.loaded,
        base.base.storage.identity().instance_id,
        backend.clone(),
    )
    .await
    {
        Ok(pins) => pins,
        Err(error) => {
            base.base.metrics.inc_snapshot_inspect_failure();
            tracing::warn!(
                code = error.code().as_str(),
                "Snapshot pin inventory is unavailable; immutable object GC is disabled"
            );
            SnapshotPins::Unavailable
        }
    }
}

async fn open_cache(base: ObjectPlatform) -> Result<PreparedCache, PlatformError> {
    let data_root = base.base.base.storage.data_dir().root();
    crate::workerd_cache::retire_legacy_response_cache_dirs(data_root).inspect_err(|_| {
        base.base
            .base
            .metrics
            .inc_start(StartResult::Failure, StartStage::Cache);
    })?;
    let workerd_cache_dir = crate::workerd_cache::prepare_workerd_cache_dir(data_root)
        .inspect_err(|_| {
            base.base
                .base
                .metrics
                .inc_start(StartResult::Failure, StartStage::Cache);
        })?;
    let storage_for_kv = base.base.base.storage.clone();
    let (workerd_kv_dirs, _kv_migration_summary) = tokio::task::spawn_blocking(move || {
        crate::workerd_kv::prepare_and_migrate_workerd_kv(&storage_for_kv)
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::KvUnavailable,
            "KV workerd storage migration task failed",
        )
    })
    .and_then(|res| res)
    .inspect_err(|_| {
        base.base
            .base
            .metrics
            .inc_start(StartResult::Failure, StartStage::Cache);
    })?;
    let storage_for_d1 = base.base.base.storage.clone();
    let (workerd_d1_dir, _d1_migration_summary) = tokio::task::spawn_blocking(move || {
        crate::workerd_d1::prepare_and_migrate_workerd_d1(&storage_for_d1)
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::ResourceUnavailable,
            "D1 workerd storage migration task failed",
        )
    })
    .and_then(|res| res)
    .inspect_err(|_| {
        base.base
            .base
            .metrics
            .inc_start(StartResult::Failure, StartStage::Cache);
    })?;
    let cache = ArtifactCache::open(
        base.base.base.storage.data_dir().artifact_cache_dir(),
        base.base.base.loaded.config.cache.clone(),
        StartupId::generate(),
    )
    .map(Arc::new)
    .inspect_err(|_| {
        base.base
            .base
            .metrics
            .inc_start(StartResult::Failure, StartStage::Cache);
    })?;
    let workerd_assets_dir = crate::workerd_assets::prepare_workerd_assets_dir(data_root)
        .inspect_err(|_| {
            base.base
                .base
                .metrics
                .inc_start(StartResult::Failure, StartStage::Cache);
        })?;
    crate::workerd_assets::materialize_instance_assets(
        data_root,
        &base.base.base.storage,
        &base.store,
        Some(&cache),
    )
    .await
    .inspect_err(|_| {
        base.base
            .base
            .metrics
            .inc_start(StartResult::Failure, StartStage::Cache);
    })?;
    let images = Arc::new(
        ImageBindingService::new(
            base.base.base.storage.clone(),
            base.base.base.loaded.config.images.clone(),
        )
        .with_metrics(base.base.base.metrics.clone()),
    );
    let document_parser = Arc::new(DocumentParserBindingService::new_with_env(
        base.base.base.storage.clone(),
        base.base.base.loaded.config.document_parser.clone(),
        &base.base.base.loaded.config.ai,
        &base.base.base.loaded.env,
    )?);
    base.base
        .base
        .metrics
        .set_cache(cache.total_bytes().await, cache.entry_count(), 0, 0);
    record(&base.base.base.opts, "cache");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(
        &base.base.base.opts,
        FailAfter::Cache,
        &base.base.base.metrics,
        StartStage::Cache,
    )?;
    base.base
        .base
        .metrics
        .inc_start(StartResult::Success, StartStage::Cache);
    base.base.base.health.set_component(
        ComponentName::Cache,
        ComponentState::Healthy,
        Some(ReadinessReason::Ready),
    )?;
    Ok(PreparedCache {
        base,
        cache,
        workerd_cache_dir,
        workerd_kv_dirs,
        workerd_d1_dir,
        workerd_assets_dir,
        images,
        document_parser,
    })
}

struct PreparedCache {
    base: ObjectPlatform,
    cache: Arc<ArtifactCache>,
    workerd_cache_dir: std::path::PathBuf,
    workerd_kv_dirs: crate::workerd_kv::WorkerdKvDirs,
    workerd_d1_dir: std::path::PathBuf,
    workerd_assets_dir: std::path::PathBuf,
    images: Arc<ImageBindingService>,
    document_parser: Arc<DocumentParserBindingService>,
}

async fn bind_private_runtime(base: PreparedCache) -> Result<PreparedPlatform, PlatformError> {
    let platform = &base.base.base.base;
    let sockets = if let Some(dir) = &platform.opts.runtime_sockets_dir {
        open_compute_storage::fs::ensure_dir_secure(dir)?;
        dir.clone()
    } else {
        let scope = platform
            .opts
            .scope
            .ok_or_else(|| PlatformError::new(ErrorCode::ConfigInvalid, "OCD scope is missing"))?;
        let run_root = platform
            .opts
            .instance_registry
            .as_ref()
            .map(|registry| registry.root_for(scope).join("run"));
        crate::instance_control::runtime_dir_for(
            scope,
            &platform.storage.identity().instance_id,
            run_root.as_deref(),
        )?
    };
    #[cfg(unix)]
    let (
        runtime_source_listener,
        runtime_source_addr,
        binding_backend_listener,
        binding_backend_addr,
        observability_backend_listener,
        observability_backend_addr,
    ) = {
        // Validate the longest named socket before acquiring any listener.
        open_compute_runtime::validate_socket_path(&sockets.join("observability.sock"))?;
        let runtime_source_addr = sockets.join("source.sock");
        let binding_backend_addr = sockets.join("bindings.sock");
        let observability_backend_addr = sockets.join("observability.sock");
        let runtime_source_listener = bind_runtime_source(&runtime_source_addr).await?;
        let binding_backend_listener = bind_binding_backend(&binding_backend_addr).await?;
        let observability_backend_listener =
            bind_observability_backend(&observability_backend_addr).await?;
        (
            runtime_source_listener,
            runtime_source_addr,
            binding_backend_listener,
            binding_backend_addr,
            observability_backend_listener,
            observability_backend_addr,
        )
    };
    #[cfg(windows)]
    let (
        mtls,
        runtime_source_listener,
        runtime_source_addr,
        binding_backend_listener,
        binding_backend_addr,
        observability_backend_listener,
        observability_backend_addr,
    ) = {
        let mtls = Arc::new(open_compute_runtime::mtls::GenerationMtls::generate()?);
        let runtime_source_listener =
            http::LoopbackMtlsListener::bind(mtls.callback_server_config_runtime_source())?;
        let runtime_source_addr = runtime_source_listener.local_addr();
        let binding_backend_listener =
            http::LoopbackMtlsListener::bind(mtls.callback_server_config_binding_backend())?;
        let binding_backend_addr = binding_backend_listener.local_addr();
        let observability_backend_listener =
            http::LoopbackMtlsListener::bind(mtls.callback_server_config_observability_backend())?;
        let observability_backend_addr = observability_backend_listener.local_addr();
        (
            mtls,
            runtime_source_listener,
            runtime_source_addr,
            binding_backend_listener,
            binding_backend_addr,
            observability_backend_listener,
            observability_backend_addr,
        )
    };
    let compiler = StaticConfigCompiler::new(
        base.base.base.runtime.clone(),
        base.base.base.package.lock_path(),
        base.base.base.package.assets_dir(),
        base.base.base.base.storage.data_dir().runtime_dir(),
        sockets.join("ingress.sock"),
        PlatformReleaseMeta {
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
        Duration::from_millis(base.base.base.base.loaded.config.runtime.startup_timeout_ms),
        base.base.base.redactor.clone(),
    )
    .with_durable_objects_config(base.base.base.base.loaded.config.durable_objects.clone());
    record(&base.base.base.base.opts, "compile");
    #[cfg(any(test, feature = "test-support"))]
    fail_after(
        &base.base.base.base.opts,
        FailAfter::Compile,
        &base.base.base.base.metrics,
        StartStage::Compile,
    )?;
    base.base
        .base
        .base
        .metrics
        .inc_start(StartResult::Success, StartStage::Compile);
    Ok(PreparedPlatform {
        base: base.base,
        cache: base.cache,
        workerd_cache_dir: base.workerd_cache_dir,
        workerd_kv_dirs: base.workerd_kv_dirs,
        workerd_d1_dir: base.workerd_d1_dir,
        workerd_assets_dir: base.workerd_assets_dir,
        images: base.images,
        document_parser: base.document_parser,
        runtime_source_listener,
        runtime_source_addr,
        binding_backend_listener,
        binding_backend_addr,
        observability_backend_listener,
        observability_backend_addr,
        #[cfg(windows)]
        mtls,
        compiler,
    })
}
