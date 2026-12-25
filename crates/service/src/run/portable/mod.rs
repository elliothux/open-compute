//! Standalone foreground `ocd portable` runtime isolated to one private root.

use super::{
    DaemonArtifactsConfig, DaemonLock, DaemonMetricsConfig, RunInner, http, join_listener,
    run_inner,
};
use open_compute_core::config::SecretReference;
use open_compute_core::{DaemonServerConfig, ErrorCode, PlatformError};
use root::EphemeralRunGuard;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};

mod config;
mod ready;
mod root;
mod stdin_watch;

const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Parsed CLI options for `ocd portable`.
#[derive(Clone, Debug)]
pub(crate) struct PortableArgs {
    /// Absolute private root path.
    pub(crate) data_dir: PathBuf,
    /// Loopback bind literal (`127.0.0.1:<port>` or `[::1]:<port>`).
    pub(crate) listen: String,
    /// Shut down gracefully when the stdin pipe reaches EOF.
    pub(crate) lifetime_stdin: bool,
}

/// Run one standalone foreground instance until stopped by signal, stdin EOF, or fatal failure.
pub(crate) async fn run_portable(
    args: PortableArgs,
    stdout: &mut impl Write,
) -> Result<(), PlatformError> {
    let listen_addr = root::validate_listen(&args.listen)?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Validate and arm stdin watching before touching the root directory or starting tasks.
    let stdin_guard = stdin_watch::start_if_enabled(args.lifetime_stdin, shutdown_tx.clone())?;
    let signal_task = spawn_stop_signal_watcher(shutdown_tx.clone());

    let result = run_portable_with_shutdown(args, listen_addr, stdout, shutdown_rx).await;

    let _ = shutdown_tx.send(true);
    signal_task.abort();
    drop(stdin_guard);
    result
}

