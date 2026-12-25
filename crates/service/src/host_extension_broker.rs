//! Private generation broker for local native-extension session sockets.

use crate::local_extensions::LocalExtensionRegistry;
use crate::service_invocations::ServiceInvocationRegistry;
use open_compute_core::{ErrorCode, PlatformError, Redactor};
use open_compute_runtime::{
    HostExtensionBrokerRegistry, PersistentHostProcess, PersistentHostProcessSpec,
};
use rand::TryRngCore as _;
#[cfg(unix)]
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(unix)]
use std::io::IoSlice;
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
#[cfg(windows)]
use std::os::windows::io::{AsHandle, IntoRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt as _;
#[cfg(windows)]
use tokio::io::AsyncWriteExt as _;
#[cfg(unix)]
use tokio::io::Interest;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::{Mutex, watch};

const REQUEST_MAGIC: &[u8; 4] = b"OCH1";
#[cfg(unix)]
const PROVIDER_ATTACH: &[u8; 4] = b"OCP2";
#[cfg(windows)]
const PROVIDER_ATTACH_WIN: &[u8; 4] = b"OCPW";
#[cfg(windows)]
const RESPONSE_MAGIC_WIN: &[u8; 4] = b"OCHW";
#[cfg(windows)]
const WIN_WIRE_VERSION: u8 = 1;
const ATTACH_NONCE_BYTES: usize = 16;
const MAX_SESSION_IDENTITY: usize = 128;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
const PROVIDER_STOP_GRACE: Duration = Duration::from_secs(2);
const PROVIDER_KILL_AFTER: Duration = Duration::from_secs(2);
const MAX_PROVIDER_FAILURES: u32 = 6;
#[cfg(windows)]
const WIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(unix)]
type ControlStream = UnixStream;
#[cfg(windows)]
type ControlStream = tokio::net::windows::named_pipe::NamedPipeClient;

struct Provider {
    process: PersistentHostProcess,
    control: ControlStream,
}

struct ProviderSlot {
    live: Option<Provider>,
    failures: u32,
    retry_at: Instant,
}

impl Default for ProviderSlot {
    fn default() -> Self {
        Self {
            live: None,
            failures: 0,
            retry_at: Instant::now(),
        }
    }
}

/// Owns one provider process per configured extension and brokers direct data sockets.
pub(crate) struct HostExtensionBroker {
    sockets: HostExtensionBrokerRegistry,
    extensions: Arc<LocalExtensionRegistry>,
    invocations: Arc<ServiceInvocationRegistry>,
    data_root: PathBuf,
    work_dirs: HashMap<String, PathBuf>,
    providers: Mutex<HashMap<String, ProviderSlot>>,
    redactor: Redactor,
    stopped: AtomicBool,
}

impl std::fmt::Debug for HostExtensionBroker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostExtensionBroker")
            .field("extensions", &self.work_dirs.len())
            .finish_non_exhaustive()
    }
}

impl HostExtensionBroker {
    pub(crate) fn new(
        sockets: HostExtensionBrokerRegistry,
        extensions: Arc<LocalExtensionRegistry>,
        invocations: Arc<ServiceInvocationRegistry>,
        storage: &open_compute_storage::PlatformStorage,
        redactor: Redactor,
    ) -> Result<Self, PlatformError> {
        for (name, path) in storage.data_dir().existing_extension_provider_dirs()? {
            if !extensions.contains(&name) {
                PersistentHostProcess::recover_orphan(&path.join("provider.lease"))?;
            }
        }
        let work_dirs = extensions
            .native_names()
            .map(|name| {
                let path = storage.data_dir().prepare_extension_provider_dir(name)?;
                PersistentHostProcess::recover_orphan(&path.join("provider.lease"))?;
                Ok::<_, PlatformError>((name.to_owned(), path))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            sockets,
            extensions,
            invocations,
            data_root: storage.data_dir().root().to_path_buf(),
            work_dirs,
            providers: Mutex::new(HashMap::new()),
            redactor,
            stopped: AtomicBool::new(false),
        })
    }

    pub(crate) fn socket_registry(&self) -> HostExtensionBrokerRegistry {
        self.sockets.clone()
    }

