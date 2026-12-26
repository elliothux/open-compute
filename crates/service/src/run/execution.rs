use super::*;

mod bound;
mod composition;
use super::startup::PreparedPlatform;

pub(super) async fn run_prepared(prepared: PreparedPlatform) -> Result<(), PlatformError> {
    serve(Box::pin(composition::compose(prepared)).await?).await
}

#[cfg(unix)]
fn spawn_instance_control(
    mut control: crate::instance_control::InstanceControl,
    mut updates: mpsc::UnboundedReceiver<crate::instance_control::GenerationDescriptor>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<Result<(), PlatformError>> {
    tokio::spawn(async move {
        let mut updates_open = true;
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                update = updates.recv(), if updates_open => {
                    if let Some(descriptor) = update {
                        control.update_descriptor(descriptor)?;
                    } else {
                        updates_open = false;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => control.poll_once()?,
            }
        }
        Ok(())
    })
}

#[cfg(windows)]
fn spawn_instance_control(
    mut control: crate::instance_control::InstanceControl,
    mut updates: mpsc::UnboundedReceiver<crate::instance_control::GenerationDescriptor>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<Result<(), PlatformError>> {
    tokio::spawn(async move {
        let mut updates_open = true;
        loop {
            let stream = tokio::select! {
                _ = shutdown.changed() => break,
                update = updates.recv(), if updates_open => {
                    if let Some(descriptor) = update {
                        control.update_descriptor(descriptor)?;
                    } else {
                        updates_open = false;
                    }
                    continue;
                }
                result = control.accept_stream() => result?,
            };
            control.serve_stream(stream).await?;
            if *shutdown.borrow() {
                break;
            }
        }
        Ok(())
    })
}

#[cfg(feature = "test-support")]
fn with_test_runtime_restart(
    state: HttpState,
    supervisor_handle: &Arc<Mutex<Option<Arc<WorkerdSupervisor>>>>,
) -> HttpState {
    let supervisor_for_restart = supervisor_handle.clone();
    state.with_test_runtime_restart(Arc::new(move || {
        let Ok(supervisor) = supervisor_for_restart.lock() else {
            return false;
        };
        let Some(supervisor) = supervisor.as_ref() else {
            return false;
        };
        supervisor.force_restart_for_test();
        true
    }))
}

async fn run_container_maintenance(
    service: Option<Arc<crate::ContainerService>>,
    transport: WorkerdTransport,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), PlatformError> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let Some(service) = service else {
        let _ = shutdown.changed().await;
        return Ok(());
    };
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            _ = interval.tick() => {
                tokio::select! {
                    _ = shutdown.changed() => return Ok(()),
                    result = service.reconcile_rollouts(&transport) => if let Err(error) = result {
                        tracing::warn!(error_code = ?error.code(), "Container reconciliation failed");
                    },
                }
            }
        }
    }
}

