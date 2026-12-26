//! Private `<data_dir>/kv/workerd-do` and `<data_dir>/kv/workerd-blobs` provisioning
//! and pre-boot transparent legacy KV migration.

use open_compute_core::{ErrorCode, PlatformError};
use open_compute_storage::PlatformStorage;
use open_compute_storage::fs as storage_fs;
use open_compute_storage::kv::{
    KvDoMigrationSummary, migrate_storage_legacy_kv_to_workerd_do, workerd_kv_blobs_root,
    workerd_kv_do_storage_root,
};
use std::path::{Path, PathBuf};

const KV_SUBDIR: &str = "kv";

/// Private local directories owned by `workerd`'s built-in `KVNamespace` DO and blob store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerdKvDirs {
    /// `<data_dir>/kv/workerd-do` (`kv-do-storage` directory service).
    pub do_storage: PathBuf,
    /// `<data_dir>/kv/workerd-blobs` (`kv-blobs` directory service).
    pub blobs: PathBuf,
}

/// Provision `<data_dir>/kv/workerd-do` and `<data_dir>/kv/workerd-blobs` as private (`0700`)
/// local directories owned by `workerd`.
///
/// Rust must never open or write files inside these directories while `workerd` is running.
pub fn prepare_workerd_kv_dirs(data_root: &Path) -> Result<WorkerdKvDirs, PlatformError> {
    if !data_root.is_absolute() {
        return Err(kv_unavailable("data root must be absolute"));
    }
    let kv_root = data_root.join(KV_SUBDIR);
    storage_fs::ensure_dir_secure(&kv_root)?;
    let do_storage = workerd_kv_do_storage_root(data_root);
    storage_fs::ensure_dir_secure(&do_storage)?;
    let blobs = workerd_kv_blobs_root(data_root);
    storage_fs::ensure_dir_secure(&blobs)?;
    Ok(WorkerdKvDirs { do_storage, blobs })
}

/// Provision `workerd` KV directories and idempotently migrate any legacy `kv/v1/...` namespaces
/// before `workerd` starts.
pub fn prepare_and_migrate_workerd_kv(
    storage: &PlatformStorage,
) -> Result<(WorkerdKvDirs, KvDoMigrationSummary), PlatformError> {
    let dirs = prepare_workerd_kv_dirs(storage.data_dir().root())?;
    let summary =
        migrate_storage_legacy_kv_to_workerd_do(storage, open_compute_core::wall_time_ms())?;
    if summary.migrated_namespaces > 0 {
        tracing::info!(
            migrated_namespaces = summary.migrated_namespaces,
            skipped_existing_namespaces = summary.skipped_existing_namespaces,
            skipped_missing_legacy_namespaces = summary.skipped_missing_legacy_namespaces,
            migrated_keys = summary.migrated_keys,
            blob_keys = summary.blob_keys,
            skipped_expired_keys = summary.skipped_expired_keys,
            "Migrated legacy SQLite KV namespaces into workerd KV DO storage"
        );
    }
    Ok((dirs, summary))
}

fn kv_unavailable(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::KvUnavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_creates_private_workerd_kv_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = prepare_workerd_kv_dirs(temp.path()).unwrap();
        assert_eq!(dirs.do_storage, temp.path().join("kv").join("workerd-do"));
        assert_eq!(dirs.blobs, temp.path().join("kv").join("workerd-blobs"));
        assert!(dirs.do_storage.is_dir());
        assert!(dirs.blobs.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for dir in [&dirs.do_storage, &dirs.blobs] {
                let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700);
            }
        }
    }

    #[test]
    fn prepare_rejects_relative_data_root() {
        let err = prepare_workerd_kv_dirs(Path::new("relative/data")).unwrap_err();
        assert_eq!(err.code(), ErrorCode::KvUnavailable);
    }
}
