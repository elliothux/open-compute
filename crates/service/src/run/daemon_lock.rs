//! One advisory owner for an OCD scope, independent of instance data locks.

use open_compute_core::{ErrorCode, PlatformError};
use open_compute_host::{FileLock, try_lock_exclusive};
use std::fs::File;
use std::path::Path;

/// Held for the complete lifetime of the scoped daemon.
pub(crate) struct DaemonLock(#[allow(dead_code)] FileLock);

impl DaemonLock {
    pub(crate) fn acquire(root: &Path) -> Result<Self, PlatformError> {
        open_compute_storage::fs::ensure_dir_secure(root)?;
        let path = root.join("ocd.lock");
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags};
            let fd = rustix::fs::open(
                &path,
                OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .map_err(|_| invalid("failed to open OCD lock"))?;
            File::from(fd)
        };
        #[cfg(windows)]
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                let _ = open_compute_host::set_private_file_permissions(&path);
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(false)
                    .truncate(false)
                    .open(&path)
                    .map_err(|_| invalid("failed to open OCD lock"))?
            }
            Err(_) => return Err(invalid("failed to open OCD lock")),
        };
        Self::from_file(file)
    }

    /// Acquire an existing scope without creating directories or writing lock metadata.
    pub(crate) fn acquire_existing(root: &Path) -> Result<Self, PlatformError> {
        Self::validate_root(root)?;
        let path = root.join("ocd.lock");
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags};
            let fd = rustix::fs::open(&path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
                .map_err(|_| invalid("OCD scope lock is unavailable"))?;
            File::from(fd)
        };
        #[cfg(windows)]
        let file = {
            // Windows LockFileEx requires a writable handle even for non-mutating probes.
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(false)
                .truncate(false)
                .open(&path)
                .map_err(|_| invalid("OCD scope lock is unavailable"))?
        };
        Self::from_file(file)
    }

    /// Create only the lock in an already restored scope directory.
    pub(crate) fn acquire_restored(root: &Path) -> Result<Self, PlatformError> {
        Self::validate_root(root)?;
        Self::acquire(root)
    }

    fn validate_root(root: &Path) -> Result<(), PlatformError> {
        let meta =
            std::fs::metadata(root).map_err(|_| invalid("OCD scope directory is unavailable"))?;
        if !meta.file_type().is_dir() {
            return Err(invalid("OCD scope directory must be a directory"));
        }
        Ok(())
    }

    fn from_file(file: File) -> Result<Self, PlatformError> {
        let metadata = file
            .metadata()
            .map_err(|_| invalid("failed to inspect OCD lock"))?;
        if !metadata.is_file() {
            return Err(invalid("OCD lock must be a regular file"));
        }
        let guard = try_lock_exclusive(file)
            .map_err(|_| invalid("OCD scope is already owned by another daemon"))?
            .ok_or_else(|| invalid("OCD scope is already owned by another daemon"))?;
        Ok(Self(guard))
    }
}

fn invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::InstanceRegistryInvalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_owner_per_scope_and_no_lock_unlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ocd");
        let other_root = temp.path().join("other-ocd");
        let first = DaemonLock::acquire(&root).unwrap();
        assert!(DaemonLock::acquire(&root).is_err());
        let other = DaemonLock::acquire(&other_root).unwrap();
        drop(other);
        assert!(root.join("ocd.lock").is_file());
        drop(first);
        let second = DaemonLock::acquire(&root).unwrap();
        assert!(root.join("ocd.lock").is_file());
        drop(second);
    }

    #[test]
    fn existing_scope_lock_is_read_only_and_never_creates_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ocd");
        assert!(DaemonLock::acquire_existing(&root).is_err());
        assert!(!root.exists());
        let live = DaemonLock::acquire(&root).unwrap();
        assert!(DaemonLock::acquire_existing(&root).is_err());
        drop(live);
        let old = std::fs::read(root.join("ocd.lock")).unwrap();
        let offline = DaemonLock::acquire_existing(&root).unwrap();
        assert_eq!(std::fs::read(root.join("ocd.lock")).unwrap(), old);
        drop(offline);
    }

    #[test]
    fn restored_scope_creates_only_its_missing_lock() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ocd");
        assert!(DaemonLock::acquire_restored(&root).is_err());
        assert!(!root.exists());
        open_compute_storage::fs::ensure_dir_secure(&root).unwrap();
        let live = DaemonLock::acquire_restored(&root).unwrap();
        assert!(root.join("ocd.lock").is_file());
        assert!(DaemonLock::acquire_restored(&root).is_err());
        drop(live);
        assert!(DaemonLock::acquire_existing(&root).is_ok());
    }
}
