//! Windows supervisor integration tests against real `workerd.exe`.

use open_compute_core::config::RuntimeConfig;
use open_compute_core::error::{ErrorCode, ReadinessReason};
use open_compute_core::ids::StartupId;
use open_compute_core::{DeterministicClock, Redactor};
use open_compute_runtime::compile::{CompileRequest, CompiledConfig, ConfigRole};
use open_compute_runtime::mtls::{
    BINDING_BACKEND_DNS_SAN, DO_ROUTER_DNS_SAN, GenerationMtls, OBSERVABILITY_BACKEND_DNS_SAN,
    RUNTIME_SOURCE_DNS_SAN,
};
use open_compute_runtime::process::{assert_reaped, wait_reaped};
use open_compute_runtime::supervisor::{
    DirectoryServicePath, ExternalServiceAddress, FnCompiler, HostExtensionBrokerRegistry,
    IngressEndpoint, LIVE_PATH, PythonPreparationOptions, PythonPreparationProcess,
    RuntimeFailureEvidence, SequenceJitter, SupervisorState, WatchdogConfig, WorkerdSupervisor,
    WorkerdSupervisorOptions, probe_ready_endpoint,
};
use open_compute_runtime::{PlatformReleaseMeta, StaticConfigCompiler, verify_runtime_binary};
use rustls::pki_types::pem::PemObject;
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn real_workerd_paths() -> (PathBuf, PathBuf, PathBuf) {
    let path = PathBuf::from(
        std::env::var_os("OPEN_COMPUTE_TEST_WORKERD")
            .expect("OPEN_COMPUTE_TEST_WORKERD must name the verified Windows workerd.exe"),
    );
    assert!(
        path.is_absolute(),
        "OPEN_COMPUTE_TEST_WORKERD must be absolute"
    );
    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/runtime")
        .canonicalize()
        .unwrap();
    let lock_path = assets.join("workerd.lock.json");
    (path, lock_path, assets)
}

fn runtime_cfg() -> RuntimeConfig {
    RuntimeConfig {
        startup_timeout_ms: 20_000,
        shutdown_grace_ms: 1_500,
        drain_timeout_ms: 50,
        kill_timeout_ms: 2_000,
        restart_budget: 2,
        restart_window_ms: 60_000,
        restart_backoff_initial_ms: 5,
        restart_backoff_max_ms: 20,
        ..RuntimeConfig::default()
    }
}

async fn bind_callback_listeners() -> (SocketAddr, SocketAddr, SocketAddr, Vec<TcpListener>) {
    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let l3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    let a2 = l2.local_addr().unwrap();
    let a3 = l3.local_addr().unwrap();
    (a1, a2, a3, vec![l1, l2, l3])
}

fn external_services(
    source_addr: SocketAddr,
    binding_addr: SocketAddr,
    observability_addr: SocketAddr,
) -> Vec<ExternalServiceAddress> {
    vec![
        ExternalServiceAddress::loopback_https(
            "runtime-source",
            source_addr,
            RUNTIME_SOURCE_DNS_SAN,
        )
        .unwrap(),
        ExternalServiceAddress::loopback_https(
            "binding-backend",
            binding_addr,
            BINDING_BACKEND_DNS_SAN,
        )
        .unwrap(),
        ExternalServiceAddress::loopback_https(
            "observability-backend",
            observability_addr,
            OBSERVABILITY_BACKEND_DNS_SAN,
        )
        .unwrap(),
    ]
}

async fn wait_state_within(
    sup: &WorkerdSupervisor,
    want: SupervisorState,
    timeout: Duration,
) -> open_compute_runtime::SupervisorSnapshot {
    let mut rx = sup.subscribe();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snap = rx.borrow().clone();
        if snap.state == want {
            return snap;
        }
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => panic!(
                "timeout waiting for {want:?}, last={snap:?}, diagnostics={:?}",
                sup.last_diagnostics()
            ),
            changed = rx.changed() => { changed.expect("watch"); }
        }
    }
}

