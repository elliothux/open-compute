//! Windows runtime spawner using `win-custody` Job Objects, explicit handle lists,
//! `--control-handle`, `--drain-handle`, optional `--host-extension-handle`, and
//! in-memory Cap'n Proto loopback mTLS config injection.

use crate::capnp_inject::{DoRouterClientMtls, ExternalHttpsInjection, inject_loopback_mtls};
use crate::compile::CompiledConfig;
use crate::fsutil::create_dir_secure;
use crate::lease::{clear_lease, write_lease};
use crate::lock::RuntimeLock;
use crate::mtls::GenerationMtls;
use crate::process::{assert_reaped, exec_image_for_windows, windows_minimal_env};
use crate::supervisor::control::ControlParser;
use crate::supervisor::logs::LogCollector;
use crate::supervisor::owner::{ChildHandle, OwnerCompletion, OwnerRegistry};
use crate::supervisor::probe::probe_ready_endpoint;
use crate::supervisor::{
    DirectoryServicePath, ExternalServiceAddress, HostExtensionBrokerRegistry, IngressEndpoint,
};
use crate::verify::VerifiedRuntime;
use open_compute_core::{ErrorCode, PlatformError};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::windows::io::OwnedHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use win_custody::{Job, JobLimits, Launch, anonymous_pipe};

/// Fixed argv template for the default Windows `workerd serve --binary -` composition.
#[must_use]
pub fn serve_argv(lock: &RuntimeLock) -> Vec<String> {
    serve_argv_with_handles(lock, None, &[], 0, 0, Some(0))
}

pub(crate) fn serve_argv_with_handles(
    lock: &RuntimeLock,
    pyodide_bundle_cache_dir: Option<&str>,
    directory_services: &[DirectoryServicePath],
    control_handle: usize,
    drain_handle: usize,
    host_extension_handle: Option<usize>,
) -> Vec<String> {
    let mut args = vec!["serve".to_owned(), "--binary".to_owned(), "-".to_owned()];
    args.extend(lock.process_flags.iter().cloned());
    if let Some(path) = pyodide_bundle_cache_dir {
        args.push("--pyodide-bundle-disk-cache-dir".to_owned());
        args.push(path.to_owned());
    }
    args.push(format!("--control-handle={control_handle}"));
    args.push(format!("--drain-handle={drain_handle}"));
    if let Some(ext) = host_extension_handle {
        args.push(format!("--host-extension-handle={ext}"));
    }
    for service in directory_services {
        args.push(format!(
            "--directory-path={}={}",
            service.name,
            service.path.display()
        ));
    }
    args
}

pub(crate) enum ControlChunk {
    Bytes(Vec<u8>),
    Eof,
    Error,
}

/// A spawned Windows runtime whose Job Object and drain pipe are owned by [`ChildHandle`].
pub(crate) struct LiveRuntime {
    pub handle: ChildHandle,
    pub socket_path: PathBuf,
    pub ingress_endpoint: Option<IngressEndpoint>,
    pub mtls: Arc<GenerationMtls>,
    pub control_rx: mpsc::UnboundedReceiver<ControlChunk>,
    pub stdin_error: Arc<AtomicBool>,
    pub parser: ControlParser,
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub stdout: LogCollector,
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub stderr: LogCollector,
    pub config_digest: String,
    _image: crate::process::ExecImage,
}

impl LiveRuntime {
    pub(crate) fn pid(&self) -> i32 {
        self.handle.pid
    }

    pub(crate) fn pgid(&self) -> i32 {
        self.handle.pgid
    }

    pub(crate) async fn shutdown(self, grace: Duration, kill_after: Duration) -> OwnerCompletion {
        let LiveRuntime {
            handle,
            _image: image,
            ..
        } = self;
        let completion = handle.shutdown(grace, kill_after).await;
        drop(image);
        completion
    }
}

pub(crate) struct SpawnRequest<'a> {
    pub runtime: &'a VerifiedRuntime,
    pub compiled: &'a CompiledConfig,
    pub owners: &'a OwnerRegistry,
    pub external_services: &'a [ExternalServiceAddress],
    pub directory_services: &'a [DirectoryServicePath],
    pub lease_path: Option<&'a Path>,
    pub host_extension_fd: Option<&'a OwnedHandle>,
    pub host_extension_publish:
        Option<&'a (HostExtensionBrokerRegistry, open_compute_core::StartupId)>,
    pub mtls: Arc<GenerationMtls>,
    pub do_router_client_mtls: Option<(String, crate::mtls::PemKeypair)>,
}

