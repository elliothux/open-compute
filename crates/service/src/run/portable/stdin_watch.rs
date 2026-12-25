//! Optional `--lifetime-stdin` pipe EOF watcher without inheriting stdin to children.

use open_compute_core::{ErrorCode, PlatformError};
use tokio::sync::watch;

/// Holds the active stdin-EOF watcher until portable shutdown completes.
///
/// Dropping this guard cancels the watcher immediately so exit never blocks
/// when the parent process keeps the write end open.
pub(super) struct StdinWatchGuard {
    #[cfg(windows)]
    _watcher: open_compute_host::PipeEofWatcher,
    #[cfg(unix)]
    stop_tx: watch::Sender<bool>,
    #[cfg(unix)]
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for StdinWatchGuard {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        self.task.abort();
    }
}

/// Start watching stdin for EOF when `--lifetime-stdin` is enabled.
///
/// When `enabled` is false, stdin is never inspected or read.
pub(super) fn start_if_enabled(
    enabled: bool,
    shutdown_tx: watch::Sender<bool>,
) -> Result<Option<StdinWatchGuard>, PlatformError> {
    if !enabled {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        let handle = open_compute_host::dup_stdin_pipe_noninheritable().map_err(|err| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                if err.kind() == std::io::ErrorKind::InvalidInput {
                    "--lifetime-stdin requires a non-console pipe handle"
                } else {
                    "failed to duplicate --lifetime-stdin pipe handle"
                },
            )
        })?;
        let watcher = open_compute_host::PipeEofWatcher::spawn(handle, move || {
            let _ = shutdown_tx.send(true);
        })
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to start --lifetime-stdin pipe watcher",
            )
        })?;
        Ok(Some(StdinWatchGuard { _watcher: watcher }))
    }
    #[cfg(unix)]
    {
        use rustix::fd::AsFd;
        use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat};
        use rustix::io::fcntl_dupfd_cloexec;
        use std::io::Read;
        use std::os::fd::OwnedFd;
        use tokio::io::unix::AsyncFd;

        let stdin = std::io::stdin();
        let stat = fstat(stdin.as_fd()).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "--lifetime-stdin requires an accessible pipe handle",
            )
        })?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Fifo {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "--lifetime-stdin requires a pipe handle",
            ));
        }
        let dup: OwnedFd = fcntl_dupfd_cloexec(stdin.as_fd(), 0).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to duplicate --lifetime-stdin pipe handle",
            )
        })?;
        let flags = fcntl_getfl(&dup).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to inspect --lifetime-stdin pipe flags",
            )
        })?;
        fcntl_setfl(&dup, flags | OFlags::NONBLOCK).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to configure --lifetime-stdin pipe as non-blocking",
            )
        })?;
        let file = std::fs::File::from(dup);
        let async_fd = AsyncFd::new(file).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to register --lifetime-stdin pipe watcher",
            )
        })?;
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut buf = [0_u8; 256];
            loop {
                let mut guard = tokio::select! {
                    _ = stop_rx.changed() => break,
                    ready = async_fd.readable() => match ready {
                        Ok(guard) => guard,
                        Err(_) => {
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                    }
                };
                match guard.get_inner().read(&mut buf) {
                    Ok(0) => {
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        guard.clear_ready();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                }
            }
        });
        Ok(Some(StdinWatchGuard { stop_tx, task }))
    }
}