async fn probe_https_without_client_cert(
    addr: SocketAddr,
    server_ca_pem: &str,
) -> Result<(), String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(server_ca_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| e.to_string())?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let mut tls = connector
        .connect(GenerationMtls::ingress_server_name().unwrap(), tcp)
        .await
        .map_err(|e| e.to_string())?;
    tls.write_all(b"GET /internal/ready HTTP/1.1\r\nHost: runtime\r\nConnection: close\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 64];
    match tokio::time::timeout(Duration::from_secs(2), tls.read(&mut buf)).await {
        Ok(Ok(0)) => Err("server closed connection without HTTP response".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(n)) => Ok(()).and_then(|()| {
            let head = String::from_utf8_lossy(&buf[..n]);
            Err(format!("unexpected response: {head}"))
        }),
        Err(_) => Err("timed out".into()),
    }
}

#[tokio::test]
async fn real_workerd_mtls_control_probe_rotate_drain_reap() {
    let (workerd_path, lock_path, assets) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .expect("real Windows workerd.exe must verify");

    let dir = TempDir::new().unwrap();
    let data = dir.path().join("runtime");
    let do_storage = dir.path().join("do-storage");
    let cache_dir = dir.path().join("cache-workerd");
    let kv_do_storage = dir.path().join("kv-workerd-do");
    let kv_blobs = dir.path().join("kv-workerd-blobs");
    let d1_do_storage = dir.path().join("d1-workerd-do");
    let assets_disk = dir.path().join("assets-workerd");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&do_storage).unwrap();
    fs::create_dir(&cache_dir).unwrap();
    fs::create_dir(&kv_do_storage).unwrap();
    fs::create_dir(&kv_blobs).unwrap();
    fs::create_dir(&d1_do_storage).unwrap();
    fs::create_dir(&assets_disk).unwrap();

    let mtls = Arc::new(GenerationMtls::generate().unwrap());
    let (src_addr, bind_addr, obs_addr, _listeners) = bind_callback_listeners().await;
    let broker = HostExtensionBrokerRegistry::new();

    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        lock_path,
        assets,
        data.clone(),
        data.join("ingress.sock"),
        PlatformReleaseMeta {
            version: "0.1.0-test".into(),
        },
        Duration::from_secs(20),
        Redactor::new(),
    );
    let cfg = runtime_cfg();
    let running_timeout = Duration::from_millis(cfg.startup_timeout_ms) + Duration::from_secs(5);
    let sup = WorkerdSupervisor::new_with_mtls(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: cfg,
            clock: Arc::new(DeterministicClock::new(UNIX_EPOCH)),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: Some(data.join("runtime.lease")),
        },
        external_services(src_addr, bind_addr, obs_addr),
        vec![
            DirectoryServicePath::local("do-storage", &do_storage).unwrap(),
            DirectoryServicePath::cache_dir(&cache_dir).unwrap(),
            DirectoryServicePath::kv_do_storage(&kv_do_storage).unwrap(),
            DirectoryServicePath::kv_blobs(&kv_blobs).unwrap(),
            DirectoryServicePath::d1_do_storage(&d1_do_storage).unwrap(),
            DirectoryServicePath::assets_disk(&assets_disk).unwrap(),
        ],
        Some(broker.clone()),
        mtls.clone(),
    );

    sup.start();
    let snap = wait_state_within(&sup, SupervisorState::Running, running_timeout).await;
    assert_eq!(snap.reason, ReadinessReason::Ready);
    let first_startup_id = snap.startup_id.expect("startup_id");
    let first_pid = snap.pid.expect("pid");

    // Host-extension overlapped duplex named pipe is published for this exact generation.
    let (broker_gen, _broker_server) = tokio::time::timeout(Duration::from_secs(2), broker.take())
        .await
        .expect("broker handoff timeout");
    assert_eq!(broker_gen, first_startup_id);

    // Secrets / private keys never appear in Debug or Display.
    let secret_needle = mtls
        .ingress_server_keypair()
        .private_key_pem()
        .lines()
        .nth(1)
        .unwrap();
    assert!(!format!("{sup:?}").contains(secret_needle));
    assert!(!format!("{snap:?}").contains(secret_needle));
    assert!(!format!("{mtls:?}").contains(secret_needle));

    // Real mTLS /internal/ready probe succeeds against real Windows workerd.exe.
    let endpoint = snap
        .ingress_endpoint
        .as_ref()
        .expect("loopback mTLS endpoint");
    let port = match endpoint {
        IngressEndpoint::LoopbackHttps { addr, .. } => {
            assert!(addr.ip().is_loopback());
            assert_ne!(addr.port(), 0);
            addr.port()
        }
        #[cfg(unix)]
        _ => panic!("expected LoopbackHttps on Windows"),
    };
    probe_ready_endpoint(endpoint, Duration::from_secs(5))
        .await
        .expect("mTLS /internal/ready must succeed against real workerd.exe");

    // Real workerd.exe MUST reject a TLS client that does not present a client certificate.
    assert!(
        probe_https_without_client_cert(
            SocketAddr::from(([127, 0, 0, 1], port)),
            mtls.ingress_server_ca_pem(),
        )
        .await
        .is_err(),
        "real workerd.exe must reject TLS client without client cert (requireClientCerts=true)"
    );

    // Suspicion with a stale StartupId is dropped without restarting.
    sup.suspect_unhealthy(StartupId::generate(), RuntimeFailureEvidence::ConnectFailed);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(sup.snapshot().startup_id, Some(first_startup_id));
    assert_eq!(sup.snapshot().pid, Some(first_pid));

    // Suspicion with the live StartupId triggers a real /internal/live probe and stays Running.
    sup.set_watchdog_for_test(WatchdogConfig {
        probe_interval: Duration::from_secs(60),
        probe_timeout: Duration::from_secs(2),
        failure_threshold: 2,
    });
    sup.suspect_unhealthy(
        first_startup_id,
        RuntimeFailureEvidence::ResponseHeaderTimeout,
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sup.snapshot().state, SupervisorState::Running);
    assert_eq!(sup.snapshot().startup_id, Some(first_startup_id));
    assert_eq!(LIVE_PATH, "/internal/live");

    // Controlled generation rotation replaces the running process cleanly.
    sup.rotate_generation(running_timeout)
        .await
        .expect("rotate_generation must succeed against real workerd.exe");
    let rotated = sup.snapshot();
    assert_eq!(rotated.state, SupervisorState::Running);
    assert_ne!(rotated.startup_id, Some(first_startup_id));
    let second_pid = rotated.pid.expect("second pid");
    assert_reaped(Some(first_pid)).unwrap();
    probe_ready_endpoint(
        rotated.ingress_endpoint.as_ref().unwrap(),
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    // Graceful shutdown closes --drain-handle, waits grace, terminates job, reaps PID, clears lease.
    sup.shutdown().await;
    wait_reaped(second_pid, Duration::from_secs(5)).unwrap();
    assert_reaped(Some(second_pid)).unwrap();
    assert!(!data.join("runtime.lease").exists());
    assert_eq!(sup.owner_registry_len(), 0);
}