async fn serve(composed: composition::ComposedPlatform) -> Result<(), PlatformError> {
    let composition::ComposedPlatform {
        loaded,
        opts,
        metrics,
        health,
        storage,
        scheduler_store,
        observability,
        cache,
        workerd_cache_dir,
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
        d1_backend,
        maintenance_do_lifecycle,
        binding_executor,
        binding_ai_search,
        generation_startup_id,
        dashboard_auth,
        state,
    } = composed;

    #[cfg(feature = "test-support")]
    let state = with_test_runtime_restart(state, &supervisor_handle);

    let state = state
        .with_local_origin_addr(public_addr)
        .with_control_origin_addr(admin_addr.unwrap_or(public_addr))
        .with_external_ingress(
            loaded
                .config
                .external_ingress
                .as_ref()
                .map_or_default(|external| external.hostnames.clone()),
            opts.external_ingress_bound.clone(),
        );
    record(&opts, "listen");
    #[cfg(any(test, feature = "test-support"))]
    if let Err(err) = fail_after(&opts, FailAfter::Listen, &metrics, StartStage::Listen) {
        drop(cache);
        drop(store);
        drop(storage);
        return Err(err);
    }
    metrics.inc_start(StartResult::Success, StartStage::Listen);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (scheduler_shutdown_tx, scheduler_shutdown_rx) = watch::channel(false);

    let instance_id = storage.identity().instance_id;
    if let Some(api) = &opts.daemon_api {
        api.register_cache(instance_id, &cache, &storage)?;
    }
    let state = match (&loaded.config.public_gateway, &opts.gateway_pids) {
        (Some(_), Some((child_pid, qualified_pid))) => {
            state.with_public_gateway_process(child_pid.clone(), qualified_pid.clone())
        }
        (Some(_), None) => {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "public domain requires the shared Gateway",
            ));
        }
        (None, _) => state,
    };
    let (control_descriptor, control_update_tx, control_task) =
        if opts.runtime_sockets_dir.is_some() {
            (None, None, None)
        } else {
            let control_scope = opts.scope.ok_or_else(|| {
                PlatformError::new(ErrorCode::ConfigInvalid, "OCD scope is missing")
            })?;
            let scoped_run_root = opts
                .instance_registry
                .as_ref()
                .map(|registry| registry.root_for(control_scope).join("run"));
            let control_root = crate::instance_control::runtime_dir_for(
                control_scope,
                &instance_id,
                scoped_run_root.as_deref(),
            )?;
            let public_bound = Some(public_addr.to_string());
            let admin_bound = admin_addr.map(|addr| addr.to_string());
            let control_descriptor = crate::instance_control::build_descriptor(
                &instance_id,
                &loaded.path,
                generation_startup_id,
                env!("CARGO_PKG_VERSION"),
                control_scope,
                public_bound,
                admin_bound,
                "starting",
                SystemTime::now(),
            )?;
            let instance_control = crate::instance_control::InstanceControl::publish(
                &control_root,
                control_descriptor.clone(),
                shutdown_tx.clone(),
                dashboard_auth,
                loaded.config.dashboard.enabled,
            )?;
            let (control_update_tx, control_update_rx) = mpsc::unbounded_channel();
            let control_task =
                spawn_instance_control(instance_control, control_update_rx, shutdown_rx.clone());
            (
                Some(control_descriptor),
                Some(control_update_tx),
                Some(control_task),
            )
        };
    let mut shutdown_maintenance = shutdown_rx.clone();
    let maintenance_storage = storage.clone();
    let maintenance_store = store.clone();
    let maintenance_cache = cache.clone();
    let maintenance_transport = transport.clone();
    let maintenance_config = loaded.config.workers.clone();
    let maintenance_kv_config = loaded.config.kv.clone();
    let maintenance_r2_config = loaded.config.r2.clone();
    let maintenance_do_config = loaded.config.durable_objects.clone();
    let maintenance_snapshot_stale_after_ms = loaded.config.hardening.snapshot_stale_after_ms;
    let maintenance_emergency_reserve_bytes = loaded.config.hardening.emergency_reserve_bytes;
    let maintenance_r2_objects = r2_objects;
    let maintenance_health = health.clone();
    let maintenance_pins = version_pins.clone();
    let maintenance_resource_pins = resource_pins.clone();
    let maintenance_metrics = metrics.clone();
    let maintenance_snapshot_pins = snapshot_pins.clone();
    let containers = state.container_service().cloned();
    let container_shutdown = shutdown_rx.clone();
    let container_transport = transport.clone();
    let maintenance_task = tokio::spawn(async move {
        let products = async move {
            let mut r2_maintenance = R2Maintenance::default();
            let mut interval = tokio::time::interval(Duration::from_millis(
                maintenance_config.artifact_gc_interval_ms,
            ));
            loop {
                tokio::select! {
                    _ = shutdown_maintenance.changed() => return Ok(()),
                    _ = interval.tick() => {
                        run_worker_maintenance(
                            &maintenance_storage,
                            &maintenance_store,
                            &maintenance_cache,
                            &maintenance_transport,
                            &maintenance_pins,
                            &maintenance_config,
                            &maintenance_snapshot_pins,
                            &maintenance_metrics,
                        ).await;
                        run_kv_maintenance(
                            &maintenance_storage,
                            &maintenance_resource_pins,
                            &maintenance_kv_config,
                            &maintenance_metrics,
                        ).await;
                        r2_maintenance.run(
                            &maintenance_storage,
                            &maintenance_r2_objects,
                            &maintenance_resource_pins,
                            &maintenance_r2_config,
                            &maintenance_health,
                        ).await;
                        let _ = update_local_object_storage_health(
                            &maintenance_backend,
                            &maintenance_object_storage,
                            &maintenance_health,
                        );
                        let _ = update_do_storage_health(
                            &maintenance_storage,
                            &maintenance_do_config,
                            &maintenance_health,
                            &maintenance_metrics,
                        );
                        let _ = update_operations_health(
                            maintenance_storage.data_dir(),
                            maintenance_snapshot_stale_after_ms,
                            &maintenance_health,
                        );
                        if let Err(error) = refresh_p1_metrics(
                            &maintenance_storage,
                            &maintenance_metrics,
                            maintenance_emergency_reserve_bytes,
                        ) {
                            tracing::warn!(
                                code = error.code().as_str(),
                                "P1 disk and resource metrics refresh failed"
                            );
                        }
                        let _ = maintenance_do_lifecycle.reconcile_pending().await;
                    }
                }
            }
        };
        tokio::select! {
            result = products => result,
            result = run_container_maintenance(containers, container_transport, container_shutdown) => result,
        }
    });
    let shared_routes = opts
        .shared_routes
        .clone()
        .ok_or_else(|| PlatformError::new(ErrorCode::ConfigInvalid, "shared routes are missing"))?;
    bound::run(bound::BoundPlatform {
        loaded,
        opts,
        metrics,
        health,
        storage,
        scheduler_store,
        observability,
        cache,
        workerd_cache_dir,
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
        d1_backend,
        binding_executor,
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
    })
    .await
}

#[cfg(test)]
mod container_maintenance_tests {
    use super::*;

    fn test_transport() -> WorkerdTransport {
        WorkerdTransport::new(Arc::new(Mutex::new(None)))
    }

    #[tokio::test]
    async fn container_maintenance_observes_existing_shutdown() {
        let (_sender, receiver) = watch::channel(true);
        tokio::time::timeout(
            Duration::from_secs(1),
            run_container_maintenance(None, test_transport(), receiver),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn container_maintenance_waits_for_shutdown_without_provider() {
        let (sender, receiver) = watch::channel(false);
        let task = tokio::spawn(run_container_maintenance(None, test_transport(), receiver));
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        sender.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