async fn run_portable_with_shutdown(
    args: PortableArgs,
    listen_addr: SocketAddr,
    stdout: &mut impl Write,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), PlatformError> {
    let canonical_root = root::preflight_root(&args.data_dir)?;
    root::ensure_root_exists_private(&canonical_root)?;
    let _daemon_lock = DaemonLock::acquire(&canonical_root)?;
    let mut ephemeral_guard = EphemeralRunGuard::new(&canonical_root);

    // Bind and retain the loopback listener before initializing storage or rotating credentials.
    let public_listener = http::bind(listen_addr).await?;
    let bound_addr = public_listener.local_addr().map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "failed to inspect portable listener address",
        )
    })?;
    let origin = format_origin(bound_addr);
    let api_base_url = format!("{origin}/client/v4");

    let prepared = root::prepare_locked_root(&canonical_root, &mut ephemeral_guard)?;
    let mut loaded = prepared.loaded;
    loaded.config.artifacts.public_origin = origin.clone();
    loaded.config.observability.external_control_origin = origin.clone();

    let cache_dir = canonical_root.join("cache");
    let shared_package = tokio::task::spawn_blocking(move || {
        open_compute_runtime::materialize_embedded_runtime(&cache_dir)
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "portable runtime materialization task failed",
        )
    })??;

    let daemon_artifacts = DaemonArtifactsConfig::default();
    let daemon_metrics = DaemonMetricsConfig::default();
    let daemon_server = DaemonServerConfig {
        public_bind: bound_addr.to_string(),
        admin_bind: None,
        admin_auth: SecretReference {
            env: None,
            file: Some(prepared.admin_token_path),
        },
    };
    let routes = http::SharedRoutes::new(None, daemon_metrics.max_series);
    let (http_shutdown_tx, mut http_shutdown_rx) = watch::channel(false);
    let (instance_shutdown_tx, instance_shutdown_rx) = watch::channel(false);
    let (instance_done_tx, mut instance_done_rx) = watch::channel(false);

    let router = routes.router(true, bound_addr.port());
    let mut http_task = tokio::spawn(async move {
        http::serve_until_bounded(
            public_listener,
            router,
            async move {
                if !*http_shutdown_rx.borrow() {
                    let _ = http_shutdown_rx.changed().await;
                }
            },
            HTTP_DRAIN_TIMEOUT,
        )
        .await
    });

    let opts = RunInner {
        daemon_server,
        daemon_gateway: None,
        daemon_external_ingress: None,
        daemon_artifacts,
        daemon_metrics,
        shared_package: Some(shared_package),
        artifact_requests: Some(Arc::new(Semaphore::new(
            DaemonArtifactsConfig::default().max_concurrent_requests as usize,
        ))),
        scope: None,
        runtime_sockets_dir: Some(canonical_root.join("run")),
        expected_instance_id: Some(prepared.instance_id),
        shutdown: Some(instance_shutdown_rx),
        dashboard_auth: Some(routes.dashboard_auth()),
        shared_routes: Some(routes.clone()),
        shared_public_addr: Some(bound_addr),
        shared_admin_addr: None,
        stop_on_instance_error: true,
        instance_registry: None,
        ..RunInner::default()
    };

    let mut instance_task = tokio::spawn(async move {
        let outcome = run_inner(loaded, opts).await;
        let _ = instance_done_tx.send(true);
        outcome
    });

    let mut run_result = Ok(());
    let mut http_joined = false;
    let mut instance_joined = false;
    let ready_result = ready::wait_until_ready(
        &routes,
        prepared.instance_id,
        &api_base_url,
        &prepared.deployer_token,
        &mut shutdown_rx,
        &mut instance_done_rx,
        ready::READY_BUDGET,
    )
    .await;

    let mut ready_synthetic_err = false;
    match ready_result {
        Ok(()) if !*shutdown_rx.borrow() && !*instance_done_rx.borrow() => {
            if let Err(err) =
                ready::emit_ready(stdout, prepared.instance_id, &api_base_url, &origin)
            {
                run_result = Err(err);
            } else {
                tokio::select! {
                    _ = async {
                        if !*shutdown_rx.borrow() {
                            let _ = shutdown_rx.changed().await;
                        }
                    } => {}
                    res = &mut http_task => {
                        http_joined = true;
                        run_result = Err(res.map_or_else(
                            |_| PlatformError::new(ErrorCode::ConfigInvalid, "portable listener failed"),
                            |inner| join_listener(Ok(inner)),
                        ));
                    }
                    res = &mut instance_task => {
                        instance_joined = true;
                        run_result = flatten_instance_result(res);
                    }
                }
            }
        }
        Ok(()) => {}
        Err(err) => {
            ready_synthetic_err = matches!(
                err.code(),
                ErrorCode::PlatformUnavailable | ErrorCode::RuntimeUnavailable
            );
            run_result = Err(err);
        }
    }

    // Unified shutdown: stop accepting -> bounded HTTP drain -> stop instance -> remove tokens -> drop lock last.
    let _ = http_shutdown_tx.send(true);
    if !http_joined
        && let Err(err) = http_task.await.unwrap_or_else(|_| {
            Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "portable listener task failed",
            ))
        })
        && run_result.is_ok()
    {
        run_result = Err(err);
    }

    let _ = instance_shutdown_tx.send(true);
    if !instance_joined {
        let outcome = flatten_instance_result(instance_task.await);
        if let Err(err) = outcome
            && (run_result.is_ok() || ready_synthetic_err)
        {
            run_result = Err(err);
        }
    }

    drop(ephemeral_guard);
    drop(_daemon_lock);
    run_result
}

fn format_origin(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("http://[{}]:{}", v6.ip(), v6.port()),
    }
}

fn flatten_instance_result(
    res: Result<Result<(), PlatformError>, tokio::task::JoinError>,
) -> Result<(), PlatformError> {
    match res {
        Ok(inner) => inner,
        Err(_) => Err(PlatformError::new(
            ErrorCode::RuntimeUnavailable,
            "portable instance task failed",
        )),
    }
}

fn spawn_stop_signal_watcher(shutdown_tx: watch::Sender<bool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sigint = signal(SignalKind::interrupt()).ok();
            tokio::select! {
                _ = async {
                    match sigterm.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match sigint.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
            let _ = shutdown_tx.send(true);
        }
        #[cfg(windows)]
        {
            let mut ctrl_c = tokio::signal::windows::ctrl_c().ok();
            let mut ctrl_break = tokio::signal::windows::ctrl_break().ok();
            let mut ctrl_close = tokio::signal::windows::ctrl_close().ok();
            let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown().ok();
            tokio::select! {
                _ = async {
                    match ctrl_c.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match ctrl_break.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match ctrl_close.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match ctrl_shutdown.as_mut() {
                        Some(sig) => { sig.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
            let _ = shutdown_tx.send(true);
        }
    })
}

#[cfg(test)]
mod tests;