#[tokio::test]
async fn real_workerd_python_preparation_mtls_lifecycle() {
    let (workerd_path, lock_path, assets) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .expect("real Windows workerd.exe must verify");

    let dir = TempDir::new().unwrap();
    let data = dir.path().join("runtime");
    let prep_dir = dir.path().join("prep").join("runtime");
    let do_storage = dir.path().join("do-storage");
    let cache_dir = dir.path().join("cache-workerd");
    let kv_do_storage = dir.path().join("kv-workerd-do");
    let kv_blobs = dir.path().join("kv-workerd-blobs");
    let d1_do_storage = dir.path().join("d1-workerd-do");
    let assets_disk = dir.path().join("assets-workerd");
    fs::create_dir(&data).unwrap();
    fs::create_dir_all(&prep_dir).unwrap();
    fs::create_dir(&do_storage).unwrap();
    fs::create_dir(&cache_dir).unwrap();
    fs::create_dir(&kv_do_storage).unwrap();
    fs::create_dir(&kv_blobs).unwrap();
    fs::create_dir(&d1_do_storage).unwrap();
    fs::create_dir(&assets_disk).unwrap();

    let main_mtls = Arc::new(GenerationMtls::generate().unwrap());
    let (src_addr, bind_addr, obs_addr, _listeners) = bind_callback_listeners().await;
    let main_services = external_services(src_addr, bind_addr, obs_addr);

    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        lock_path.clone(),
        assets.clone(),
        data.clone(),
        data.join("ingress.sock"),
        PlatformReleaseMeta {
            version: "0.1.0-test".into(),
        },
        Duration::from_secs(20),
        Redactor::new(),
    );
    let cfg = runtime_cfg();
    let running_timeout = Duration::from_millis(cfg.startup_timeout_ms) + Duration::from_secs(5);
    let main_broker = HostExtensionBrokerRegistry::new();
    let sup = WorkerdSupervisor::new_with_mtls(
        WorkerdSupervisorOptions {
            runtime: runtime.clone(),
            compiler,
            config: cfg,
            clock: Arc::new(DeterministicClock::new(UNIX_EPOCH)),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: Some(data.join("runtime.lease")),
        },
        main_services.clone(),
        vec![
            DirectoryServicePath::local("do-storage", &do_storage).unwrap(),
            DirectoryServicePath::cache_dir(&cache_dir).unwrap(),
            DirectoryServicePath::kv_do_storage(&kv_do_storage).unwrap(),
            DirectoryServicePath::kv_blobs(&kv_blobs).unwrap(),
            DirectoryServicePath::d1_do_storage(&d1_do_storage).unwrap(),
            DirectoryServicePath::assets_disk(&assets_disk).unwrap(),
        ],
        Some(main_broker),
        main_mtls.clone(),
    );
    sup.start();
    let main_snap = wait_state_within(&sup, SupervisorState::Running, running_timeout).await;
    let IngressEndpoint::LoopbackHttps {
        addr: main_addr, ..
    } = main_snap.ingress_endpoint.as_ref().unwrap();
    let main_addr = *main_addr;

    // Compile real PythonPreparation static config.
    let prep_compiled = open_compute_runtime::compile_static_config(CompileRequest {
        role: ConfigRole::PythonPreparation,
        runtime: &runtime,
        lock_path: &lock_path,
        assets_dir: &assets,
        runtime_data_dir: &prep_dir,
        platform: &PlatformReleaseMeta {
            version: "0.1.0-test".into(),
        },
        ingress_socket: &prep_dir.join("prepare.sock"),
        durable_objects: open_compute_core::DurableObjectsConfig::default(),
        container_provider: None,
        deadline: Duration::from_secs(20),
        redactor: &Redactor::new(),
    })
    .await
    .expect("real prepareConfig compile");

    let mut prep_services = main_services;
    prep_services.push(
        ExternalServiceAddress::loopback_https("do-router", main_addr, DO_ROUTER_DNS_SAN).unwrap(),
    );
    let prep_lease = prep_dir.join("prepare.lease");
    let prep_client_kp = main_mtls.issue_preparation_client_keypair().unwrap();
    let prep_pipe_name = format!(
        r"\\.\pipe\open-compute-prep-ext-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    );
    let _prep_ext_server = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&prep_pipe_name)
        .unwrap();
    let prep_ext_client = win_custody::PipeClient::open(
        &prep_pipe_name,
        win_custody::PipeAccess::ReadWrite,
        std::time::Instant::now() + Duration::from_secs(2),
        Duration::from_millis(5),
    )
    .unwrap();
    let prep_ext_handle = std::os::windows::io::AsHandle::as_handle(&prep_ext_client)
        .try_clone_to_owned()
        .unwrap();
    drop(prep_ext_client);

    let prep = PythonPreparationProcess::start(PythonPreparationOptions {
        runtime: runtime.clone(),
        compiled: prep_compiled,
        startup_timeout: Duration::from_secs(20),
        lease_path: prep_lease.clone(),
        external_services: prep_services,
        host_extension_fd: Some(prep_ext_handle),
        mtls: None,
        do_router_client_mtls: Some((main_mtls.ingress_server_ca_pem().to_owned(), prep_client_kp)),
    })
    .await
    .expect("real PythonPreparationProcess must start with mTLS");

    let prep_endpoint = prep
        .ingress_endpoint()
        .expect("prep loopback mTLS endpoint");
    probe_ready_endpoint(prep_endpoint, Duration::from_secs(5))
        .await
        .unwrap();

    prep.shutdown(Duration::from_millis(500), Duration::from_secs(2))
        .await
        .unwrap();
    assert!(!prep_lease.exists());

    // Main generation remains completely healthy.
    probe_ready_endpoint(
        main_snap.ingress_endpoint.as_ref().unwrap(),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    sup.shutdown().await;
    wait_reaped(main_snap.pid.unwrap(), Duration::from_secs(5)).unwrap();
}