    pub(crate) async fn run(
        &self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), PlatformError> {
        #[cfg(unix)]
        let result = loop {
            let socket = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                socket = self.sockets.take() => socket.1,
            };
            if socket.set_nonblocking(true).is_err() {
                break Err(unavailable());
            }
            let Ok(socket) = UnixStream::from_std(socket) else {
                break Err(unavailable());
            };
            let served = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                result = self.serve_generation(socket) => result,
            };
            if let Err(error) = served {
                break Err(error);
            }
        };
        #[cfg(windows)]
        let result = loop {
            let (generation, socket) = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                pair = self.sockets.take() => pair,
            };
            let connect = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                result = tokio::time::timeout(WIN_CONNECT_TIMEOUT, socket.connect()) => result,
            };
            if !matches!(connect, Ok(Ok(()))) {
                break Err(unavailable());
            }
            let workerd_process = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                process = self.sockets.wait_process(generation) => process,
            };
            let Some(workerd_process) = workerd_process else {
                break Err(unavailable());
            };
            let served = tokio::select! {
                () = wait_shutdown(&mut shutdown) => break Ok(()),
                result = self.serve_generation_windows_stream(socket, Some(&workerd_process)) => result,
            };
            if let Err(error) = served {
                break Err(error);
            }
        };
        self.stopped.store(true, Ordering::Release);
        self.shutdown_providers().await;
        result
    }

    #[cfg(unix)]
    pub(crate) async fn serve_generation(
        &self,
        mut socket: UnixStream,
    ) -> Result<(), PlatformError> {
        loop {
            let identity = match read_request(&mut socket).await {
                Ok(Some(identity)) => identity,
                Ok(None) => return Ok(()),
                Err(_) => return Err(unavailable()),
            };
            let Some(name) = self.invocations.extension_for_session(&identity) else {
                if send_status(&socket, 1).await.is_err() {
                    return Ok(());
                }
                continue;
            };
            match self.open_session(&identity, &name).await {
                Ok(fd) => {
                    if send_fd(&socket, &fd, &[0]).await.is_err() {
                        return Ok(());
                    }
                }
                Err(_) => {
                    if send_status(&socket, 2).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    pub(crate) async fn serve_generation_windows_stream<S>(
        &self,
        mut socket: S,
        workerd_process: Option<&OwnedHandle>,
    ) -> Result<(), PlatformError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            let identity = match read_request(&mut socket).await {
                Ok(Some(identity)) => identity,
                Ok(None) => return Ok(()),
                Err(_) => return Err(unavailable()),
            };
            let Some(name) = self.invocations.extension_for_session(&identity) else {
                if send_windows_response(&mut socket, 1, 0).await.is_err() {
                    return Ok(());
                }
                continue;
            };
            let Some(workerd_process) = workerd_process else {
                if send_windows_response(&mut socket, 2, 0).await.is_err() {
                    return Ok(());
                }
                continue;
            };
            match self
                .open_session_windows(&identity, &name, workerd_process)
                .await
            {
                Ok(handle) => {
                    if send_windows_response(&mut socket, 0, handle).await.is_err() {
                        return Ok(());
                    }
                }
                Err(_) => {
                    if send_windows_response(&mut socket, 2, 0).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    async fn open_session(&self, identity: &str, name: &str) -> Result<OwnedFd, PlatformError> {
        // ponytail: one global attach lock; split per provider if extension startup throughput
        // becomes material for the single-machine deployment profile.
        let mut providers = self.providers.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let slot = providers.entry(name.to_owned()).or_default();
        if slot
            .live
            .as_ref()
            .is_some_and(|provider| !provider.process.is_running())
        {
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
        }
        if slot.live.is_none() {
            if slot.failures >= MAX_PROVIDER_FAILURES || Instant::now() < slot.retry_at {
                return Err(unavailable());
            }
            match self.start_provider(name) {
                Ok(provider) => slot.live = Some(provider),
                Err(error) => {
                    record_failure(slot);
                    return Err(error);
                }
            }
        }
        let (provider_end, workerd_end) = StdUnixStream::pair().map_err(|_| unavailable())?;
        let provider_fd: OwnedFd = provider_end.into();
        let workerd_fd: OwnedFd = workerd_end.into();
        let provider = slot.live.as_mut().ok_or_else(unavailable)?;
        let acknowledged = attach_provider(&mut provider.control, &provider_fd).await;
        if !acknowledged
            || self.invocations.extension_for_session(identity).as_deref() != Some(name)
        {
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
            return Err(unavailable());
        }
        slot.failures = 0;
        slot.retry_at = Instant::now();
        Ok(workerd_fd)
    }

    #[cfg(windows)]
    async fn open_session_windows(
        &self,
        identity: &str,
        name: &str,
        workerd_process: &OwnedHandle,
    ) -> Result<u64, PlatformError> {
        let mut providers = self.providers.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        let slot = providers.entry(name.to_owned()).or_default();
        if slot
            .live
            .as_ref()
            .is_some_and(|provider| !provider.process.is_running())
        {
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
        }
        if slot.live.is_none() {
            if slot.failures >= MAX_PROVIDER_FAILURES || Instant::now() < slot.retry_at {
                return Err(unavailable());
            }
            match self.start_provider(name) {
                Ok(provider) => slot.live = Some(provider),
                Err(error) => {
                    record_failure(slot);
                    return Err(error);
                }
            }
        }
        let sddl = owner_private_pipe_sddl().map_err(|_| unavailable())?;
        let pipe_name = open_compute_host::build_pipe_name(
            "hostext-session",
            &format!("{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()),
        )
        .map_err(|_| unavailable())?;
        let (provider_end, workerd_end) =
            open_compute_host::create_unregistered_overlapped_pipe_pair(&pipe_name, &sddl)
                .map_err(|_| unavailable())?;
        let provider = slot.live.as_mut().ok_or_else(unavailable)?;
        let Some(provider_process) = provider.process.process_handle() else {
            drop(provider_end);
            drop(workerd_end);
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
            return Err(unavailable());
        };
        let provider_handle = open_compute_host::duplicate_handle_into_process(
            provider_end.as_handle(),
            provider_process,
            false,
        );
        // Close parent's copy of the provider end immediately after duplication.
        drop(provider_end);
        let Ok(provider_handle) = provider_handle else {
            drop(workerd_end);
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
            return Err(unavailable());
        };
        let acknowledged = attach_provider_windows(&mut provider.control, provider_handle).await;
        if !acknowledged
            || self.stopped.load(Ordering::Acquire)
            || self.invocations.extension_for_session(identity).as_deref() != Some(name)
        {
            drop(workerd_end);
            if let Some(provider) = slot.live.take() {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
                    .await;
            }
            record_failure(slot);
            return Err(unavailable());
        }
        let workerd_handle = open_compute_host::duplicate_handle_into_process(
            workerd_end.as_handle(),
            workerd_process.as_handle(),
            false,
        );
        // Close parent's copy of the workerd end promptly regardless of outcome.
        drop(workerd_end);
        let workerd_handle = workerd_handle.map_err(|_| unavailable())?;
        slot.failures = 0;
        slot.retry_at = Instant::now();
        Ok(workerd_handle)
    }

    fn start_provider(&self, name: &str) -> Result<Provider, PlatformError> {
        let extension = self.extensions.get(name).ok_or_else(unavailable)?;
        let working_directory = self.work_dirs.get(name).ok_or_else(unavailable)?.clone();
        let environment = provider_environment(&self.data_root, name, &working_directory)?;
        #[cfg(unix)]
        {
            let (parent, child) = StdUnixStream::pair().map_err(|_| unavailable())?;
            parent.set_nonblocking(true).map_err(|_| unavailable())?;
            let control = UnixStream::from_std(parent).map_err(|_| unavailable())?;
            let process = PersistentHostProcess::spawn(
                &extension.executable,
                PersistentHostProcessSpec {
                    args: Vec::new(),
                    environment,
                    lease_path: working_directory.join("provider.lease"),
                    working_directory,
                    private_fds: vec![(child.into(), 0)],
                    redactor: self.redactor.clone(),
                },
            )?;
            Ok(Provider { process, control })
        }
        #[cfg(windows)]
        {
            let sddl = owner_private_pipe_sddl().map_err(|_| unavailable())?;
            let pipe_name = open_compute_host::build_pipe_name(
                "hostext-ctrl",
                &format!("{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()),
            )
            .map_err(|_| unavailable())?;
            let (parent, child) =
                open_compute_host::create_unregistered_overlapped_pipe_pair(&pipe_name, &sddl)
                    .map_err(|_| unavailable())?;
            let control = open_compute_host::adopt_overlapped_pipe_client(parent.into_raw_handle()
                as usize
                as u64)
            .map_err(|_| unavailable())?;
            let process = PersistentHostProcess::spawn(
                &extension.executable,
                PersistentHostProcessSpec {
                    args: Vec::new(),
                    environment,
                    lease_path: working_directory.join("provider.lease"),
                    working_directory,
                    stdin_handle: Some(child),
                    private_handles: Vec::new(),
                    drain_handle_env: None,
                    redactor: self.redactor.clone(),
                },
            )?;
            Ok(Provider { process, control })
        }
    }

    async fn shutdown_providers(&self) {
        let providers = std::mem::take(&mut *self.providers.lock().await);
        futures::future::join_all(providers.into_values().filter_map(|slot| {
            slot.live.map(|provider| {
                provider
                    .process
                    .shutdown(PROVIDER_STOP_GRACE, PROVIDER_KILL_AFTER)
            })
        }))
        .await;
    }
}

#[cfg(unix)]
async fn attach_provider(control: &mut UnixStream, fd: &OwnedFd) -> bool {
    let mut nonce = [0u8; ATTACH_NONCE_BYTES];
    if rand::rngs::OsRng.try_fill_bytes(&mut nonce).is_err() {
        return false;
    }
    let mut request = [0u8; PROVIDER_ATTACH.len() + ATTACH_NONCE_BYTES];
    request[..PROVIDER_ATTACH.len()].copy_from_slice(PROVIDER_ATTACH);
    request[PROVIDER_ATTACH.len()..].copy_from_slice(&nonce);
    if send_fd(control, fd, &request).await.is_err() {
        return false;
    }
    let mut ack = [1u8; 1 + ATTACH_NONCE_BYTES];
    tokio::time::timeout(ATTACH_TIMEOUT, control.read_exact(&mut ack))
        .await
        .is_ok_and(|result| result.is_ok())
        && ack[0] == 0
        && ack[1..] == nonce
}

#[cfg(windows)]
pub(crate) fn owner_private_pipe_sddl() -> std::io::Result<String> {
    const SYSTEM_SID: &str = "S-1-5-18";
    const ADMINS_SID: &str = "S-1-5-32-544";
    let user_sid = open_compute_host::current_user_sid()?;
    if user_sid == SYSTEM_SID || user_sid == ADMINS_SID {
        Ok("D:P(A;;FA;;;SY)(A;;FA;;;BA)".to_owned())
    } else {
        Ok(format!("D:P(A;;FA;;;{user_sid})(A;;FA;;;SY)(A;;FA;;;BA)"))
    }
}

#[cfg(windows)]
fn encode_provider_attach_windows(nonce: &[u8; ATTACH_NONCE_BYTES], handle: u64) -> [u8; 29] {
    let mut frame = [0u8; 29];
    frame[..4].copy_from_slice(PROVIDER_ATTACH_WIN);
    frame[4] = WIN_WIRE_VERSION;
    frame[5..21].copy_from_slice(nonce);
    frame[21..29].copy_from_slice(&handle.to_be_bytes());
    frame
}

#[cfg(windows)]
fn encode_workerd_response_windows(status: u8, handle: u64) -> [u8; 14] {
    let handle = if status == 0 { handle } else { 0 };
    let mut frame = [0u8; 14];
    frame[..4].copy_from_slice(RESPONSE_MAGIC_WIN);
    frame[4] = WIN_WIRE_VERSION;
    frame[5] = status;
    frame[6..14].copy_from_slice(&handle.to_be_bytes());
    frame
}

#[cfg(windows)]
async fn attach_provider_windows(control: &mut ControlStream, handle: u64) -> bool {
    let mut nonce = [0u8; ATTACH_NONCE_BYTES];
    if rand::rngs::OsRng.try_fill_bytes(&mut nonce).is_err() {
        return false;
    }
    let request = encode_provider_attach_windows(&nonce, handle);
    if !matches!(
        tokio::time::timeout(ATTACH_TIMEOUT, async {
            control.write_all(&request).await?;
            control.flush().await
        })
        .await,
        Ok(Ok(()))
    ) {
        return false;
    }
    let mut ack = [1u8; 1 + ATTACH_NONCE_BYTES];
    tokio::time::timeout(ATTACH_TIMEOUT, control.read_exact(&mut ack))
        .await
        .is_ok_and(|result| result.is_ok())
        && ack[0] == 0
        && ack[1..] == nonce
}

#[cfg(windows)]
async fn send_windows_response<S: tokio::io::AsyncWrite + Unpin>(
    socket: &mut S,
    status: u8,
    handle: u64,
) -> std::io::Result<()> {
    let frame = encode_workerd_response_windows(status, handle);
    socket.write_all(&frame).await?;
    socket.flush().await
}

fn provider_environment(
    data_root: &Path,
    name: &str,
    working_directory: &Path,
) -> Result<Vec<(OsString, OsString)>, PlatformError> {
    let root = |kind: &str| -> Result<PathBuf, PlatformError> {
        let base = data_root.join(kind);
        open_compute_storage::fs::ensure_dir_secure(&base)?;
        let extensions = base.join("extensions");
        open_compute_storage::fs::ensure_dir_secure(&extensions)?;
        let provider = extensions.join(name);
        open_compute_storage::fs::ensure_dir_secure(&provider)?;
        Ok(provider)
    };
    let tmp = root("tmp")?;
    let cache = root("cache")?;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut env = vec![
        (
            OsString::from("HOME"),
            working_directory.as_os_str().to_owned(),
        ),
        (OsString::from("XDG_CACHE_HOME"), cache.into_os_string()),
        (OsString::from("TMPDIR"), tmp.clone().into_os_string()),
        (OsString::from("TMP"), tmp.clone().into_os_string()),
        (OsString::from("TEMP"), tmp.into_os_string()),
    ];
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "SYSTEMDRIVE"] {
        if let Some(val) = std::env::var_os(key) {
            env.push((OsString::from(key), val));
        }
    }
    Ok(env)
}

fn record_failure(slot: &mut ProviderSlot) {
    slot.failures = slot.failures.saturating_add(1).min(MAX_PROVIDER_FAILURES);
    let delay_ms = 100u64.saturating_mul(1u64 << slot.failures).min(5_000);
    slot.retry_at = Instant::now() + Duration::from_millis(delay_ms);
}

async fn read_request<S: tokio::io::AsyncRead + Unpin>(
    socket: &mut S,
) -> std::io::Result<Option<String>> {
    let mut header = [0u8; 6];
    match socket.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    if &header[..4] != REQUEST_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid host-extension broker request",
        ));
    }
    let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if length == 0 || length > MAX_SESSION_IDENTITY {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid host-extension session identity",
        ));
    }
    let mut identity = vec![0; length];
    socket.read_exact(&mut identity).await?;
    String::from_utf8(identity)
        .map(Some)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))
}

