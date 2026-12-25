//! Filesystem and caller checks for the private provider endpoint.

use super::contract::invalid;
use open_compute_core::{PlatformError, config::validate_container_socket};
use std::path::Path;
#[cfg(unix)]
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
};

#[cfg(unix)]
pub(super) fn validate_socket(path: &Path, uid: u32) -> Result<(), PlatformError> {
    validate_container_socket(path)?;
    validate_parent(path, uid)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_socket(path: &Path, expected_sid: &str) -> Result<(), PlatformError> {
    validate_container_socket(path)?;
    if !super::contract::is_valid_windows_sid(expected_sid) {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn validate_engine_socket(path: &Path) -> Result<(), PlatformError> {
    validate_container_socket(path)?;
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current).map_err(|_| invalid())?;
        if metadata.file_type().is_symlink() {
            return Err(invalid());
        }
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !metadata.file_type().is_socket()
        || ![0, rustix::process::getuid().as_raw()].contains(&metadata.uid())
        || metadata.mode() & 0o002 != 0
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_engine_socket(path: &Path) -> Result<(), PlatformError> {
    super::contract::validate_windows_engine_pipe(path)
}

pub(super) fn validate_endpoint(path: &Path, health_path: &str) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        let _ = health_path;
        validate_engine_socket(path)
    }
    #[cfg(windows)]
    {
        if health_path == "/open-compute/v1/contract" {
            validate_container_socket(path)
        } else {
            validate_engine_socket(path)
        }
    }
}

#[cfg(unix)]
fn validate_parent(path: &Path, uid: u32) -> Result<(), PlatformError> {
    let parent = path.parent().ok_or_else(invalid)?;
    validate_directory(parent, uid)
}

#[cfg(unix)]
pub(super) fn validate_directory(parent: &Path, uid: u32) -> Result<(), PlatformError> {
    let mut current = PathBuf::new();
    for part in parent.components() {
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current).map_err(|_| invalid())?;
        if !metadata.file_type().is_dir() {
            return Err(invalid());
        }
    }
    let metadata = std::fs::symlink_metadata(parent).map_err(|_| invalid())?;
    if metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_directory(parent: &Path) -> Result<(), PlatformError> {
    if !parent.is_absolute() {
        return Err(invalid());
    }
    let mut current = std::path::PathBuf::new();
    for part in parent.components() {
        current.push(part);
        if matches!(
            part,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&current).map_err(|_| invalid())?;
        if open_compute_host::is_reparse_point(&metadata) || !metadata.file_type().is_dir() {
            return Err(invalid());
        }
    }
    if !open_compute_host::is_private_permissions(parent).map_err(|_| invalid())? {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(unix)]
pub(super) struct BrokerSocket {
    pub(super) listener: Option<tokio::net::UnixListener>,
    path: PathBuf,
    identity: (u64, u64),
}

#[cfg(unix)]
impl BrokerSocket {
    pub(super) fn bind(path: PathBuf, uid: u32) -> Result<Self, PlatformError> {
        validate_container_socket(&path)?;
        validate_parent(&path, uid)?;
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(invalid()),
        }
        let listener = tokio::net::UnixListener::bind(&path).map_err(|_| invalid())?;
        if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_err() {
            let _ = std::fs::remove_file(&path);
            return Err(invalid());
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| invalid())?;
        Ok(Self {
            listener: Some(listener),
            path,
            identity: (metadata.dev(), metadata.ino()),
        })
    }
}

#[cfg(unix)]
impl Drop for BrokerSocket {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.identity)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
pub(super) struct BrokerSocket {
    pub(super) listener: Option<open_compute_host::LocalPipeListener>,
}

#[cfg(windows)]
impl BrokerSocket {
    pub(super) fn bind(path: std::path::PathBuf) -> Result<Self, PlatformError> {
        validate_container_socket(&path)?;
        let name = path.to_str().ok_or_else(invalid)?;
        let listener =
            open_compute_host::LocalPipeListener::bind_message(name, 64).map_err(|_| invalid())?;
        Ok(Self {
            listener: Some(listener),
        })
    }
}

#[cfg(windows)]
pub(super) struct VerifiedPipeStream {
    stream: open_compute_host::LocalPipeStream,
    prefix: Vec<u8>,
    offset: usize,
    eof_sent: bool,
}

#[cfg(windows)]
impl VerifiedPipeStream {
    /// Read the first non-empty chunk before calling `peer_sid()` (required by Win32
    /// `ImpersonateNamedPipeClient`) and verify the caller SID matches `expected_sid`.
    pub(super) async fn verify_peer_sid(
        mut stream: open_compute_host::LocalPipeStream,
        expected_sid: &str,
    ) -> std::io::Result<Self> {
        use tokio::io::AsyncReadExt as _;
        let mut buf = vec![0u8; 4096];
        let count = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "peer read timeout")
            })??;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed before sending data",
            ));
        }
        buf.truncate(count);
        let actual_sid = stream.peer_sid()?;
        if actual_sid != expected_sid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unexpected named pipe caller SID",
            ));
        }
        Ok(Self {
            stream,
            prefix: buf,
            offset: 0,
            eof_sent: false,
        })
    }
}

#[cfg(windows)]
impl tokio::io::AsyncRead for VerifiedPipeStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.offset += to_copy;
            if self.offset == self.prefix.len() {
                self.prefix = Vec::new();
                self.offset = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

// mio 1.2.2 allocates a 4 KiB internal read pool buffer on Windows named pipes
// and drops synchronous ERROR_MORE_DATA payloads in PipeMode::Message.
#[cfg(windows)]
const MAX_MESSAGE_WRITE: usize = 4096;

#[cfg(windows)]
pub(super) struct PipeClientStream {
    stream: open_compute_host::LocalPipeStream,
    max_write: Option<usize>,
    eof_sent: bool,
}

#[cfg(windows)]
impl PipeClientStream {
    pub(super) fn new(stream: open_compute_host::LocalPipeStream, message_mode: bool) -> Self {
        Self {
            stream,
            max_write: message_mode.then_some(MAX_MESSAGE_WRITE),
            eof_sent: false,
        }
    }
}

#[cfg(windows)]
impl tokio::io::AsyncRead for PipeClientStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

#[cfg(windows)]
impl tokio::io::AsyncWrite for PipeClientStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let chunk = match self.max_write {
            Some(limit) => &buf[..buf.len().min(limit)],
            None => buf,
        };
        std::pin::Pin::new(&mut self.stream).poll_write(cx, chunk)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.max_write.is_some() {
            if self.eof_sent {
                return std::task::Poll::Ready(Ok(()));
            }
            return match std::pin::Pin::new(&mut self.stream).poll_write(cx, &[]) {
                std::task::Poll::Ready(Ok(_)) => {
                    self.eof_sent = true;
                    std::task::Poll::Ready(Ok(()))
                }
                std::task::Poll::Ready(Err(error)) => std::task::Poll::Ready(Err(error)),
                std::task::Poll::Pending => std::task::Poll::Pending,
            };
        }
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(windows)]
impl tokio::io::AsyncWrite for VerifiedPipeStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let chunk = &buf[..buf.len().min(MAX_MESSAGE_WRITE)];
        std::pin::Pin::new(&mut self.stream).poll_write(cx, chunk)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.eof_sent {
            return std::task::Poll::Ready(Ok(()));
        }
        match std::pin::Pin::new(&mut self.stream).poll_write(cx, &[]) {
            std::task::Poll::Ready(Ok(_)) => {
                self.eof_sent = true;
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Err(error)) => std::task::Poll::Ready(Err(error)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}
