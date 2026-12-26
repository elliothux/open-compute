//! SQLite Online Backup and restore-as-new identity rewriting.

use super::D1DatabaseRecord;
use super::engine::{
    D1_DATABASE_SCHEMA_VERSION, D1Engine, identity_error, map_open_error, read_session_version,
    write_session_version,
};
use crate::fs;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use rusqlite::{Connection, MAIN_DB, OpenFlags, params};
use std::path::Path;

impl D1Engine {
    /// Verify a completed snapshot without opening it for mutation or creating sidecars.
    pub fn verify_completed_snapshot(
        snapshot: &Path,
        record: &D1DatabaseRecord,
        session_version: u64,
    ) -> Result<(), PlatformError> {
        if record.schema_version != D1_DATABASE_SCHEMA_VERSION
            || record.resource.driver_schema_version != D1_DATABASE_SCHEMA_VERSION
            || !snapshot.is_file()
        {
            return Err(identity_error());
        }
        fs::validate_owned_file(snapshot).map_err(|_| identity_error())?;
        let open_path =
            crate::control_db::canonical_database_path(snapshot).map_err(|_| identity_error())?;
        let uri = crate::control_db::sqlite_readonly_uri(&open_path);
        let mut connection = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|error| map_open_error(&error))?;
        crate::schema_migrations::inspect(
            &mut connection,
            crate::schema_migrations::DatabaseKind::D1,
        )
        .map_err(|_| identity_error())?;
        for (key, expected) in [
            ("format", "open-compute-d1".to_owned()),
            ("resource_id", record.resource.id.to_string()),
            ("instance_id", record.resource.instance_id.to_string()),
        ] {
            let actual: Vec<u8> = connection
                .query_row(
                    "SELECT value FROM __open_compute_meta WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .map_err(|_| identity_error())?;
            if actual != expected.as_bytes() {
                return Err(identity_error());
            }
        }
        if read_session_version(&connection)? != session_version {
            return Err(identity_error());
        }
        let check: String = connection
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(|error| map_open_error(&error))?;
        if check != "ok" {
            return Err(PlatformError::new(
                ErrorCode::D1DatabaseCorrupt,
                "D1 snapshot failed integrity validation",
            ));
        }
        Ok(())
    }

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

    /// Restore a verified snapshot into a new unpublished resource identity.
    pub fn restore_as_new(
        snapshot: &Path,
        destination: &Path,
        instance_id: InstanceId,
        resource_id: ResourceId,
        created_at_ms: i64,
        quota_bytes: u64,
    ) -> Result<Self, PlatformError> {
        if destination.exists()
            || std::fs::symlink_metadata(destination).is_ok()
            || !snapshot.is_file()
            || quota_bytes < 64 * 1024 * 1024
        {
            return Err(backup_error());
        }
        fs::validate_owned_file(snapshot).map_err(|_| backup_error())?;
        let source = Connection::open_with_flags(
            snapshot,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| map_open_error(&error))?;
        let check: String = source
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(|error| map_open_error(&error))?;
        if check != "ok" {
            return Err(PlatformError::new(
                ErrorCode::D1DatabaseCorrupt,
                "D1 backup failed integrity validation",
            ));
        }
        source
            .backup(MAIN_DB, destination, None)
            .map_err(|error| map_open_error(&error))?;
        drop(source);
        fs::chmod(destination, 0o600)?;
        let connection = Connection::open_with_flags(
            destination,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| map_open_error(&error))?;
        super::hardening::configure_connection(&connection, quota_bytes)?;
        let transaction = connection
            .unchecked_transaction()
            .map_err(|error| map_open_error(&error))?;
        for (key, value) in [
            ("instance_id", instance_id.to_string()),
            ("resource_id", resource_id.to_string()),
            ("created_at_ms", created_at_ms.to_string()),
        ] {
            if transaction
                .execute(
                    "UPDATE __open_compute_meta SET value = ?1 WHERE key = ?2",
                    params![value.as_bytes(), key],
                )
                .map_err(|error| map_open_error(&error))?
                != 1
            {
                return Err(identity_error());
            }
        }
        transaction
            .commit()
            .map_err(|error| map_open_error(&error))?;
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .map_err(|error| map_open_error(&error))?;
        drop(connection);
        sync_database(destination)?;
        let engine = Self::new_uncached(
            destination.to_path_buf(),
            instance_id,
            resource_id,
            quota_bytes,
        );
        let mut verified = engine.open()?;
        crate::schema_migrations::inspect(
            &mut verified,
            crate::schema_migrations::DatabaseKind::D1,
        )
        .map_err(|_| super::engine::corrupt_error())?;
        super::engine::verify_identity_metadata(&verified, instance_id, resource_id)?;
        super::engine::run_quick_check(&verified)?;
        drop(verified);
        Ok(engine)
    }

    /// Atomically replace this database with one completed snapshot while retaining identity.
    pub fn restore_in_place(
        &self,
        snapshot: &Path,
        record: &D1DatabaseRecord,
        source_session_version: u64,
        result_session_version: u64,
    ) -> Result<(), PlatformError> {
        Self::verify_completed_snapshot(snapshot, record, source_session_version)?;
        if record.resource.id != self.resource_id
            || record.resource.instance_id != self.instance_id
            || result_session_version <= source_session_version
        {
            return Err(identity_error());
        }
        self.checkpoint(true)?;
        // Drop the retained connection before removing sidecars or renaming a new file over self.path.
        self.close_cached_connection();
        let parent = self.path.parent().ok_or_else(identity_error)?;
        let staging = parent.join(format!(
            ".restore.{}.sqlite",
            uuid::Uuid::now_v7().hyphenated()
        ));
        let result = (|| {
            let source = Connection::open_with_flags(
                snapshot,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| map_open_error(&error))?;
            source
                .backup(MAIN_DB, &staging, None)
                .map_err(|error| map_open_error(&error))?;
            drop(source);
            fs::chmod(&staging, 0o600)?;
            let connection = Connection::open_with_flags(
                &staging,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| map_open_error(&error))?;
            super::hardening::configure_connection(&connection, self.quota_bytes)?;
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| map_open_error(&error))?;
            write_session_version(&transaction, result_session_version)?;
            transaction
                .commit()
                .map_err(|error| map_open_error(&error))?;
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .map_err(|error| map_open_error(&error))?;
            drop(connection);
            remove_sidecars(&staging)?;
            sync_database(&staging)?;
            let staged = Self::new_uncached(
                staging.clone(),
                self.instance_id,
                self.resource_id,
                self.quota_bytes,
            );
            let mut verified = staged.open()?;
            crate::schema_migrations::inspect(
                &mut verified,
                crate::schema_migrations::DatabaseKind::D1,
            )
            .map_err(|_| super::engine::corrupt_error())?;
            super::engine::verify_identity_metadata(&verified, self.instance_id, self.resource_id)?;
            super::engine::run_quick_check(&verified)?;
            if read_session_version(&verified)? != result_session_version {
                return Err(identity_error());
            }
            drop(verified);
            remove_sidecars(&self.path)?;
            std::fs::rename(&staging, &self.path).map_err(|_| backup_error())?;
            fs::fsync_dir(parent)?;
            Self::verify_completed_snapshot(&self.path, record, result_session_version)
        })();
        if result.is_err() && (staging.exists() || std::fs::symlink_metadata(&staging).is_ok()) {
            let _ = std::fs::remove_file(&staging);
        }
        result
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
