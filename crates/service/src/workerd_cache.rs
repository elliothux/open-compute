//! Private `<data_dir>/cache/workerd` provisioning and legacy response-cache retirement.

use open_compute_core::{ErrorCode, InstanceId, PlatformError};
use open_compute_storage::fs as storage_fs;
use std::path::{Path, PathBuf};

const CACHE_SUBDIR: &str = "cache";
const ARTIFACTS_SUBDIR: &str = "artifacts";
const WORKERD_CACHE_SUBDIR: &str = "workerd";

/// Provision `<data_dir>/cache/workerd` as a private (`0700`) local directory owned by `workerd`.
///
/// Rust must never open or write files inside this directory while `workerd` is running.
pub fn prepare_workerd_cache_dir(data_root: &Path) -> Result<PathBuf, PlatformError> {
    if !data_root.is_absolute() {
        return Err(cache_unavailable("data root must be absolute"));
    }
    let cache_root = data_root.join(CACHE_SUBDIR);
    storage_fs::ensure_dir_secure(&cache_root)?;
    let workerd_dir = cache_root.join(WORKERD_CACHE_SUBDIR);
    storage_fs::ensure_dir_secure(&workerd_dir)?;
    Ok(workerd_dir)
}

/// Retire legacy per-Worker Rust SQLite response-cache directories on upgrade.
///
/// Legacy response-cache state lived under `<data_dir>/cache/<instance_id>/<worker_id>/cache.sqlite`.
/// Response cache is ephemeral and is now owned by `workerd`'s `CacheDirectory` under
/// `<data_dir>/cache/workerd`. This helper removes only direct `<instance_id>` subdirectories
/// inside `<data_dir>/cache`, leaving `artifacts/`, `workerd/`, and all durable data untouched.
pub fn retire_legacy_response_cache_dirs(data_root: &Path) -> Result<u64, PlatformError> {
    if !data_root.is_absolute() {
        return Err(cache_unavailable("data root must be absolute"));
    }
    let cache_root = data_root.join(CACHE_SUBDIR);
    let Ok(metadata) = std::fs::symlink_metadata(&cache_root) else {
        return Ok(0);
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(cache_unavailable("cache root directory is invalid"));
    }
    let entries = std::fs::read_dir(&cache_root)
        .map_err(|_| cache_unavailable("failed to inspect cache directory"))?;
    let mut retired = 0_u64;
    for entry in entries {
        let entry = entry.map_err(|_| cache_unavailable("failed to read cache directory entry"))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == ARTIFACTS_SUBDIR || name_str == WORKERD_CACHE_SUBDIR {
            continue;
        }
        if name_str.parse::<InstanceId>().is_err() {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|_| cache_unavailable("failed to inspect legacy cache entry"))?;
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        std::fs::remove_dir_all(entry.path())
            .map_err(|_| cache_unavailable("failed to retire legacy response-cache directory"))?;
        retired = retired.saturating_add(1);
    }
    if retired > 0 {
        tracing::info!(
            retired,
            "Retired legacy SQLite response-cache directories for CacheDirectory cutover"
        );
    }
    Ok(retired)
}

fn cache_unavailable(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::CacheUnavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_compute_core::WorkerId;

    #[test]
    fn prepare_creates_private_workerd_cache_dir() {
        let temp = tempfile::tempdir().unwrap();
        let workerd_dir = prepare_workerd_cache_dir(temp.path()).unwrap();
        assert_eq!(workerd_dir, temp.path().join("cache").join("workerd"));
        assert!(workerd_dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&workerd_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn prepare_rejects_relative_data_root() {
        let error = prepare_workerd_cache_dir(Path::new("relative/data")).unwrap_err();
        assert_eq!(error.code(), ErrorCode::CacheUnavailable);
    }

    #[test]
    fn retire_removes_only_legacy_instance_response_cache_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let instance = InstanceId::generate();
        let worker = WorkerId::generate();

        let legacy_worker = root
            .join("cache")
            .join(instance.to_string())
            .join(worker.to_string());
        std::fs::create_dir_all(&legacy_worker).unwrap();
        std::fs::write(legacy_worker.join("cache.sqlite"), b"legacy").unwrap();

        let artifacts_dir = root.join("cache").join("artifacts");
        std::fs::create_dir_all(&artifacts_dir).unwrap();
        std::fs::write(artifacts_dir.join("keep.bin"), b"artifact").unwrap();

        let workerd_dir = prepare_workerd_cache_dir(root).unwrap();
        std::fs::write(workerd_dir.join("entry.bin"), b"workerd").unwrap();

        let control_db = root.join("control.sqlite");
        std::fs::write(&control_db, b"control").unwrap();

        let retired = retire_legacy_response_cache_dirs(root).unwrap();
        assert_eq!(retired, 1);
        assert!(!root.join("cache").join(instance.to_string()).exists());
        assert_eq!(
            std::fs::read(artifacts_dir.join("keep.bin")).unwrap(),
            b"artifact"
        );
        assert_eq!(
            std::fs::read(workerd_dir.join("entry.bin")).unwrap(),
            b"workerd"
        );
        assert_eq!(std::fs::read(&control_db).unwrap(), b"control");

        // Idempotent second run.
        assert_eq!(retire_legacy_response_cache_dirs(root).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn retire_ignores_symlinks_under_cache_dir() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("do-not-delete.txt");
        std::fs::write(&outside_file, b"keep").unwrap();

        let cache_root = temp.path().join("cache");
        std::fs::create_dir_all(&cache_root).unwrap();
        let link = cache_root.join(InstanceId::generate().to_string());
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();

        assert_eq!(retire_legacy_response_cache_dirs(temp.path()).unwrap(), 0);
        assert!(outside_file.exists());
    }
}