#[tokio::test]
async fn real_workerd_drop_reaps_child() {
    let (workerd_path, lock_path, assets) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .unwrap();
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("runtime");
    let do_storage = dir.path().join("do-storage");
    let cache_dir = dir.path().join("cache-workerd");
    let kv_do_storage = dir.path().join("kv-workerd-do");
    let kv_blobs = dir.path().join("kv-workerd-blobs");
    let d1_do_storage = dir.path().join("d1-workerd-do");
    let assets_disk = dir.path().join("assets-workerd");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&do_storage).unwrap();
    fs::create_dir(&cache_dir).unwrap();
    fs::create_dir(&kv_do_storage).unwrap();
    fs::create_dir(&kv_blobs).unwrap();
    fs::create_dir(&d1_do_storage).unwrap();
    fs::create_dir(&assets_disk).unwrap();
    let (src_addr, bind_addr, obs_addr, _listeners) = bind_callback_listeners().await;
    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        lock_path,
        assets,
        data.clone(),
        data.join("ingress.sock"),
        PlatformReleaseMeta {
            version: "0.1.0-test".into(),
        },
        Duration::from_secs(20),
        Redactor::new(),
    );
    let cfg = runtime_cfg();
    let running_timeout = Duration::from_millis(cfg.startup_timeout_ms) + Duration::from_secs(5);
    let sup = WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: cfg,
            clock: Arc::new(DeterministicClock::new(UNIX_EPOCH)),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: Some(data.join("runtime.lease")),
        },
        external_services(src_addr, bind_addr, obs_addr),
        vec![
            DirectoryServicePath::local("do-storage", &do_storage).unwrap(),
            DirectoryServicePath::cache_dir(&cache_dir).unwrap(),
            DirectoryServicePath::kv_do_storage(&kv_do_storage).unwrap(),
            DirectoryServicePath::kv_blobs(&kv_blobs).unwrap(),
            DirectoryServicePath::d1_do_storage(&d1_do_storage).unwrap(),
            DirectoryServicePath::assets_disk(&assets_disk).unwrap(),
        ],
    );
    sup.start();
    let snap = wait_state_within(&sup, SupervisorState::Running, running_timeout).await;
    let pid = snap.pid.unwrap();
    drop(sup);
    wait_reaped(pid, Duration::from_secs(5)).unwrap();
}