pub(crate) struct SpawnFailure {
    pub error: PlatformError,
    pub pid: Option<i32>,
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub pgid: Option<i32>,
    pub completion: Option<OwnerCompletion>,
}

impl SpawnFailure {
    fn without_child(error: PlatformError) -> Self {
        Self {
            error,
            pid: None,
            pgid: None,
            completion: None,
        }
    }
}

pub(crate) fn spawn_child(req: &SpawnRequest<'_>) -> Result<LiveRuntime, SpawnFailure> {
    wait_if_spawn_held();
    let static_config = req
        .compiled
        .read_bytes()
        .map_err(SpawnFailure::without_child)?;

    let mut injections = Vec::with_capacity(req.external_services.len());
    for service in req.external_services {
        match service.loopback_https_parts() {
            Some((name, addr, host)) => injections.push(ExternalHttpsInjection {
                name: name.to_owned(),
                address: addr,
                certificate_host: host.to_owned(),
            }),
            None => {
                return Err(SpawnFailure::without_child(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "Windows runtime external service must use loopback HTTPS",
                )));
            }
        }
    }
    let do_router_override =
        req.do_router_client_mtls
            .as_ref()
            .map(|(ca, kp)| DoRouterClientMtls {
                server_ca_pem: ca.as_str(),
                client_keypair: kp,
            });
    let injected_config = inject_loopback_mtls(
        &static_config,
        req.compiled.role(),
        &req.mtls,
        &injections,
        do_router_override,
    )
    .map_err(SpawnFailure::without_child)?;

    let digest = req.compiled.digest().to_owned();
    let mut live = spawn_child_inner(
        req.runtime,
        req.directory_services,
        injected_config,
        req.owners,
        req.lease_path,
        req.host_extension_fd,
        req.host_extension_publish,
        req.mtls.clone(),
    )?;
    live.config_digest = digest;
    live.socket_path = req.compiled.ingress_socket().to_owned();
    Ok(live)
}

