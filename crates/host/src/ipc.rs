//! Local IPC primitives: pipe naming validation, owner-restricted async pipe
//! listener/client, and bounded line request/response helpers with safe close
//! ordering.
//!
//! # Windows implementation notes
//!
//! - Uses Tokio's IOCP-backed `tokio::net::windows::named_pipe::{ServerOptions,
//!   ClientOptions}` with `PIPE_REJECT_REMOTE_CLIENTS`,
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE` on the first instance, and replenishing the
//!   next server instance before returning an accepted connection.
//! - Applies a protected owner/`SYSTEM`/`BUILTIN\Administrators` SDDL security
//!   descriptor atomically inside `CreateNamedPipeW` via `open-compute-win32-ipc`
//!   (no post-create DACL window) while keeping `unsafe_code = "forbid"` here.
//! - Clients open with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Local Windows named-pipe prefix.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";
/// Fixed open-compute namespace prefix inside `\\.\pipe\`.
pub const PIPE_NAME_PREFIX: &str = "open-compute-";
/// Maximum total Windows named-pipe path length (characters / UTF-16 units).
pub const MAX_PIPE_NAME_LEN: usize = 256;
/// Default maximum line payload size for control request/response helpers.
pub const DEFAULT_MAX_LINE_BYTES: usize = 64 * 1024;

/// Builds a validated single-segment Windows local named-pipe path of the form
/// `\\.\pipe\open-compute-<role>-<id>`.
///
/// Both `role` and `id` must be non-empty ASCII `[A-Za-z0-9_-]` tokens with no
/// paths, secrets, or remote host prefixes.
pub fn build_pipe_name(role: &str, id: &str) -> io::Result<String> {
    validate_name_token(role, "pipe role")?;
    validate_name_token(id, "pipe id")?;
    let full = format!("{PIPE_PREFIX}{PIPE_NAME_PREFIX}{role}-{id}");
    validate_pipe_name(&full)?;
    Ok(full)
}

/// Validates a Windows local named-pipe path.
///
/// Enforces:
/// - Case-insensitive `\\.\pipe\` prefix (rejects remote hosts and `\\?\`).
/// - Exactly one non-empty segment after the prefix.
/// - ASCII `[A-Za-z0-9_-]` characters only.
/// - Total length at most [`MAX_PIPE_NAME_LEN`] (256) characters.
pub fn validate_pipe_name(name: &str) -> io::Result<()> {
    if name.len() > MAX_PIPE_NAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("pipe name exceeds {MAX_PIPE_NAME_LEN} characters"),
        ));
    }
    let Some(prefix) = name.get(..PIPE_PREFIX.len()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            r"pipe name must start with \\.\pipe\",
        ));
    };
    if !prefix.eq_ignore_ascii_case(PIPE_PREFIX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            r"pipe name must use local \\.\pipe\ prefix",
        ));
    }
    let segment = &name[PIPE_PREFIX.len()..];
    if segment.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pipe name segment must not be empty",
        ));
    }
    if segment.contains('\\') || segment.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            r"pipe name must be a single segment after \\.\pipe\",
        ));
    }
    if !segment.bytes().all(is_pipe_token_byte) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pipe name segment must contain only ASCII [A-Za-z0-9_-]",
        ));
    }
    Ok(())
}

fn validate_name_token(token: &str, label: &str) -> io::Result<()> {
    if token.is_empty() || !token.bytes().all(is_pipe_token_byte) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} must be non-empty ASCII [A-Za-z0-9_-]"),
        ));
    }
    Ok(())
}

const fn is_pipe_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Async stream for an accepted or connected local IPC endpoint.
pub struct LocalPipeStream {
    inner: StreamInner,
}

impl std::fmt::Debug for LocalPipeStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPipeStream").finish_non_exhaustive()
    }
}

#[cfg(windows)]
enum StreamInner {
    Server(tokio::net::windows::named_pipe::NamedPipeServer),
    Client(tokio::net::windows::named_pipe::NamedPipeClient),
}

#[cfg(unix)]
enum StreamInner {
    Unix(tokio::net::UnixStream),
}

impl LocalPipeStream {
    /// Disconnects a Windows server pipe instance after reading EOF.
    /// On client streams and Unix sockets, simply drops the stream.
    pub fn disconnect_server(self) -> io::Result<()> {
        #[cfg(windows)]
        if let StreamInner::Server(server) = self.inner {
            return server.disconnect();
        }
        drop(self);
        Ok(())
    }

    /// Sends a zero-length message on a Windows `PipeMode::Message` named pipe
    /// to signal write-side EOF without closing the read direction.
    #[cfg(windows)]
    pub async fn write_message_eof(&self) -> io::Result<()> {
        match &self.inner {
            StreamInner::Server(server) => loop {
                match server.try_write(&[]) {
                    Ok(_) => return Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        server.writable().await?;
                    }
                    Err(err) => return Err(err),
                }
            },
            StreamInner::Client(client) => loop {
                match client.try_write(&[]) {
                    Ok(_) => return Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        client.writable().await?;
                    }
                    Err(err) => return Err(err),
                }
            },
        }
    }

    /// Returns the string user SID of the connected peer process on Windows.
    ///
    /// For server-side streams, callers **must** read at least 1 byte from the
    /// pipe before calling this method (Win32 `ImpersonateNamedPipeClient`
    /// contract).
    #[cfg(windows)]
    pub fn peer_sid(&self) -> io::Result<String> {
        use std::os::windows::io::AsHandle;
        match &self.inner {
            StreamInner::Server(server) => {
                open_compute_win32_ipc::pipe_client_user_sid(server.as_handle())
            }
            StreamInner::Client(client) => {
                open_compute_win32_ipc::pipe_server_user_sid(client.as_handle())
            }
        }
    }

    /// Returns whether the connected client on a Windows server pipe is an
    /// active (enabled) member of `BUILTIN\Administrators` (`S-1-5-32-544`).
    ///
    /// Non-elevated administrators hold `S-1-5-32-544` as deny-only, so this
    /// returns `Ok(false)` for both non-elevated admins and standard users.
    /// Callers **must** read at least 1 byte from the pipe before calling this
    /// method (Win32 `ImpersonateNamedPipeClient` contract).
    #[cfg(windows)]
    pub fn peer_is_builtin_admin(&self) -> io::Result<bool> {
        use std::os::windows::io::AsHandle;
        match &self.inner {
            StreamInner::Server(server) => {
                open_compute_win32_ipc::pipe_client_is_builtin_admin(server.as_handle())
            }
            StreamInner::Client(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer_is_builtin_admin is only supported on server pipe streams",
            )),
        }
    }
}

impl AsyncRead for LocalPipeStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.inner {
            #[cfg(windows)]
            StreamInner::Server(server) => Pin::new(server).poll_read(cx, buf),
            #[cfg(windows)]
            StreamInner::Client(client) => Pin::new(client).poll_read(cx, buf),
            #[cfg(unix)]
            StreamInner::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for LocalPipeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            #[cfg(windows)]
            StreamInner::Server(server) => Pin::new(server).poll_write(cx, buf),
            #[cfg(windows)]
            StreamInner::Client(client) => Pin::new(client).poll_write(cx, buf),
            #[cfg(unix)]
            StreamInner::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            #[cfg(windows)]
            StreamInner::Server(server) => Pin::new(server).poll_flush(cx),
            #[cfg(windows)]
            StreamInner::Client(client) => Pin::new(client).poll_flush(cx),
            #[cfg(unix)]
            StreamInner::Unix(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            #[cfg(windows)]
            StreamInner::Server(server) => Pin::new(server).poll_shutdown(cx),
            #[cfg(windows)]
            StreamInner::Client(client) => Pin::new(client).poll_shutdown(cx),
            #[cfg(unix)]
            StreamInner::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Async listener for a local owner-restricted IPC endpoint.
pub struct LocalPipeListener {
    #[cfg(windows)]
    inner: windows_impl::WindowsPipeListener,
    #[cfg(unix)]
    inner: unix_impl::UnixPipeListener,
}

impl std::fmt::Debug for LocalPipeListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPipeListener")
            .field("endpoint", &self.endpoint())
            .finish()
    }
}

impl LocalPipeListener {
    /// Binds a Windows byte-mode named-pipe listener at `name` with at most
    /// `max_instances` concurrent pipe instances (`1..=254`).
    #[cfg(windows)]
    pub fn bind(name: &str, max_instances: usize) -> io::Result<Self> {
        Ok(Self {
            inner: windows_impl::WindowsPipeListener::bind(name, max_instances, false)?,
        })
    }

    /// Binds a Windows message-mode named-pipe listener at `name` with at most
    /// `max_instances` concurrent pipe instances (`1..=254`).
    #[cfg(windows)]
    pub fn bind_message(name: &str, max_instances: usize) -> io::Result<Self> {
        Ok(Self {
            inner: windows_impl::WindowsPipeListener::bind(name, max_instances, true)?,
        })
    }

    /// Binds a Unix domain socket listener at private path `path`.
    #[cfg(unix)]
    pub fn bind(path: &std::path::Path, _max_instances: usize) -> io::Result<Self> {
        Ok(Self {
            inner: unix_impl::UnixPipeListener::bind(path)?,
        })
    }

    /// Returns the listener endpoint string.
    pub fn endpoint(&self) -> &str {
        self.inner.endpoint()
    }

    /// Accepts the next incoming local client connection.
    ///
    /// On Windows, replenishes the next named-pipe server instance before
    /// returning so concurrent clients do not observe `ERROR_FILE_NOT_FOUND`.
    pub async fn accept(&mut self) -> io::Result<LocalPipeStream> {
        self.inner.accept().await
    }

    /// Stops listening and releases the waiting server instance or socket.
    pub fn close(&mut self) {
        self.inner.close();
    }

    #[cfg(all(test, windows))]
    pub(crate) fn assert_owner_private_dacl(&self) -> io::Result<()> {
        self.inner.assert_owner_private_dacl()
    }
}

/// Async connector for a local IPC endpoint.
pub struct LocalPipeClient;

impl LocalPipeClient {
    /// Connects to a Windows byte-mode local named pipe at `name`, retrying
    /// `ERROR_PIPE_BUSY` and `ERROR_FILE_NOT_FOUND` only until `timeout`
    /// expires.
    #[cfg(windows)]
    pub async fn connect(name: &str, timeout: Duration) -> io::Result<LocalPipeStream> {
        windows_impl::connect(name, timeout, false).await
    }

    /// Connects to a Windows message-mode local named pipe at `name`, retrying
    /// `ERROR_PIPE_BUSY` and `ERROR_FILE_NOT_FOUND` only until `timeout`
    /// expires.
    #[cfg(windows)]
    pub async fn connect_message(name: &str, timeout: Duration) -> io::Result<LocalPipeStream> {
        windows_impl::connect(name, timeout, true).await
    }

    /// Connects to a Unix domain socket at `path` within `timeout`.
    #[cfg(unix)]
    pub async fn connect(path: &std::path::Path, timeout: Duration) -> io::Result<LocalPipeStream> {
        unix_impl::connect(path, timeout).await
    }
}

/// Writes one newline-terminated frame up to `max_bytes` within `timeout`.
pub async fn write_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    max_bytes: usize,
    timeout: Duration,
) -> io::Result<()> {
    if payload.is_empty() || payload.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC line payload length is out of bounds",
        ));
    }
    if payload.contains(&b'\n') || payload.contains(&b'\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC line payload must not contain CR or LF bytes",
        ));
    }
    tokio::time::timeout(timeout, async {
        writer.write_all(payload).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC write timed out"))?
}

/// Reads one newline-terminated frame up to `max_bytes` within `timeout`.
///
/// Strips an optional trailing `\r`. Returns `InvalidData` when the frame
/// exceeds `max_bytes` and `UnexpectedEof` if the peer closes before `\n`.
pub async fn read_line_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    tokio::time::timeout(timeout, async {
        let mut line = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            let n = reader.read(&mut byte).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IPC stream closed before line terminator",
                ));
            }
            if byte[0] == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if line.len() >= max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC line exceeded maximum allowed size",
                ));
            }
            line.push(byte[0]);
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC read timed out"))?
}

/// Performs a bounded single-line request/response exchange as a client and
/// closes the client handle after reading the full response.
pub async fn client_exchange_line(
    stream: LocalPipeStream,
    request: &[u8],
    max_bytes: usize,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut stream = stream;
    write_line(&mut stream, request, max_bytes, remaining(deadline)?).await?;
    let response = read_line_bounded(&mut stream, max_bytes, remaining(deadline)?).await?;
    drop(stream);
    Ok(response)
}

/// Sends a single-line response from the server, waits briefly for client EOF
/// so the client never loses unread response bytes, and then disconnects.
pub async fn server_finish_response(
    mut stream: LocalPipeStream,
    response: &[u8],
    max_bytes: usize,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    write_line(&mut stream, response, max_bytes, remaining(deadline)?).await?;

    if let Some(wait_budget) = deadline.checked_duration_since(Instant::now()) {
        let _ = tokio::time::timeout(wait_budget, drain_until_eof(&mut stream)).await;
    }
    stream.disconnect_server()
}

async fn drain_until_eof(stream: &mut LocalPipeStream) -> io::Result<()> {
    let mut buf = [0_u8; 256];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => return Ok(()),
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "IPC exchange deadline expired"))
}

/// Creates a connected owner-private Windows named-pipe pair where the parent
/// end is a Tokio IOCP [`tokio::net::windows::named_pipe::NamedPipeServer`] and
/// the child end is an uninherited synchronous
/// [`std::os::windows::io::OwnedHandle`] suitable for explicit handle-list
/// inheritance.
///
/// Must be called within a Tokio runtime context.
#[cfg(windows)]
pub fn create_owner_private_async_sync_pipe_pair(
    role: &str,
    id: &str,
) -> io::Result<(
    tokio::net::windows::named_pipe::NamedPipeServer,
    std::os::windows::io::OwnedHandle,
)> {
    let name = build_pipe_name(role, id)?;
    let sddl = windows_impl::owner_private_pipe_sddl()?;
    open_compute_win32_ipc::create_async_parent_sync_child_pipe_pair(&name, &sddl)
}

#[cfg(windows)]
mod windows_impl {
    use super::{LocalPipeStream, StreamInner, validate_pipe_name};
    use std::io;
    use std::time::{Duration, Instant};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, PipeMode};

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PIPE_BUSY: i32 = 231;
    const MAX_NAMED_PIPE_INSTANCES: usize = 254;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const SYSTEM_SID: &str = "S-1-5-18";
    const ADMINS_SID: &str = "S-1-5-32-544";

    pub(super) struct WindowsPipeListener {
        name: String,
        max_instances: usize,
        message_mode: bool,
        sddl: String,
        current: Option<NamedPipeServer>,
        closed: bool,
    }

    impl WindowsPipeListener {
        pub(super) fn bind(
            name: &str,
            max_instances: usize,
            message_mode: bool,
        ) -> io::Result<Self> {
            validate_pipe_name(name)?;
            if max_instances == 0 || max_instances > MAX_NAMED_PIPE_INSTANCES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("max_instances must be in 1..={MAX_NAMED_PIPE_INSTANCES}"),
                ));
            }
            let sddl = owner_private_pipe_sddl()?;
            let first = create_server_instance(name, &sddl, max_instances, message_mode, true)?;
            Ok(Self {
                name: name.to_owned(),
                max_instances,
                message_mode,
                sddl,
                current: Some(first),
                closed: false,
            })
        }

        pub(super) fn endpoint(&self) -> &str {
            &self.name
        }

        pub(super) async fn accept(&mut self) -> io::Result<LocalPipeStream> {
            if self.closed {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pipe listener is closed",
                ));
            }
            if self.current.is_none() {
                let created = create_server_instance(
                    &self.name,
                    &self.sddl,
                    self.max_instances,
                    self.message_mode,
                    false,
                )?;
                self.current = Some(created);
            }
            if let Err(err) = self
                .current
                .as_mut()
                .expect("listening pipe")
                .connect()
                .await
            {
                self.current.take();
                return Err(err);
            }
            let server = self.current.take().expect("connected pipe");
            // Replenish the next listening instance before handing the accepted
            // connection to the caller (P26-7 section 2 item 2).
            if !self.closed {
                match create_server_instance(
                    &self.name,
                    &self.sddl,
                    self.max_instances,
                    self.message_mode,
                    false,
                ) {
                    Ok(next) => self.current = Some(next),
                    Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        self.current = None;
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(LocalPipeStream {
                inner: StreamInner::Server(server),
            })
        }

        pub(super) fn close(&mut self) {
            self.closed = true;
            self.current.take();
        }

        #[cfg(test)]
        pub(super) fn assert_owner_private_dacl(&self) -> io::Result<()> {
            let server = self
                .current
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no waiting pipe server"))?;
            let sd = win_custody::ObjectSecurityDescriptor::query_kernel_object(server)?;
            let dacl = sd.dacl().map_err(io::Error::other)?;
            let user_sid_str = win_custody::current_user_sid_string()?;
            let user_sid = win_custody::OwnedSid::from_string(&user_sid_str)?;
            let system_sid = win_custody::OwnedSid::from_string(SYSTEM_SID)?;
            let admins_sid = win_custody::OwnedSid::from_string(ADMINS_SID)?;

            let mut has_user = false;
            for ace in dacl.allowed_aces() {
                if ace.trustee_matches(&user_sid) {
                    has_user = true;
                } else if !ace.trustee_matches(&system_sid) && !ace.trustee_matches(&admins_sid) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "pipe DACL contains an unexpected foreign Allow ACE",
                    ));
                }
            }
            if !has_user {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "pipe DACL is missing current user Allow ACE",
                ));
            }
            Ok(())
        }
    }

    pub(super) fn owner_private_pipe_sddl() -> io::Result<String> {
        let user_sid = win_custody::current_user_sid_string()?;
        if user_sid == SYSTEM_SID || user_sid == ADMINS_SID {
            Ok("D:P(A;;FA;;;SY)(A;;FA;;;BA)".to_owned())
        } else {
            Ok(format!("D:P(A;;FA;;;{user_sid})(A;;FA;;;SY)(A;;FA;;;BA)"))
        }
    }

    fn create_server_instance(
        name: &str,
        sddl: &str,
        max_instances: usize,
        message_mode: bool,
        first: bool,
    ) -> io::Result<NamedPipeServer> {
        open_compute_win32_ipc::create_tokio_named_pipe_server_with_sddl(
            name,
            sddl,
            first,
            message_mode,
            max_instances as u32,
        )
    }

    pub(super) async fn connect(
        name: &str,
        timeout: Duration,
        message_mode: bool,
    ) -> io::Result<LocalPipeStream> {
        validate_pipe_name(name)?;
        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_millis(5);
        let mode = if message_mode {
            PipeMode::Message
        } else {
            PipeMode::Byte
        };
        loop {
            match ClientOptions::new()
                .read(true)
                .write(true)
                .pipe_mode(mode)
                .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
                .open(name)
            {
                Ok(client) => {
                    return Ok(LocalPipeStream {
                        inner: StreamInner::Client(client),
                    });
                }
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(ERROR_PIPE_BUSY | ERROR_FILE_NOT_FOUND)
                    ) =>
                {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out connecting to named pipe {name}"),
                        ));
                    };
                    tokio::time::sleep(remaining.min(backoff)).await;
                    backoff = (backoff * 2).min(Duration::from_millis(50));
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::{LocalPipeStream, StreamInner};
    use crate::fs::set_private_file_permissions;
    use crate::path::validate_host_path_syntax;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::net::{UnixListener, UnixStream};

    pub(super) struct UnixPipeListener {
        path: PathBuf,
        endpoint: String,
        listener: Option<UnixListener>,
    }

    impl UnixPipeListener {
        pub(super) fn bind(path: &Path) -> io::Result<Self> {
            validate_host_path_syntax(path)?;
            let listener = UnixListener::bind(path)?;
            set_private_file_permissions(path)?;
            let endpoint = path.to_string_lossy().into_owned();
            Ok(Self {
                path: path.to_owned(),
                endpoint,
                listener: Some(listener),
            })
        }

        pub(super) fn endpoint(&self) -> &str {
            &self.endpoint
        }

        pub(super) async fn accept(&mut self) -> io::Result<LocalPipeStream> {
            let listener = self.listener.as_ref().ok_or_else(|| {
                io::Error::new(io::ErrorKind::BrokenPipe, "socket listener is closed")
            })?;
            let (stream, _) = listener.accept().await?;
            Ok(LocalPipeStream {
                inner: StreamInner::Unix(stream),
            })
        }

        pub(super) fn close(&mut self) {
            if self.listener.take().is_some() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    impl Drop for UnixPipeListener {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub(super) async fn connect(path: &Path, timeout: Duration) -> io::Result<LocalPipeStream> {
        validate_host_path_syntax(path)?;
        let stream = tokio::time::timeout(timeout, UnixStream::connect(path))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socket connect timed out"))??;
        Ok(LocalPipeStream {
            inner: StreamInner::Unix(stream),
        })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CANCEL_TEST_NONCE: AtomicU64 = AtomicU64::new(0);

    #[tokio::test]
    async fn accept_is_cancel_safe_across_timeout() {
        let id = format!(
            "{}-{}",
            std::process::id(),
            CANCEL_TEST_NONCE.fetch_add(1, Ordering::Relaxed)
        );
        let name = build_pipe_name("cancel", &id).unwrap();
        let mut listener = LocalPipeListener::bind(&name, 2).unwrap();

        let timed_out = tokio::time::timeout(Duration::from_millis(25), listener.accept()).await;
        assert!(timed_out.is_err(), "accept should have timed out");

        let client_name = name.clone();
        let client = tokio::spawn(async move {
            let stream = LocalPipeClient::connect(&client_name, Duration::from_secs(2))
                .await
                .unwrap();
            client_exchange_line(
                stream,
                b"ping",
                DEFAULT_MAX_LINE_BYTES,
                Duration::from_secs(2),
            )
            .await
            .unwrap()
        });

        let mut server = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let req = read_line_bounded(&mut server, DEFAULT_MAX_LINE_BYTES, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(req, b"ping");
        server_finish_response(
            server,
            b"pong",
            DEFAULT_MAX_LINE_BYTES,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let resp = client.await.unwrap();
        assert_eq!(resp, b"pong");
        listener.close();
    }
}