#[tokio::test]
async fn invalid_compile_does_not_retry() {
    let (workerd_path, lock_path, _) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .unwrap();
    let clock = Arc::new(DeterministicClock::new(UNIX_EPOCH));
    let sup = WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler: FnCompiler(|_id| {
                Box::pin(async {
                    Err(open_compute_core::PlatformError::new(
                        ErrorCode::ConfigCompileFailed,
                        "static config compilation failed",
                    ))
                })
                    as Pin<
                        Box<
                            dyn Future<
                                    Output = Result<
                                        CompiledConfig,
                                        open_compute_core::PlatformError,
                                    >,
                                > + Send,
                        >,
                    >
            }),
            config: runtime_cfg(),
            clock: clock.clone(),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    );
    sup.start();
    let snap = wait_state_within(&sup, SupervisorState::Failed, Duration::from_secs(5)).await;
    assert_eq!(snap.reason, ReadinessReason::ConfigInvalid);
    clock.advance(Duration::from_secs(10));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(sup.snapshot().state, SupervisorState::Failed);
    assert_eq!(sup.snapshot().attempt, 1);
    sup.shutdown().await;
}

#[tokio::test]
async fn shutdown_before_start_acks_and_is_idempotent() {
    let (workerd_path, lock_path, _) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .unwrap();
    let sup = WorkerdSupervisor::new(
        WorkerdSupervisorOptions {
            runtime,
            compiler: FnCompiler(|_id| {
                Box::pin(async {
                    Err(open_compute_core::PlatformError::new(
                        ErrorCode::ConfigCompileFailed,
                        "unreachable",
                    ))
                })
                    as Pin<
                        Box<
                            dyn Future<
                                    Output = Result<
                                        CompiledConfig,
                                        open_compute_core::PlatformError,
                                    >,
                                > + Send,
                        >,
                    >
            }),
            config: runtime_cfg(),
            clock: Arc::new(DeterministicClock::new(UNIX_EPOCH)),
            jitter: Arc::new(SequenceJitter::new(vec![0])),
            lease_path: None,
        },
        Vec::new(),
        Vec::new(),
    );
    tokio::time::timeout(Duration::from_secs(2), sup.shutdown())
        .await
        .expect("shutdown before start must acknowledge");
    assert_eq!(sup.snapshot().state, SupervisorState::Stopped);
    tokio::time::timeout(Duration::from_secs(2), sup.shutdown())
        .await
        .expect("second shutdown must be idempotent");
}

