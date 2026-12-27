//! Private `<data_dir>/d1/workerd-do` provisioning and pre-boot transparent legacy D1 migration.

use open_compute_core::{ErrorCode, PlatformError};
use open_compute_storage::PlatformStorage;
use open_compute_storage::d1::{
    D1DoMigrationSummary, migrate_storage_legacy_d1_to_workerd_do, workerd_d1_do_storage_root,
};
use open_compute_storage::fs as storage_fs;
use std::path::{Path, PathBuf};

const D1_SUBDIR: &str = "d1";

/// Provision `<data_dir>/d1/workerd-do` as a private (`0700`) local directory owned by `workerd`.
///
/// Rust must never open or write files inside this directory while `workerd` is running.
pub fn prepare_workerd_d1_dir(data_root: &Path) -> Result<PathBuf, PlatformError> {
    if !data_root.is_absolute() {
        return Err(d1_unavailable("data root must be absolute"));
    }
    let d1_root = data_root.join(D1_SUBDIR);
    storage_fs::ensure_dir_secure(&d1_root)?;
    let do_storage = workerd_d1_do_storage_root(data_root);
    storage_fs::ensure_dir_secure(&do_storage)?;
    Ok(do_storage)
}

/// Provision `workerd`'s D1 DO directory and idempotently migrate any legacy `d1/<inst>/<res>/data.sqlite`
/// databases before `workerd` starts.
///
/// Pre-cutover 6-term `UNION ALL` views or triggers fail with `ErrorCode::SchemaUnsupported`
/// without mutating source databases or marking them `D1_DATABASE_CORRUPT`.
pub fn prepare_and_migrate_workerd_d1(
    storage: &PlatformStorage,
) -> Result<(PathBuf, D1DoMigrationSummary), PlatformError> {
    let do_storage = prepare_workerd_d1_dir(storage.data_dir().root())?;
    let summary = migrate_storage_legacy_d1_to_workerd_do(storage)?;
    if summary.migrated_databases > 0 {
        tracing::info!(
            migrated_databases = summary.migrated_databases,
            skipped_existing_databases = summary.skipped_existing_databases,
            skipped_missing_legacy_databases = summary.skipped_missing_legacy_databases,
            migrated_tables = summary.migrated_tables,
            migrated_rows = summary.migrated_rows,
            "Migrated legacy SQLite D1 databases into workerd D1 DO storage"
        );
    }
    Ok((do_storage, summary))
}

fn d1_unavailable(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ResourceUnavailable, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_creates_private_workerd_d1_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = prepare_workerd_d1_dir(temp.path()).unwrap();
        assert_eq!(dir, temp.path().join("d1").join("workerd-do"));
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn prepare_rejects_relative_data_root() {
        let err = prepare_workerd_d1_dir(Path::new("relative/data")).unwrap_err();
        assert_eq!(err.code(), ErrorCode::ResourceUnavailable);
    }
}