#[cfg(unix)]
async fn send_status(socket: &UnixStream, status: u8) -> std::io::Result<()> {
    loop {
        socket.writable().await?;
        match socket.try_write(&[status]) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(std::io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
async fn send_fd(socket: &UnixStream, fd: &OwnedFd, bytes: &[u8]) -> std::io::Result<()> {
    loop {
        socket.writable().await?;
        let sent = socket.try_io(Interest::WRITABLE, || {
            let fds = [fd.as_fd()];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut ancillary = SendAncillaryBuffer::new(&mut space);
            if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            sendmsg(
                socket,
                &[IoSlice::new(bytes)],
                &mut ancillary,
                SendFlags::empty(),
            )
            .map_err(std::io::Error::from)
        });
        match sent {
            Ok(sent) if sent == bytes.len() => return Ok(()),
            Ok(_) => return Err(std::io::ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.changed().await;
}

fn unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::ServiceUnavailable,
        "local extension provider is unavailable",
    )
}

/// Real local-extension runtime wiring for integration tests.
#[cfg(feature = "test-support")]
#[derive(Debug)]
pub struct LocalExtensionRuntimeForTest {
    broker: Arc<HostExtensionBroker>,
    invocations: Arc<ServiceInvocationRegistry>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<(), PlatformError>>,
}

#[cfg(feature = "test-support")]
impl LocalExtensionRuntimeForTest {
    /// Load configured extensions and start the production broker path.
    pub fn start(
        configs: &std::collections::BTreeMap<String, open_compute_core::LocalExtensionConfig>,
        storage: &Arc<open_compute_storage::PlatformStorage>,
        pins: open_compute_workers::VersionPins,
    ) -> Result<Self, PlatformError> {
        let extensions = Arc::new(LocalExtensionRegistry::load(
            configs,
            &std::collections::BTreeMap::new(),
        )?);
        let invocations = Arc::new(
            ServiceInvocationRegistry::new(storage.clone(), pins)
                .with_local_extensions(extensions.clone()),
        );
        let broker = Arc::new(HostExtensionBroker::new(
            HostExtensionBrokerRegistry::new(),
            extensions,
            invocations.clone(),
            storage,
            Redactor::new(),
        )?);
        let (shutdown, receiver) = watch::channel(false);
        let task = tokio::spawn({
            let broker = broker.clone();
            async move { broker.run(receiver).await }
        });
        Ok(Self {
            broker,
            invocations,
            shutdown,
            task,
        })
    }

    /// Invocation authority shared with the binding backend.
    #[must_use]
    pub fn invocations(&self) -> Arc<ServiceInvocationRegistry> {
        self.invocations.clone()
    }

    /// Generation socket registry passed to the real runtime supervisor.
    #[must_use]
    pub fn socket_registry(&self) -> HostExtensionBrokerRegistry {
        self.broker.socket_registry()
    }

    /// Current policy revision for a configured native extension.
    #[must_use]
    pub fn policy_revision(&self, name: &str) -> Option<String> {
        self.broker
            .extensions
            .get(name)
            .map(|extension| extension.policy_revision.clone())
    }

    /// Stop the broker and every supervised Provider.
    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        self.task.await.unwrap().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_compute_core::clock::SystemClock;
    use open_compute_core::config::DataConfig;
    use open_compute_workers::VersionPins;
    #[cfg(unix)]
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    #[cfg(unix)]
    use std::io::{IoSliceMut, Read as _, Write as _};
    #[cfg(unix)]
    use tokio::io::AsyncWriteExt as _;

    #[cfg(unix)]
    fn receive_attach(control: &mut StdUnixStream) -> ([u8; ATTACH_NONCE_BYTES], OwnedFd) {
        let mut frame = [0u8; PROVIDER_ATTACH.len() + ATTACH_NONCE_BYTES];
        let mut slices = [IoSliceMut::new(&mut frame)];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let received = recvmsg(
            control.as_fd(),
            &mut slices,
            &mut ancillary,
            RecvFlags::empty(),
        )
        .unwrap();
        let fds = ancillary
            .drain()
            .flat_map(|message| match message {
                RecvAncillaryMessage::ScmRights(fds) => fds.collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        assert_eq!(fds.len(), 1);
        control.read_exact(&mut frame[received.bytes..]).unwrap();
        assert_eq!(&frame[..PROVIDER_ATTACH.len()], PROVIDER_ATTACH);
        let mut nonce = [0u8; ATTACH_NONCE_BYTES];
        nonce.copy_from_slice(&frame[PROVIDER_ATTACH.len()..]);
        (nonce, fds.into_iter().next().unwrap())
    }

    fn empty_broker() -> (tempfile::TempDir, HostExtensionBroker) {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("data");
        let storage = Arc::new(
            open_compute_storage::PlatformStorage::bootstrap(
                &DataConfig {
                    path: root.clone(),
                    master_key_file: root.join("keys/master.key"),
                    master_key_env: None,
                    sqlite_busy_timeout_ms: 5_000,
                    free_space_soft_bytes: 1,
                    free_space_hard_bytes: 1,
                },
                &SystemClock,
            )
            .unwrap(),
        );
        let extensions = Arc::new(LocalExtensionRegistry::empty());
        let invocations = Arc::new(ServiceInvocationRegistry::new(
            storage.clone(),
            VersionPins::new(),
        ));
        let broker = HostExtensionBroker::new(
            HostExtensionBrokerRegistry::new(),
            extensions,
            invocations,
            &storage,
            Redactor::new(),
        )
        .unwrap();
        (temporary, broker)
    }

    #[test]
    fn provider_process_environment_uses_instance_owned_roots() {
        let (_temporary, broker) = empty_broker();
        let working = broker.data_root.join("runtime/extensions/local-files");
        open_compute_storage::fs::ensure_dir_secure(&broker.data_root.join("runtime/extensions"))
            .unwrap();
        open_compute_storage::fs::ensure_dir_secure(&working).unwrap();
        let environment = provider_environment(&broker.data_root, "local-files", &working).unwrap();
        let value = |key: &str| {
            environment
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| PathBuf::from(value))
                .unwrap()
        };
        assert_eq!(value("HOME"), working);
        assert_eq!(
            value("XDG_CACHE_HOME"),
            broker.data_root.join("cache/extensions/local-files")
        );
        for key in ["TMPDIR", "TMP", "TEMP"] {
            assert_eq!(
                value(key),
                broker.data_root.join("tmp/extensions/local-files")
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broker_frame_and_single_fd_handoff_are_exact() {
        let (request_client, request_server) = StdUnixStream::pair().unwrap();
        request_server.set_nonblocking(true).unwrap();
        let mut request_server = UnixStream::from_std(request_server).unwrap();
        let identity = b"session-identity";
        let mut frame = Vec::from(REQUEST_MAGIC);
        frame.extend_from_slice(&(identity.len() as u16).to_be_bytes());
        frame.extend_from_slice(identity);
        (&request_client).write_all(&frame).unwrap();
        assert_eq!(
            read_request(&mut request_server).await.unwrap().as_deref(),
            Some("session-identity")
        );

        let (sender, receiver) = StdUnixStream::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        let sender = UnixStream::from_std(sender).unwrap();
        let (passed, mut peer) = StdUnixStream::pair().unwrap();
        send_fd(&sender, &passed.into(), &[0]).await.unwrap();

        let mut byte = [0u8; 1];
        let mut slices = [IoSliceMut::new(&mut byte)];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let received = recvmsg(&receiver, &mut slices, &mut ancillary, RecvFlags::empty()).unwrap();
        assert_eq!(received.bytes, 1);
        let fd = ancillary
            .drain()
            .find_map(|message| match message {
                RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
                _ => None,
            })
            .unwrap();
        let mut received_socket = StdUnixStream::from(fd);
        received_socket.write_all(b"ok").unwrap();
        let mut payload = [0u8; 2];
        peer.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"ok");

        let mut slot = ProviderSlot::default();
        for _ in 0..10 {
            record_failure(&mut slot);
        }
        assert_eq!(slot.failures, MAX_PROVIDER_FAILURES);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_attach_requires_the_current_nonce_and_passes_only_its_fd() {
        for valid_ack in [true, false] {
            let (broker_control, mut provider_control) = StdUnixStream::pair().unwrap();
            broker_control.set_nonblocking(true).unwrap();
            let mut broker_control = UnixStream::from_std(broker_control).unwrap();
            let (passed, mut peer) = StdUnixStream::pair().unwrap();
            let provider = std::thread::spawn(move || {
                let (nonce, fd) = receive_attach(&mut provider_control);
                let mut ack = [0u8; 1 + ATTACH_NONCE_BYTES];
                ack[1..].copy_from_slice(&nonce);
                if !valid_ack {
                    ack[1] ^= 1;
                }
                provider_control.write_all(&ack).unwrap();
                let mut passed = StdUnixStream::from(fd);
                passed.write_all(b"fd").unwrap();
            });
            assert_eq!(
                attach_provider(&mut broker_control, &passed.into()).await,
                valid_ack
            );
            let mut payload = [0u8; 2];
            peer.read_exact(&mut payload).unwrap();
            assert_eq!(&payload, b"fd");
            provider.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_ack_cannot_authorize_the_next_attach_or_cross_its_fd() {
        let (broker_control, mut provider_control) = StdUnixStream::pair().unwrap();
        broker_control.set_nonblocking(true).unwrap();
        let mut broker_control = UnixStream::from_std(broker_control).unwrap();
        let (first, mut first_peer) = StdUnixStream::pair().unwrap();
        let (second, mut second_peer) = StdUnixStream::pair().unwrap();
        let provider = std::thread::spawn(move || {
            let (old_nonce, old_fd) = receive_attach(&mut provider_control);
            let mut old_ack = [0u8; 1 + ATTACH_NONCE_BYTES];
            old_ack[1..].copy_from_slice(&old_nonce);
            provider_control.write_all(&old_ack).unwrap();
            provider_control.write_all(&old_ack).unwrap();
            let (new_nonce, new_fd) = receive_attach(&mut provider_control);
            assert_ne!(old_nonce, new_nonce);
            let mut new_ack = [0u8; 1 + ATTACH_NONCE_BYTES];
            new_ack[1..].copy_from_slice(&new_nonce);
            provider_control.write_all(&new_ack).unwrap();
            StdUnixStream::from(old_fd).write_all(b"A").unwrap();
            StdUnixStream::from(new_fd).write_all(b"B").unwrap();
        });
        assert!(attach_provider(&mut broker_control, &first.into()).await);
        assert!(!attach_provider(&mut broker_control, &second.into()).await);
        let mut byte = [0u8];
        first_peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"A");
        second_peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"B");
        provider.join().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generation_rejects_unknown_sessions_and_shutdown_is_bounded() {
        let (_temporary, broker) = empty_broker();
        let _registry = broker.socket_registry();
        assert!(format!("{broker:?}").contains("extensions: 0"));
        let (client, server) = StdUnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let mut client = UnixStream::from_std(client).unwrap();
        let server = UnixStream::from_std(server).unwrap();
        let identity = b"unknown-session";
        let mut frame = Vec::from(REQUEST_MAGIC);
        frame.extend_from_slice(&(identity.len() as u16).to_be_bytes());
        frame.extend_from_slice(identity);
        let client_task = async move {
            client.write_all(&frame).await.unwrap();
            let mut status = [0u8];
            client.read_exact(&mut status).await.unwrap();
            assert_eq!(status, [1]);
            client.shutdown().await.unwrap();
        };
        let (served, ()) = tokio::join!(broker.serve_generation(server), client_task);
        served.unwrap();

        let (_shutdown, receiver) = watch::channel(true);
        broker.run(receiver).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_rejects_preparation_peer_provider_attach_before_creating_a_slot() {
        let (_root, broker) = empty_broker();
        let (_shutdown, receiver) = watch::channel(true);
        broker.run(receiver).await.unwrap();
        assert!(broker.open_session("session", "local-files").await.is_err());
        assert!(broker.providers.lock().await.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_wire_frames_match_exact_sizes_and_zero_handle_on_error() {
        let nonce = [0x42u8; ATTACH_NONCE_BYTES];
        let attach = encode_provider_attach_windows(&nonce, 0x0102_0304_0506_0708);
        assert_eq!(attach.len(), 29);
        assert_eq!(&attach[..4], b"OCPW");
        assert_eq!(attach[4], 1);
        assert_eq!(&attach[5..21], &nonce);
        assert_eq!(&attach[21..29], &0x0102_0304_0506_0708u64.to_be_bytes());

        let ok = encode_workerd_response_windows(0, 0x1234);
        assert_eq!(ok.len(), 14);
        assert_eq!(&ok[..4], b"OCHW");
        assert_eq!(ok[4], 1);
        assert_eq!(ok[5], 0);
        assert_eq!(&ok[6..14], &0x1234u64.to_be_bytes());

        for status in [1u8, 2u8] {
            let err = encode_workerd_response_windows(status, 0x9999);
            assert_eq!(err.len(), 14);
            assert_eq!(&err[..4], b"OCHW");
            assert_eq!(err[4], 1);
            assert_eq!(err[5], status);
            assert_eq!(&err[6..14], &0u64.to_be_bytes());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreign_instance_session_cannot_attach_to_another_generation() {
        let (_a_root, a) = empty_broker();
        let (_b_root, b) = empty_broker();
        let foreign = a.invocations.test_extension_session("local-files");
        assert_eq!(
            a.invocations.extension_for_session(&foreign).as_deref(),
            Some("local-files")
        );
        assert_eq!(b.invocations.extension_for_session(&foreign), None);

        let (client, server) = StdUnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let mut client = UnixStream::from_std(client).unwrap();
        let server = UnixStream::from_std(server).unwrap();
        let mut frame = Vec::from(REQUEST_MAGIC);
        frame.extend_from_slice(&(foreign.len() as u16).to_be_bytes());
        frame.extend_from_slice(foreign.as_bytes());
        let client_task = async move {
            client.write_all(&frame).await.unwrap();
            let mut status = [0u8];
            client.read_exact(&mut status).await.unwrap();
            assert_eq!(status, [1]);
            client.shutdown().await.unwrap();
        };
        let (served, ()) = tokio::join!(b.serve_generation(server), client_task);
        served.unwrap();
    }
}