fn spawn_child_inner(
    runtime: &VerifiedRuntime,
    directory_services: &[DirectoryServicePath],
    config: zeroize::Zeroizing<Vec<u8>>,
    owners: &OwnerRegistry,
    lease_path: Option<&Path>,
    host_extension_handle: Option<&OwnedHandle>,
    host_extension_publish: Option<&(HostExtensionBrokerRegistry, open_compute_core::StartupId)>,
    mtls: Arc<GenerationMtls>,
) -> Result<LiveRuntime, SpawnFailure> {
    #[cfg(not(any(test, feature = "test-support")))]
    if lease_path.is_none() {
        return Err(SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "runtime lease path is required for child isolation",
        )));
    }
    let image = exec_image_for_windows(
        runtime.executable_file(),
        Some(runtime.executable_path()),
        lease_path,
        None,
        false,
    )
    .map_err(SpawnFailure::without_child)?;

    let job = Job::create(&JobLimits::new().kill_on_close(true)).map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime Job Object",
        ))
    })?;

    let (stdin_child, stdin_parent) = anonymous_pipe().map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime stdin pipe",
        ))
    })?;
    let (stdout_parent, stdout_child) = anonymous_pipe().map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime stdout pipe",
        ))
    })?;
    let (stderr_parent, stderr_child) = anonymous_pipe().map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime stderr pipe",
        ))
    })?;
    let (control_parent, control_child) = anonymous_pipe().map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime control pipe",
        ))
    })?;
    let (drain_child, drain_parent) = anonymous_pipe().map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to create runtime drain pipe",
        ))
    })?;

    let mut launch = Launch::new(&image.program);
    launch
        .env_clear()
        .stdin(&stdin_child)
        .stdout(&stdout_child)
        .stderr(&stderr_child);

    for (key, val) in windows_minimal_env() {
        launch.env(key, val);
    }
    let working_dir = if let Some(path) = lease_path {
        configure_private_roots(&mut launch, path).map_err(SpawnFailure::without_child)?
    } else {
        let tmp = std::env::temp_dir();
        launch.current_dir(&tmp);
        launch.env("TEMP", &tmp);
        launch.env("TMP", &tmp);
        launch.env("TMPDIR", &tmp);
        tmp
    };

    let control_val = launch.inherit(&control_child).map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to inherit runtime control handle",
        ))
    })?;
    let drain_val = launch.inherit(&drain_child).map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to inherit runtime drain handle",
        ))
    })?;
    let host_ext_val = if let Some(ext) = host_extension_handle {
        Some(launch.inherit(ext).map_err(|_| {
            SpawnFailure::without_child(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to inherit host-extension broker handle",
            ))
        })?)
    } else {
        None
    };

    let pyodide_arg = runtime
        .pyodide_bundle_cache_dir()
        .map(|dir| pyodide_cache_arg(&working_dir, dir));
    let argv = serve_argv_with_handles(
        runtime.lock(),
        pyodide_arg.as_deref(),
        directory_services,
        control_val,
        drain_val,
        host_ext_val,
    );
    launch.args(&argv);

    let process = launch.spawn_in_job(&job).map_err(|_| {
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to spawn runtime process",
        ))
    })?;
    if let Some((registry, generation)) = host_extension_publish
        && let Ok(dup) = std::os::windows::io::AsHandle::as_handle(&process).try_clone_to_owned()
    {
        registry.publish_process(*generation, dup);
    }
    // Drop child ends immediately so pipe EOF works cleanly.
    drop(stdin_child);
    drop(stdout_child);
    drop(stderr_child);
    drop(control_child);
    drop(drain_child);

    let pid_u32 = process.pid().map_err(|_| {
        let _ = job.terminate(1);
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to read runtime process id",
        ))
    })?;
    let pid = i32::try_from(pid_u32).map_err(|_| {
        let _ = job.terminate(1);
        SpawnFailure::without_child(PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "runtime process id exceeds i32::MAX",
        ))
    })?;
    record_last_pid(pid);

    let stdout_log = LogCollector::new(None);
    let stderr_log = LogCollector::new(None);

    let handle = match ChildHandle::start_windows(
        job,
        process,
        Some(drain_parent),
        pid,
        Some(File::from(stdout_parent)),
        Some(File::from(stderr_parent)),
        stdout_log.clone(),
        stderr_log.clone(),
        owners,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            return Err(SpawnFailure {
                error,
                pid: Some(pid),
                pgid: Some(pid),
                completion: None,
            });
        }
    };

    if fail_point() == FailPoint::Pgid {
        clear_fail_point();
        let err = PlatformError::new(
            ErrorCode::RuntimeInvalid,
            "failed to verify runtime process containment",
        );
        return Err(reap_fail(handle, err, lease_path));
    }

    if let Some(path) = lease_path
        && let Err(error) = write_lease(path, pid)
    {
        return Err(reap_fail(handle, error, lease_path));
    }

    if fail_point() == FailPoint::Stdin {
        clear_fail_point();
        return Err(reap_fail(
            handle,
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to write compiled config to runtime stdin",
            ),
            lease_path,
        ));
    }

    // Write the mTLS-injected config on a dedicated thread to avoid pipe-buffer deadlock
    // for configs larger than Windows' default anonymous pipe buffer. The Zeroizing buffer
    // is zeroed and dropped immediately after write completes.
    let stdin_error = Arc::new(AtomicBool::new(false));
    let stdin_error_writer = stdin_error.clone();
    let stdin_writer = std::thread::Builder::new()
        .name("oc-rt-stdin".into())
        .spawn(move || {
            let mut pipe = File::from(stdin_parent);
            if pipe.write_all(&config).is_err() {
                stdin_error_writer.store(true, Ordering::SeqCst);
            }
            drop(pipe);
            drop(config);
        });
    if stdin_writer.is_err() {
        return Err(reap_fail(
            handle,
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to start runtime stdin writer thread",
            ),
            lease_path,
        ));
    }

    if fail_point() == FailPoint::Logs {
        clear_fail_point();
        return Err(reap_fail(
            handle,
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to start runtime log readers",
            ),
            lease_path,
        ));
    }

    if fail_point() == FailPoint::Control {
        clear_fail_point();
        return Err(reap_fail(
            handle,
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to wrap runtime control pipe",
            ),
            lease_path,
        ));
    }

    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let control_reader = std::thread::Builder::new()
        .name("oc-rt-control".into())
        .spawn(move || {
            let mut pipe = File::from(control_parent);
            let mut buf = [0u8; 1024];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => {
                        let _ = control_tx.send(ControlChunk::Eof);
                        break;
                    }
                    Ok(n) => {
                        if control_tx
                            .send(ControlChunk::Bytes(buf[..n].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                        let _ = control_tx.send(ControlChunk::Eof);
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        let _ = control_tx.send(ControlChunk::Error);
                        break;
                    }
                }
            }
        });
    if control_reader.is_err() {
        return Err(reap_fail(
            handle,
            PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to start runtime control reader thread",
            ),
            lease_path,
        ));
    }

    Ok(LiveRuntime {
        handle,
        socket_path: PathBuf::new(),
        ingress_endpoint: None,
        mtls,
        control_rx,
        stdin_error,
        parser: ControlParser::new(),
        stdout: stdout_log,
        stderr: stderr_log,
        config_digest: String::new(),
        _image: image,
    })
}

