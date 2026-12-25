//! Cross-platform advisory file locking with RAII unlock-on-drop semantics.
//!
//! On Windows, locks a single byte at [`DIAGNOSTIC_LOCK_OFFSET`] (1 MiB) via
//! `LockFileEx` so diagnostic JSON written at offset `0..len` remains readable
//! by concurrent inspection handles while the lock is held.
//!
//! On Unix, uses `rustix::fs::flock` for open-file-description-scoped locks.

use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};

/// Byte offset locked on Windows so diagnostic metadata at offset `0..len`
/// remains readable while the exclusive lock is held.
pub const DIAGNOSTIC_LOCK_OFFSET: u64 = 1024 * 1024;

/// Owned advisory file lock guard that releases the lock on [`Drop`].
#[derive(Debug)]
pub struct FileLock {
    #[cfg(unix)]
    inner: File,
    #[cfg(windows)]
    inner: file_guard::FileGuard<Box<File>>,
}

impl Deref for FileLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for FileLock {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.inner, rustix::fs::FlockOperation::Unlock);
    }
}

/// Attempts to acquire a non-blocking exclusive advisory lock on `file`.
///
/// Returns `Ok(None)` when another handle already holds a conflicting lock, and
/// propagates permission or I/O errors as `Err`.
///
/// # Windows requirement
///
/// On Windows, `LockFileEx` requires a writable file handle even for
/// non-mutating probes. Callers (such as read-only inspection paths) must open
/// the lock file with read+write access without writing to it.
pub fn try_lock_exclusive(file: File) -> io::Result<Option<FileLock>> {
    #[cfg(unix)]
    {
        try_lock_unix(file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
    }

    #[cfg(windows)]
    {
        try_lock_windows(file, file_guard::Lock::Exclusive)
    }
}

/// Attempts to acquire a non-blocking shared advisory lock on `file`.
///
/// Returns `Ok(None)` when another handle already holds an exclusive lock, and
/// propagates permission or I/O errors as `Err`.
///
/// # Windows requirement
///
/// On Windows, `file-guard`'s `LockFileEx` wrapper requires a writable file
/// handle even for shared locks.
pub fn try_lock_shared(file: File) -> io::Result<Option<FileLock>> {
    #[cfg(unix)]
    {
        try_lock_unix(file, rustix::fs::FlockOperation::NonBlockingLockShared)
    }

    #[cfg(windows)]
    {
        try_lock_windows(file, file_guard::Lock::Shared)
    }
}

#[cfg(unix)]
fn try_lock_unix(file: File, op: rustix::fs::FlockOperation) -> io::Result<Option<FileLock>> {
    match rustix::fs::flock(&file, op) {
        Ok(()) => Ok(Some(FileLock { inner: file })),
        Err(err) if err == rustix::io::Errno::WOULDBLOCK || err == rustix::io::Errno::AGAIN => {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
fn try_lock_windows(file: File, mode: file_guard::Lock) -> io::Result<Option<FileLock>> {
    let offset = usize::try_from(DIAGNOSTIC_LOCK_OFFSET).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "diagnostic lock offset exceeds platform usize",
        )
    })?;
    match file_guard::try_lock(Box::new(file), mode, offset, 1) {
        Ok(guard) => Ok(Some(FileLock { inner: guard })),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}