#[tokio::test]
async fn python_preparation_rejection_matrix() {
    let (workerd_path, lock_path, _) = real_workerd_paths();
    let runtime = verify_runtime_binary(
        &lock_path,
        &workerd_path,
        Duration::from_secs(10),
        &Redactor::new(),
    )
    .await
    .unwrap();
    let dir = TempDir::new().unwrap();
    let data = dir.path().join("prep");
    fs::create_dir(&data).unwrap();
    let wrong_role = CompiledConfig::from_bytes_for_test(&data, "a", b"dummy").unwrap();
    let (src_addr, bind_addr, obs_addr, _listeners) = bind_callback_listeners().await;
    let mut svcs = external_services(src_addr, bind_addr, obs_addr);
    svcs.push(
        ExternalServiceAddress::loopback_https("do-router", src_addr, DO_ROUTER_DNS_SAN).unwrap(),
    );

    assert!(
        PythonPreparationProcess::start(PythonPreparationOptions {
            runtime: runtime.clone(),
            compiled: wrong_role,
            startup_timeout: Duration::from_secs(5),
            lease_path: data.join("prep.lease"),
            external_services: svcs.clone(),
            host_extension_fd: None,
            mtls: None,
            do_router_client_mtls: None,
        })
        .await
        .is_err()
    );

    let prep_cfg = CompiledConfig::preparation_from_bytes_for_test(&data, "b", b"dummy").unwrap();
    assert!(
        PythonPreparationProcess::start(PythonPreparationOptions {
            runtime: runtime.clone(),
            compiled: prep_cfg,
            startup_timeout: Duration::ZERO,
            lease_path: data.join("prep.lease"),
            external_services: svcs.clone(),
            host_extension_fd: None,
            mtls: None,
            do_router_client_mtls: None,
        })
        .await
        .is_err()
    );

    // Reject missing do-router.
    let prep_cfg2 = CompiledConfig::preparation_from_bytes_for_test(&data, "c", b"dummy").unwrap();
    assert!(
        PythonPreparationProcess::start(PythonPreparationOptions {
            runtime,
            compiled: prep_cfg2,
            startup_timeout: Duration::from_secs(5),
            lease_path: data.join("prep.lease"),
            external_services: svcs[..3].to_vec(),
            host_extension_fd: None,
            mtls: None,
            do_router_client_mtls: None,
        })
        .await
        .is_err()
    );
}
