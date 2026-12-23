//! Data-directory advisory exclusive lock.

use crate::fs;
use open_compute_core::{ErrorCode, PlatformError, StartupId};
use open_compute_host::FileLock;
use serde::Serialize;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Best-effort classification of the backing filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemDurability {
    /// Local disk that appears suitable for advisory locks and fsync.
    ApparentlyLocal,
    /// Network or remote filesystem where lock/durability semantics are weaker.
    NetworkOrRemote,
    /// Classification failed; must not be treated as safe.
    Unclassified,
}

impl From<open_compute_host::FilesystemDurability> for FilesystemDurability {
    fn from(value: open_compute_host::FilesystemDurability) -> Self {
        match value {
            open_compute_host::FilesystemDurability::ApparentlyLocal => Self::ApparentlyLocal,
            open_compute_host::FilesystemDurability::NetworkOrRemote => Self::NetworkOrRemote,
            open_compute_host::FilesystemDurability::Unclassified => Self::Unclassified,
        }
    }
}

impl FilesystemDurability {
    /// Operator warning for `doctor`. [`Self::ApparentlyLocal`] is the only quiet value.
    #[must_use]
    pub fn doctor_warning(self) -> Option<&'static str> {
        match self {
            Self::ApparentlyLocal => None,
            Self::NetworkOrRemote => Some(
                "data directory appears to be on a network filesystem; advisory locks and fsync may not be durable",
            ),
            Self::Unclassified => Some(
                "data directory filesystem type could not be classified; lock and durability safety is not claimed",
            ),
        }
    }
}

#[derive(Serialize)]
struct LockMetadata {
    startup_id: String,
    instance_id: Option<String>,
    pid: u32,
    started_at_unix_ms: u64,
    release_version: String,
}

/// Held exclusive advisory lock on `platform.lock`.
#[derive(Debug)]
pub struct DataDirLock {
    path: PathBuf,
    lock: FileLock,
    startup_id: StartupId,
    durability: FilesystemDurability,
}

impl DataDirLock {
    pub(crate) fn acquire(path: &Path, startup_id: StartupId) -> Result<Self, PlatformError> {
        fs::require_absolute(path)?;
        let file = fs::open_file(path, true, true).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to open data directory lock file",
            )
        })?;
        fs::validate_authority_fd(&file)?;
        let lock = open_compute_host::try_lock_exclusive(file)
            .map_err(|_| {
                PlatformError::new(
                    ErrorCode::PathInvalid,
                    "failed to lock data directory lock file",
                )
            })?
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::DataDirInUse,
                    "data directory exclusive lock is held by another instance",
                )
            })?;
        let durability = classify_durability(path);
        let lock = Self {
            path: path.to_path_buf(),
            lock,
            startup_id,
            durability,
        };
        lock.write_metadata(None)?;
        Ok(lock)
    }

    /// Probe exclusive lock availability without writing metadata or retaining the lock.
    pub fn probe_available(path: &Path) -> Result<bool, PlatformError> {
        Ok(InspectLock::try_acquire(path)?.is_some())
    }

    /// Classify backing filesystem durability without taking the lock.
    #[must_use]
    pub fn classify_path(path: &Path) -> FilesystemDurability {
        classify_durability(path)
    }

    /// Startup generation recorded in the lock diagnostic file.
    #[must_use]
    pub fn startup_id(&self) -> StartupId {
        self.startup_id
    }

    /// Best-effort durability classification for doctor.
    #[must_use]
    pub fn filesystem_durability(&self) -> FilesystemDurability {
        self.durability
    }

    /// Path of the lock file. Ownership is the advisory lock, not this path string.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn write_metadata(&self, instance_id: Option<&str>) -> Result<(), PlatformError> {
        let started_at_unix_ms =
            u64::try_from(open_compute_core::wall_time_ms()).unwrap_or(u64::MAX);
        let meta = LockMetadata {
            startup_id: self.startup_id.to_string(),
            instance_id: instance_id.map(str::to_string),
            pid: std::process::id(),
            started_at_unix_ms,
            release_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        let json = serde_json::to_vec(&meta).map_err(|_| {
            PlatformError::new(
                ErrorCode::ConfigInvalid,
                "failed to encode lock diagnostic metadata",
            )
        })?;
        if (json.len() as u64) >= open_compute_host::DIAGNOSTIC_LOCK_OFFSET {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "lock diagnostic metadata exceeds reserved lock offset",
            ));
        }
        // Write through the held fd so the advisory lock stays on the same file.
        // Contents and PID are diagnostic only and are not treated as ownership.
        let mut file = &*self.lock;
        file.seek(SeekFrom::Start(0))
            .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to seek lock file"))?;
        file.set_len(0).map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to truncate lock file")
        })?;
        file.write_all(&json).map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to write lock metadata")
        })?;
        file.sync_all().map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to fsync lock metadata")
        })?;
        Ok(())
    }
}

/// Non-mutating exclusive advisory lock held for the duration of doctor inspection.
///
/// Never writes lock metadata. Unlocks on drop.
#[derive(Debug)]
pub struct InspectLock {
    _lock: FileLock,
}

impl InspectLock {
    /// Try to acquire a nonblocking exclusive lock without writing metadata.
    ///
    /// Returns `Ok(None)` when another owner holds the platform lock.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>, PlatformError> {
        fs::require_absolute(path)?;
        // Windows `LockFileEx` requires a writable handle even when probing without writing.
        let write = cfg!(windows);
        let file = fs::open_file(path, false, write).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to open data directory lock file",
            )
        })?;
        fs::validate_authority_fd(&file)?;
        let lock = open_compute_host::try_lock_exclusive(file).map_err(|_| {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to lock data directory lock file",
            )
        })?;
        Ok(lock.map(|lock| Self { _lock: lock }))
    }
}

fn classify_durability(path: &Path) -> FilesystemDurability {
    open_compute_host::classify_durability(path).into()
}
