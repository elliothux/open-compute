//! P1 host-disk admission and process-local reservation ownership.

use crate::data_dir::DataDir;
use open_compute_core::{
    AdmissionReservation, AdmissionReservations, AdmissionSnapshotV1, DataConfig, ErrorCode,
    HardeningConfig, PlatformError, PlatformMode,
};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

const MODE_SERVING: u8 = 0;
const MODE_DRAINING: u8 = 1;
const MODE_OFFLINE: u8 = 2;
const MAX_STAGING_ENTRIES: u64 = 1_000_000;

/// Platform-wide admission authority for operations that may grow local state.
#[derive(Debug)]
pub struct DiskAdmission {
    soft_reserve_bytes: u64,
    hard_reserve_bytes: u64,
    emergency_reserve_bytes: u64,
    reservations: AdmissionReservations,
    mode: AtomicU8,
}

impl DiskAdmission {
    /// Construct the serving-mode authority from validated configuration.
    #[must_use]
    pub fn new(storage: &DataConfig, hardening: &HardeningConfig) -> Self {
        Self {
            soft_reserve_bytes: storage.free_space_soft_bytes,
            hard_reserve_bytes: storage.free_space_hard_bytes,
            emergency_reserve_bytes: hardening.emergency_reserve_bytes,
            reservations: AdmissionReservations::default(),
            mode: AtomicU8::new(MODE_SERVING),
        }
    }

    /// Capture one immutable decision input from current host and staging state.
    pub fn snapshot(&self, data_dir: &DataDir) -> Result<AdmissionSnapshotV1, PlatformError> {
        let (filesystem_free_bytes, _) = filesystem_space(data_dir.root()).map_err(|_| {
            PlatformError::new(
                ErrorCode::StoragePressure,
                "data directory free space could not be measured",
            )
        })?;
        let owned_staging_bytes = [
            data_dir.version_staging_dir(),
            data_dir.backup_staging_dir(),
            data_dir.root().join("r2-staging"),
        ]
        .iter()
        .try_fold(0_u64, |total, path| {
            Ok::<_, PlatformError>(total.saturating_add(owned_tree_bytes(path)?))
        })?;
        Ok(AdmissionSnapshotV1 {
            schema_version: 1,
            filesystem_free_bytes,
            soft_reserve_bytes: self.soft_reserve_bytes,
            hard_reserve_bytes: self.hard_reserve_bytes,
            emergency_reserve_bytes: self.emergency_reserve_bytes,
            reserved_bytes: self.reservations.bytes(),
            owned_staging_bytes,
            mode: self.mode(),
        })
    }

    /// Atomically reserve bytes, then validate one post-reservation immutable snapshot.
    pub fn reserve(
        &self,
        data_dir: &DataDir,
        bytes: u64,
    ) -> Result<AdmissionReservation, PlatformError> {
        if bytes == 0 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "admission reservation must be greater than zero",
            ));
        }
        let reservation = self.reservations.reserve(bytes)?;
        self.snapshot(data_dir)?.admit(0)?;
        Ok(reservation)
    }

    /// Enter the terminal draining mode. It cannot transition back to serving.
    pub fn begin_draining(&self) {
        let _ = self.mode.compare_exchange(
            MODE_SERVING,
            MODE_DRAINING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Construct an offline-mode authority for an exclusive command owner.
    #[must_use]
    pub fn offline(storage: &DataConfig, hardening: &HardeningConfig) -> Self {
        let value = Self::new(storage, hardening);
        value.mode.store(MODE_OFFLINE, Ordering::Release);
        value
    }

    fn mode(&self) -> PlatformMode {
        match self.mode.load(Ordering::Acquire) {
            MODE_SERVING => PlatformMode::Serving,
            MODE_DRAINING => PlatformMode::Draining,
            _ => PlatformMode::Offline,
        }
    }
}

pub(crate) fn filesystem_space(path: &Path) -> std::io::Result<(u64, u64)> {
    open_compute_host::filesystem_space(path)
}

#[cfg(all(unix, test))]
pub(crate) fn filesystem_space_from_stat(stat: &rustix::fs::StatVfs) -> (u64, u64) {
    (
        stat.f_bavail.saturating_mul(stat.f_frsize),
        stat.f_blocks.saturating_mul(stat.f_frsize),
    )
}

fn owned_tree_bytes(root: &Path) -> Result<u64, PlatformError> {
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(staging_invalid()),
    };
    if open_compute_host::is_reparse_point(&metadata) || !metadata.is_dir() {
        return Err(staging_invalid());
    }
    let mut pending = vec![root.to_path_buf()];
    let mut entries = 0_u64;
    let mut bytes = 0_u64;
    while let Some(directory) = pending.pop() {
        let read = match std::fs::read_dir(&directory) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(staging_invalid()),
        };
        for entry in read {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(staging_invalid()),
            };
            entries = entries.saturating_add(1);
            if entries > MAX_STAGING_ENTRIES {
                return Err(staging_invalid());
            }
            let metadata = match std::fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(staging_invalid()),
            };
            let kind = metadata.file_type();
            if open_compute_host::is_reparse_point(&metadata) {
                return Err(staging_invalid());
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                bytes = bytes
                    .checked_add(metadata.len())
                    .ok_or_else(staging_invalid)?;
            } else {
                return Err(staging_invalid());
            }
        }
    }
    Ok(bytes)
}

fn staging_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::StoragePressure,
        "owned staging directory failed validation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[test]
    fn owned_tree_bytes_tolerates_concurrent_staging_churn() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for worker_id in 0..2 {
            let root = root.clone();
            let stop = Arc::clone(&stop);
            workers.push(thread::spawn(move || {
                let mut iter = 0_u64;
                while !stop.load(Ordering::Acquire) {
                    if let Ok(parts_dir) = tempfile::Builder::new()
                        .prefix(&format!("oc-parts-{worker_id}-"))
                        .tempdir_in(&root)
                    {
                        let _ = tempfile::tempfile_in(parts_dir.path());
                        let transient = parts_dir.path().join(format!("part-{iter}.bin"));
                        let _ = std::fs::write(&transient, b"staging-bytes");
                        let _ = std::fs::remove_file(&transient);
                    }
                    iter = iter.saturating_add(1);
                }
            }));
        }

        let mut scan_result = Ok(0_u64);
        for _ in 0..200 {
            scan_result = owned_tree_bytes(&root);
            if scan_result.is_err() {
                break;
            }
        }
        stop.store(true, Ordering::Release);
        for worker in workers {
            worker.join().expect("churn worker join");
        }
        assert!(
            scan_result.is_ok(),
            "owned_tree_bytes must ignore NotFound from concurrent staging churn, got {scan_result:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owned_tree_bytes_rejects_symlink_in_staging_tree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target.bin");
        std::fs::write(&target, b"data").expect("write target");
        let staging = temp.path().join("staging");
        std::fs::create_dir(&staging).expect("create staging");
        std::os::unix::fs::symlink(&target, staging.join("link.bin")).expect("create symlink");

        let error = owned_tree_bytes(&staging).expect_err("symlink must fail closed");
        assert_eq!(error.code(), ErrorCode::StoragePressure);
    }
}