fn configure_private_roots(
    launch: &mut Launch<'_>,
    lease_path: &Path,
) -> Result<PathBuf, PlatformError> {
    let runtime = lease_path.parent().ok_or_else(|| {
        PlatformError::new(ErrorCode::PathInvalid, "runtime lease path has no parent")
    })?;
    if !lease_path.is_absolute() || runtime.file_name() != Some(std::ffi::OsStr::new("runtime")) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "runtime lease path is outside the instance runtime root",
        ));
    }
    let data = runtime.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "instance runtime root has no parent",
        )
    })?;
    let _ = crate::fsutil::open_dir(data)?;
    let tmp = data.join("tmp");
    let cache = data.join("cache");
    let appdata = data.join("appdata");
    let localappdata = data.join("localappdata");
    create_dir_secure(&tmp)?;
    create_dir_secure(&cache)?;
    create_dir_secure(&appdata)?;
    create_dir_secure(&localappdata)?;
    launch
        .current_dir(data)
        .env("HOME", data)
        .env("USERPROFILE", data)
        .env("LOCALAPPDATA", &localappdata)
        .env("APPDATA", &appdata)
        .env("XDG_CACHE_HOME", &cache)
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp);
    Ok(data.to_path_buf())
}

/// Format `--pyodide-bundle-disk-cache-dir` for `workerd` on Windows.
///
/// The pinned `workerd` resolves this flag with `kj::Path::eval` instead of
/// `evalNative`, so Windows drive-letter paths fail with an ADS colon error.
/// Pass a forward-slash path relative to the child working directory when both
/// paths share a drive or UNC share root and have no `..` components. Fall back
/// to the absolute path across drives (requires `evalNative` in `workerd`).
fn pyodide_cache_arg(cwd: &Path, cache_dir: &Path) -> String {
    relative_posix_if_same_root(cwd, cache_dir).unwrap_or_else(|| cache_dir.display().to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum WindowsRoot {
    Disk(u8),
    Unc(String, String),
}

fn split_windows_root(path: &Path) -> Option<(WindowsRoot, Vec<Component<'_>>)> {
    let mut components = path.components();
    let root = match components.next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                WindowsRoot::Disk(drive.to_ascii_uppercase())
            }
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => WindowsRoot::Unc(
                server.to_str()?.to_ascii_lowercase(),
                share.to_str()?.to_ascii_lowercase(),
            ),
            _ => return None,
        },
        _ => return None,
    };
    let mut rest = Vec::new();
    for component in components {
        match component {
            Component::RootDir | Component::CurDir => {}
            other => rest.push(other),
        }
    }
    Some((root, rest))
}

