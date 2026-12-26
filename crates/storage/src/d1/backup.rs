//! SQLite Online Backup for standalone D1 backup artifacts.

use super::engine::{D1Engine, identity_error, map_open_error};
use crate::fs;
use open_compute_core::{ErrorCode, PlatformError};
use rusqlite::MAIN_DB;
use std::path::Path;

impl D1Engine {
    /// Create a transactionally consistent standalone snapshot.
    pub fn online_backup(&self, destination: &Path) -> Result<(), PlatformError> {
        if destination.exists() || std::fs::symlink_metadata(destination).is_ok() {
            return Err(backup_error());
        }
        self.with_connection(|source| {
            source
                .backup(MAIN_DB, destination, None)
                .map_err(|error| map_open_error(&error))
        })?;
        fs::chmod(destination, 0o600)?;
        sync_database(destination)?;
        let snapshot = Self::new_uncached(
            destination.to_path_buf(),
            self.instance_id,
            self.resource_id,
            self.quota_bytes,
        );
        let mut verified = snapshot.open()?;
        crate::schema_migrations::inspect(
            &mut verified,
            crate::schema_migrations::DatabaseKind::D1,
        )
        .map_err(|_| super::engine::corrupt_error())?;
        super::engine::verify_identity_metadata(&verified, self.instance_id, self.resource_id)?;
        super::engine::run_quick_check(&verified)?;
        drop(verified);
        remove_sidecars(destination)?;
        sync_database(destination)
    }
}

fn remove_sidecars(database: &Path) -> Result<(), PlatformError> {
    for suffix in ["-wal", "-shm"] {
        let mut name = database.as_os_str().to_os_string();
        name.push(suffix);
        let path = std::path::PathBuf::from(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                fs::validate_owned_file(&path).map_err(|_| identity_error())?;
                std::fs::remove_file(&path).map_err(|_| backup_error())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(backup_error()),
        }
    }
    Ok(())
}

fn backup_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1InternalProtocolError,
        "D1 backup staging invariant failed",
    )
}

fn sync_database(path: &Path) -> Result<(), PlatformError> {
    let file = fs::open_file(path, false, true)?;
    fs::validate_authority_fd(&file)?;
    file.sync_all().map_err(|_| backup_error())?;
    drop(file);
    fs::fsync_dir(path.parent().ok_or_else(backup_error)?)
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
