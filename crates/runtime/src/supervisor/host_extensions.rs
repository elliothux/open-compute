//! Generation-scoped inherited socket (Unix) or overlapped duplex named pipe (Windows)
//! handoff for the host-extension broker.

use open_compute_core::{ErrorCode, PlatformError, StartupId};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[cfg(unix)]
pub(crate) type BrokerChildHandle = OwnedFd;
#[cfg(windows)]
pub(crate) type BrokerChildHandle = OwnedHandle;

#[cfg(unix)]
pub(crate) type BrokerParentStream = UnixStream;
#[cfg(windows)]
pub(crate) type BrokerParentStream = tokio::net::windows::named_pipe::NamedPipeServer;

#[derive(Default)]
struct State {
    pending: Option<(StartupId, BrokerParentStream)>,
    #[cfg(windows)]
    processes: std::collections::VecDeque<(StartupId, Option<OwnedHandle>)>,
}

/// Publishes exactly one private broker channel for each workerd generation.
#[derive(Clone, Default)]
pub struct HostExtensionBrokerRegistry {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

impl std::fmt::Debug for HostExtensionBrokerRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostExtensionBrokerRegistry")
            .field(
                "pending_generation",
                &self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pending
                    .as_ref()
                    .map(|(generation, _)| generation),
            )
            .finish()
    }
}

impl HostExtensionBrokerRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn prepare(
        &self,
        generation: StartupId,
    ) -> Result<BrokerChildHandle, PlatformError> {
        #[cfg(unix)]
        {
            let (parent, child) = UnixStream::pair().map_err(|_| {
                PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "failed to create host-extension broker socket",
                )
            })?;
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = Some((generation, parent));
            self.changed.notify_waiters();
            Ok(child.into())
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let name = format!(
                r"\\.\pipe\open-compute-hostext-{}-{}",
                std::process::id(),
                uuid::Uuid::now_v7().simple()
            );
            let server = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(&name)
                .map_err(|_| {
                    PlatformError::new(
                        ErrorCode::RuntimeInvalid,
                        "failed to create host-extension broker pipe server",
                    )
                })?;
            // Open the child end with FILE_FLAG_OVERLAPPED without registering it on the parent's
            // Tokio IOCP: Windows forbids binding one kernel FILE_OBJECT to a second IOCP, so
            // using tokio::net::windows::named_pipe::ClientOptions here would cause workerd's
            // NamedPipeClient::from_raw_handle to fail with ERROR_INVALID_PARAMETER (87).
            let client = win_custody::PipeClient::open(
                &name,
                win_custody::PipeAccess::ReadWrite,
                std::time::Instant::now() + std::time::Duration::from_secs(2),
                std::time::Duration::from_millis(5),
            )
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::RuntimeInvalid,
                    "failed to open host-extension broker pipe client",
                )
            })?;
            let handle = std::os::windows::io::AsHandle::as_handle(&client)
                .try_clone_to_owned()
                .map_err(|_| {
                    PlatformError::new(
                        ErrorCode::RuntimeInvalid,
                        "failed to duplicate host-extension broker pipe handle",
                    )
                })?;
            drop(client);
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = Some((generation, server));
            self.changed.notify_waiters();
            Ok(handle)
        }
    }

    /// Take the next workerd generation's broker channel.
    #[cfg(unix)]
    pub async fn take(&self) -> (StartupId, UnixStream) {
        self.take_inner().await
    }

    /// Take the next workerd generation's overlapped broker named pipe server.
    #[cfg(windows)]
    pub async fn take(&self) -> (StartupId, tokio::net::windows::named_pipe::NamedPipeServer) {
        self.take_inner().await
    }

    #[cfg(windows)]
    pub(super) fn publish_process(&self, generation: StartupId, handle: OwnedHandle) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, slot)) = state
            .processes
            .iter_mut()
            .find(|(existing, _)| *existing == generation)
        {
            *slot = Some(handle);
        } else {
            while state.processes.len() >= 16 {
                state.processes.pop_front();
            }
            state.processes.push_back((generation, Some(handle)));
        }
        self.changed.notify_waiters();
    }

    #[cfg(windows)]
    pub(super) fn clear_process(&self, generation: StartupId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state
            .processes
            .iter()
            .any(|(existing, _)| *existing == generation)
        {
            while state.processes.len() >= 16 {
                state.processes.pop_front();
            }
            state.processes.push_back((generation, None));
        }
        self.changed.notify_waiters();
    }

    /// Wait for the Windows process handle published when `generation` spawns.
    ///
    /// Returns `None` if spawning failed or exited before publishing a handle.
    #[cfg(windows)]
    pub async fn wait_process(&self, generation: StartupId) -> Option<OwnedHandle> {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(pos) = state
                    .processes
                    .iter()
                    .position(|(existing, _)| *existing == generation)
                {
                    return state.processes.remove(pos).and_then(|(_, handle)| handle);
                }
            }
            changed.await;
        }
    }

    async fn take_inner(&self) -> (StartupId, BrokerParentStream) {
        loop {
            let changed = self.changed.notified();
            if let Some(value) = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending
                .take()
            {
                return value;
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn publishes_one_connected_socket_for_the_generation() {
        use std::io::{Read, Write};
        let registry = HostExtensionBrokerRegistry::new();
        let generation = StartupId::generate();
        let child = registry.prepare(generation).unwrap();
        let (published, mut parent) = registry.take().await;
        let mut child = UnixStream::from(child);
        child.write_all(b"x").unwrap();
        let mut byte = [0];
        parent.read_exact(&mut byte).unwrap();
        assert_eq!(published, generation);
        assert_eq!(byte, *b"x");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn publishes_one_connected_overlapped_pipe_for_the_generation() {
        use std::os::windows::io::AsRawHandle;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let registry = HostExtensionBrokerRegistry::new();
        let generation = StartupId::generate();
        let child = registry.prepare(generation).unwrap();
        let (published, _parent) = registry.take().await;
        assert_eq!(published, generation);
        assert!(!child.as_raw_handle().is_null());
        drop(child);

        // Verify the same overlapped duplex named-pipe creation pattern transfers bytes bidirectionally.
        let name = format!(
            r"\\.\pipe\open-compute-hostext-test-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        );
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .unwrap();
        let mut client = ClientOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), server.connect())
            .await
            .expect("connect timeout")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), client.write_all(b"x"))
            .await
            .expect("write timeout")
            .unwrap();
        let mut byte = [0u8; 1];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            server.read_exact(&mut byte),
        )
        .await
        .expect("read timeout")
        .unwrap();
        assert_eq!(byte, *b"x");
        tokio::time::timeout(std::time::Duration::from_secs(2), server.write_all(b"y"))
            .await
            .expect("server write timeout")
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_exact(&mut byte),
        )
        .await
        .expect("client read timeout")
        .unwrap();
        assert_eq!(byte, *b"y");
    }
}