fn relative_posix_if_same_root(base: &Path, target: &Path) -> Option<String> {
    let (base_root, base_rest) = split_windows_root(base)?;
    let (target_root, target_rest) = split_windows_root(target)?;
    if base_root != target_root {
        return None;
    }
    if base_rest
        .iter()
        .any(|part| matches!(part, Component::ParentDir))
        || target_rest
            .iter()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let common = base_rest
        .iter()
        .zip(target_rest.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts = Vec::with_capacity((base_rest.len() - common) + (target_rest.len() - common));
    parts.extend(std::iter::repeat_n("..", base_rest.len() - common));
    for component in &target_rest[common..] {
        parts.push(component.as_os_str().to_str()?);
    }
    if parts.is_empty() {
        Some(".".to_owned())
    } else {
        Some(parts.join("/"))
    }
}

fn reap_fail(handle: ChildHandle, error: PlatformError, lease_path: Option<&Path>) -> SpawnFailure {
    let pid = handle.pid;
    let pgid = handle.pgid;
    let completion = handle.shutdown_blocking(Duration::from_millis(0), Duration::from_secs(2));
    if assert_reaped(Some(pid)).is_ok()
        && let Some(path) = lease_path
    {
        let _ = clear_lease(path);
    }
    SpawnFailure {
        error,
        pid: Some(pid),
        pgid: Some(pgid),
        completion: Some(completion),
    }
}

pub(crate) async fn wait_ready(
    live: &mut LiveRuntime,
    startup: Duration,
) -> Result<(), PlatformError> {
    let deadline = Instant::now() + startup;
    loop {
        if Instant::now() >= deadline {
            return Err(PlatformError::new(
                ErrorCode::RuntimeExitedBeforeReady,
                "runtime startup deadline expired",
            ));
        }
        if !live.handle.leader_alive() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeExitedBeforeReady,
                "runtime exited before becoming ready",
            ));
        }
        if live.stdin_error.load(Ordering::SeqCst) {
            return Err(PlatformError::new(
                ErrorCode::RuntimeInvalid,
                "failed to write compiled config to runtime stdin",
            ));
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Err(PlatformError::new(
                ErrorCode::RuntimeExitedBeforeReady,
                "runtime startup deadline expired",
            ));
        }
        match tokio::time::timeout(Duration::from_millis(20), live.control_rx.recv()).await {
            Ok(Some(ControlChunk::Bytes(bytes))) => live.parser.push(&bytes)?,
            Ok(Some(ControlChunk::Eof) | None) => {
                if live.parser.listen().is_none() {
                    return Err(PlatformError::new(
                        ErrorCode::RuntimeExitedBeforeReady,
                        "runtime control-handle closed before listen",
                    ));
                }
            }
            Ok(Some(ControlChunk::Error)) => {
                return Err(PlatformError::new(
                    ErrorCode::RuntimeExitedBeforeReady,
                    "failed to read runtime control-handle",
                ));
            }
            Err(_) => {}
        }
        if let Some(listen) = live.parser.listen() {
            let endpoint = IngressEndpoint::LoopbackHttps {
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, listen.port)),
                tls_client_config: live.mtls.ingress_client_config(),
                server_name: GenerationMtls::ingress_server_name()?,
            };
            let remain = deadline.saturating_duration_since(Instant::now());
            probe_ready_endpoint(&endpoint, remain).await?;
            live.ingress_endpoint = Some(endpoint);
            return Ok(());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailPoint {
    None,
    Pgid,
    Stdin,
    Control,
    Logs,
}

static FAIL_POINT: AtomicU8 = AtomicU8::new(0);

fn fail_point() -> FailPoint {
    match FAIL_POINT.load(Ordering::SeqCst) {
        1 => FailPoint::Pgid,
        2 => FailPoint::Stdin,
        3 => FailPoint::Control,
        4 => FailPoint::Logs,
        _ => FailPoint::None,
    }
}

fn clear_fail_point() {
    FAIL_POINT.store(0, Ordering::SeqCst);
}

/// Inject a post-spawn failure for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn set_spawn_fail_point(point: &'static str) {
    let v = match point {
        "pgid" => 1,
        "stdin" => 2,
        "control" => 3,
        "logs" => 4,
        _ => 0,
    };
    FAIL_POINT.store(v, Ordering::SeqCst);
}

#[cfg(any(test, feature = "test-support"))]
static LAST_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

fn record_last_pid(pid: i32) {
    #[cfg(any(test, feature = "test-support"))]
    LAST_PID.store(pid, Ordering::SeqCst);
    let _ = pid;
}

/// Last PID claimed by the owner after spawn.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn last_spawned_pid() -> Option<i32> {
    let pid = LAST_PID.load(Ordering::SeqCst);
    (pid > 0).then_some(pid)
}

struct SpawnHold {
    blocked: Mutex<bool>,
    waiting: AtomicBool,
    cv: Condvar,
}

