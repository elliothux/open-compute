//! One runtime compile, spawn, and readiness attempt.

use super::*;

pub(super) struct ChildStartOptions {
    pub(super) runtime: VerifiedRuntime,
    pub(super) startup: Duration,
    pub(super) owners: OwnerRegistry,
    pub(super) external_services: Arc<[ExternalServiceAddress]>,
    pub(super) directory_services: Arc<[DirectoryServicePath]>,
    pub(super) lease_path: Option<PathBuf>,
    pub(super) host_extension_fd: Option<host_extensions::BrokerChildHandle>,
    #[cfg(windows)]
    pub(super) host_extension_publish: Option<(HostExtensionBrokerRegistry, StartupId)>,
    #[cfg(windows)]
    pub(super) mtls: Arc<crate::mtls::GenerationMtls>,
    #[cfg(windows)]
    pub(super) do_router_client_mtls: Option<(String, crate::mtls::PemKeypair)>,
}

pub(super) async fn run_attempt(
    compiler: Arc<dyn ConfigCompiler>,
    startup_id: StartupId,
    options: ChildStartOptions,
    mut cancel: oneshot::Receiver<()>,
) -> AttemptOutcome {
    let compiled = tokio::select! {
        biased;
        _ = &mut cancel => return AttemptOutcome::Cancelled,
        compiled = compiler.compile(startup_id) => compiled,
    };
    let compiled = match compiled {
        Ok(c) => c,
        Err(err) => {
            return AttemptOutcome::Failed(SpawnFailure {
                error: err,
                pid: None,
                pgid: None,
                completion: None,
            });
        }
    };
    spawn_ready(options, compiled, cancel).await
}

pub(super) async fn spawn_ready(
    options: ChildStartOptions,
    compiled: CompiledConfig,
    mut cancel: oneshot::Receiver<()>,
) -> AttemptOutcome {
    let ChildStartOptions {
        runtime,
        startup,
        owners,
        external_services,
        directory_services,
        lease_path,
        host_extension_fd,
        #[cfg(windows)]
        host_extension_publish,
        #[cfg(windows)]
        mtls,
        #[cfg(windows)]
        do_router_client_mtls,
    } = options;
    let runtime_spawn = runtime.clone();
    let owners_spawn = owners.clone();
    let spawn_lease_path = lease_path.clone();
    #[cfg(windows)]
    let publish_for_clear = host_extension_publish.clone();
    let spawn_task = tokio::task::spawn_blocking(move || {
        spawn_child(&SpawnRequest {
            runtime: &runtime_spawn,
            compiled: &compiled,
            owners: &owners_spawn,
            external_services: &external_services,
            directory_services: &directory_services,
            lease_path: spawn_lease_path.as_deref(),
            host_extension_fd: host_extension_fd.as_ref(),
            #[cfg(windows)]
            host_extension_publish: host_extension_publish.as_ref(),
            #[cfg(windows)]
            mtls,
            #[cfg(windows)]
            do_router_client_mtls,
        })
    });
    tokio::pin!(spawn_task);
    let mut cancel_pending = false;
    let spawned = loop {
        tokio::select! {
            biased;
            _ = &mut cancel, if !cancel_pending => {
                cancel_pending = true;
            }
            spawned = &mut spawn_task => break spawned,
        }
    };
    let mut live = match spawned {
        Ok(Ok(live)) => live,
        Ok(Err(fail)) => {
            #[cfg(windows)]
            if let Some((registry, generation)) = publish_for_clear {
                registry.clear_process(generation);
            }
            return AttemptOutcome::Failed(fail);
        }
        Err(_) => {
            #[cfg(windows)]
            if let Some((registry, generation)) = publish_for_clear {
                registry.clear_process(generation);
            }
            return AttemptOutcome::Failed(SpawnFailure {
                error: PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "runtime spawn task ended without a result",
                ),
                pid: None,
                pgid: None,
                completion: None,
            });
        }
    };
    if cancel_pending {
        let pid = live.pid();
        live.shutdown(Duration::from_millis(0), Duration::from_secs(2))
            .await;
        clear_attempt_lease_if_reaped(lease_path.as_deref(), pid);
        return AttemptOutcome::Cancelled;
    }

    tokio::select! {
        biased;
        _ = &mut cancel => {
            let pid = live.pid();
            live.shutdown(Duration::from_millis(0), Duration::from_secs(2)).await;
            clear_attempt_lease_if_reaped(lease_path.as_deref(), pid);
            AttemptOutcome::Cancelled
        }
        ready = wait_ready(&mut live, startup) => {
            match ready {
                Ok(()) => {
                    AttemptOutcome::Ready(Box::new(live))
                }
                Err(error) => {
                    let pid = live.pid();
                    let pgid = live.pgid();
                    let completion = live.shutdown(Duration::from_millis(0), Duration::from_secs(2)).await;
                    clear_attempt_lease_if_reaped(lease_path.as_deref(), pid);
                    AttemptOutcome::Failed(SpawnFailure {
                        error,
                        pid: Some(pid),
                        pgid: Some(pgid),
                        completion: Some(completion),
                    })
                }
            }
        }
    }
}

fn clear_attempt_lease_if_reaped(lease_path: Option<&Path>, pid: i32) {
    if wait_reaped(pid, Duration::from_secs(2)).is_ok()
        && let Some(path) = lease_path
    {
        let _ = clear_lease(path);
    }
}