static SPAWN_HOLD: Mutex<Option<Arc<SpawnHold>>> = Mutex::new(None);

fn wait_if_spawn_held() {
    let hold = SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(hold) = hold else {
        return;
    };
    let mut blocked = hold
        .blocked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    hold.waiting.store(true, Ordering::SeqCst);
    while *blocked {
        blocked = hold
            .cv
            .wait(blocked)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    hold.waiting.store(false, Ordering::SeqCst);
}

/// Hold the next blocking `spawn_child` until [`release_blocking_spawn`].
#[cfg(any(test, feature = "test-support"))]
pub fn hold_blocking_spawn() {
    let hold = Arc::new(SpawnHold {
        blocked: Mutex::new(true),
        waiting: AtomicBool::new(false),
        cv: Condvar::new(),
    });
    *SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hold);
}

/// Release a held blocking spawn.
#[cfg(any(test, feature = "test-support"))]
pub fn release_blocking_spawn() {
    if let Some(hold) = SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        *hold
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        hold.cv.notify_all();
    }
}

/// True while `spawn_child` is parked in the test hold.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn blocking_spawn_is_waiting() -> bool {
    SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|h| h.waiting.load(Ordering::SeqCst))
}

/// Drop any spawn hold so later tests are not blocked.
#[cfg(any(test, feature = "test-support"))]
pub fn clear_blocking_spawn_hold() {
    if let Some(hold) = SPAWN_HOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        *hold
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        hold.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::pyodide_cache_arg;
    use std::path::Path;

    #[test]
    fn pyodide_cache_arg_relativizes_same_drive_descendant() {
        let cwd = Path::new(r"C:\Users\Admin\AppData\Local\Temp\oc-diag");
        let cache = Path::new(
            r"C:\Users\Admin\AppData\Local\Temp\oc-diag\runtime\packages\abc\pyodide-bundle-cache",
        );
        assert_eq!(
            pyodide_cache_arg(cwd, cache),
            "runtime/packages/abc/pyodide-bundle-cache"
        );
    }

    #[test]
    fn pyodide_cache_arg_relativizes_same_drive_sibling_and_verbatim_prefix() {
        let cwd = Path::new(r"\\?\C:\data\instance-1");
        let cache = Path::new(r"c:\ProgramData\open-compute\cache\pyodide-bundle-cache");
        assert_eq!(
            pyodide_cache_arg(cwd, cache),
            "../../ProgramData/open-compute/cache/pyodide-bundle-cache"
        );
    }

    #[test]
    fn pyodide_cache_arg_preserves_spaces_and_unicode() {
        let cwd = Path::new(r"C:\temp\my root");
        let cache = Path::new(r"C:\temp\my root\py café\cache dir");
        assert_eq!(pyodide_cache_arg(cwd, cache), "py café/cache dir");
    }

    #[test]
    fn pyodide_cache_arg_returns_dot_when_equal() {
        let cwd = Path::new(r"C:\temp\same");
        assert_eq!(pyodide_cache_arg(cwd, cwd), ".");
    }

    #[test]
    fn pyodide_cache_arg_falls_back_across_drives() {
        let cwd = Path::new(r"C:\Users\Admin\AppData\Local\Temp\oc-diag");
        let cache = Path::new(r"D:\open-compute\cache\pyodide-bundle-cache");
        assert_eq!(
            pyodide_cache_arg(cwd, cache),
            r"D:\open-compute\cache\pyodide-bundle-cache"
        );
    }

    #[test]
    fn pyodide_cache_arg_handles_unc_shares() {
        let cwd = Path::new(r"\\SERVER\Share\data");
        let same_share = Path::new(r"\\?\UNC\server\share\cache\pyodide");
        let other_share = Path::new(r"\\SERVER\Other\cache\pyodide");
        assert_eq!(pyodide_cache_arg(cwd, same_share), "../cache/pyodide");
        assert_eq!(
            pyodide_cache_arg(cwd, other_share),
            r"\\SERVER\Other\cache\pyodide"
        );
    }

    #[test]
    fn pyodide_cache_arg_falls_back_when_parent_dir_present() {
        let cwd = Path::new(r"C:\temp\a\..\b");
        let cache = Path::new(r"C:\temp\cache");
        assert_eq!(pyodide_cache_arg(cwd, cache), r"C:\temp\cache");
    }
}
