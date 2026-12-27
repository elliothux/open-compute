//! Fail-closed fresh-host restore staging and atomic publication.

use crate::control_db::ControlDb;
use crate::inspect::inspect_control_db;
use crate::scheduler::inspect_scheduler_db;
use open_compute_core::{
    ErrorCode, InstanceId, PlatformError, PlatformSnapshotManifestV1, ResourceId, SnapshotFileRole,
};
use open_compute_host::FileLock;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr as _;
use uuid::Uuid;

/// Exclusive owner of a fresh-host sibling staging directory.
#[derive(Debug)]
pub struct RestoreTarget {
    target: PathBuf,
    parent: PathBuf,
    staging: PathBuf,
    staging_id: String,
    _lock: FileLock,
    published: bool,
}

impl RestoreTarget {
    /// Validate a nonexistent or empty target, lock its canonical parent, and create staging.
    pub fn acquire(target: &Path) -> Result<Self, PlatformError> {
        crate::fs::require_absolute(target)?;
        if target
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(restore_invalid());
        }
        let parent = target.parent().ok_or_else(restore_invalid)?;
        let canonical_parent =
            crate::fs::canonicalize_local(parent).map_err(|_| restore_invalid())?;
        if canonical_parent != parent {
            return Err(restore_invalid());
        }
        crate::fs::validate_owned_dir(&canonical_parent)?;
        let name = target
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or_else(restore_invalid)?;
        validate_empty_target(target)?;
        let lock_path = canonical_parent.join(format!(".{name}.restore.lock"));
        let lock_file = open_compute_host::open_regular_nofollow(&lock_path, true, true, false)
            .map_err(|_| restore_invalid())?;
        crate::fs::validate_authority_fd(&lock_file)?;
        let lock = open_compute_host::try_lock_exclusive(lock_file)
            .map_err(|_| restore_invalid())?
            .ok_or_else(|| {
                PlatformError::new(
                    ErrorCode::DataDirInUse,
                    "restore target is owned by another offline command",
                )
            })?;
        validate_empty_target(target)?;
        let staging_id = Uuid::now_v7().hyphenated().to_string();
        let staging = canonical_parent.join(format!(".{name}.restore-{staging_id}"));
        std::fs::create_dir(&staging).map_err(|_| restore_invalid())?;
        crate::fs::chmod(&staging, 0o700)?;
        crate::fs::validate_owned_dir(&staging)?;
        Ok(Self {
            target: target.to_path_buf(),
            parent: canonical_parent,
            staging,
            staging_id,
            _lock: lock,
            published: false,
        })
    }

    /// Absolute owned staging root.
    #[must_use]
    pub fn staging_root(&self) -> &Path {
        &self.staging
    }

    /// Create restrictive ancestors and return a path for one validated manifest entry.
    pub fn destination_for(&self, relative: &str) -> Result<PathBuf, PlatformError> {
        if !open_compute_core::valid_restore_path(relative) {
            return Err(restore_invalid());
        }
        let destination = self.staging.join(relative);
        let parent = destination.parent().ok_or_else(restore_invalid)?;
        let mut current = self.staging.clone();
        for component in parent
            .strip_prefix(&self.staging)
            .map_err(|_| restore_invalid())?
            .components()
        {
            let Component::Normal(value) = component else {
                return Err(restore_invalid());
            };
            current.push(value);
            if !current.exists() {
                std::fs::create_dir(&current).map_err(|_| restore_invalid())?;
                crate::fs::chmod(&current, 0o700)?;
            }
            crate::fs::validate_owned_dir(&current)?;
        }
        if destination.exists() || std::fs::symlink_metadata(&destination).is_ok() {
            return Err(restore_invalid());
        }
        Ok(destination)
    }

    /// Validate restored local authority and atomically install the complete data directory.
    pub fn validate_and_publish(
        mut self,
        manifest: &PlatformSnapshotManifestV1,
        master_key_fingerprint: &str,
        sqlite_busy_timeout_ms: u64,
        receipt: &[u8],
    ) -> Result<PathBuf, PlatformError> {
        validate_staging(
            &self.staging,
            manifest,
            master_key_fingerprint,
            sqlite_busy_timeout_ms,
        )?;
        restore_artifact_directories(&self.staging, manifest)?;
        // Legacy scheduler files remain untouched for the startup import.
        if !self.staging.join("scheduler.sqlite").exists() {
            normalize_restored_scheduler(
                &self.staging.join("control.sqlite"),
                sqlite_busy_timeout_ms,
                manifest.created_at_ms,
                manifest
                    .instance_id
                    .parse()
                    .map_err(|_| restore_invalid())?,
            )?;
        }
        normalize_restored_hybrid_do_sqlite(&self.staging, manifest, sqlite_busy_timeout_ms)?;
        reconcile_restored_d1_state(
            &self.staging.join("control.sqlite"),
            sqlite_busy_timeout_ms,
            manifest.created_at_ms,
        )?;
        crate::data_dir::initialize_restored_layout(&self.staging).map_err(|error| {
            restore_stage(
                &error,
                "restore excluded local layout could not be recreated",
            )
        })?;
        let operations = self.staging.join("operations");
        std::fs::create_dir(&operations).map_err(|_| restore_invalid())?;
        crate::fs::chmod(&operations, 0o700)?;
        crate::fs::atomic_write(&operations.join("last-restore.json"), receipt)?;
        sync_tree(&self.staging)?;
        validate_empty_target(&self.target)?;
        if self.target.exists() {
            std::fs::remove_dir(&self.target).map_err(|_| restore_invalid())?;
        }
        std::fs::rename(&self.staging, &self.target).map_err(|_| restore_invalid())?;
        crate::fs::fsync_dir(&self.parent)?;
        self.published = true;
        Ok(self.target.clone())
    }
}

impl Drop for RestoreTarget {
    fn drop(&mut self) {
        // Failure staging is intentionally retained for explicit, exact operator cleanup.
        if !self.published {
            let _ = crate::restore_cleanup::record_restore_failure(
                &self.target,
                &self.parent,
                &self.staging_id,
            );
        }
    }
}

fn validate_staging(
    root: &Path,
    manifest: &PlatformSnapshotManifestV1,
    master_key_fingerprint: &str,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    if !manifest.source_release.validate() {
        return Err(restore_invalid());
    }
    let expected_paths: BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|file| file.restore_path.as_str())
        .collect();
    let actual_paths = enumerate_regular_files(root)
        .map_err(|error| restore_stage(&error, "restore staged file inventory is invalid"))?;
    if expected_paths != actual_paths.iter().map(String::as_str).collect() {
        return Err(PlatformError::new(
            ErrorCode::RestoreInvalid,
            "restore staged file inventory does not match the authenticated manifest",
        ));
    }
    for entry in &manifest.files {
        let path = root.join(&entry.restore_path);
        crate::fs::validate_owned_file(&path)
            .map_err(|error| restore_stage(&error, "restore staged file ownership is invalid"))?;
        let metadata = std::fs::metadata(&path).map_err(|_| restore_invalid())?;
        if metadata.len() != entry.size || hash_file(&path)? != entry.sha256 {
            return Err(PlatformError::new(
                ErrorCode::RestoreInvalid,
                "restore staged file bytes do not match the authenticated manifest",
            ));
        }
        if !matches!(
            entry.role,
            SnapshotFileRole::DurableObjectFile | SnapshotFileRole::ArtifactGitFile
        ) || entry.restore_path.starts_with("kv/workerd-do/")
            || entry.restore_path.starts_with("d1/workerd-do/")
        {
            sqlite_quick_check(&path, busy_timeout_ms)
                .map_err(|error| restore_stage(&error, "restore staged SQLite file is invalid"))?;
        }
    }
    let (_control_schema, identity) =
        inspect_control_db(&root.join("control.sqlite"), busy_timeout_ms)
            .map_err(|error| restore_stage(&error, "restore control authority is invalid"))?;
    if identity.instance_id.to_string() != manifest.instance_id
        || identity.master_key_id != master_key_fingerprint
    {
        return Err(PlatformError::new(
            ErrorCode::RestoreInvalid,
            "restore control identity does not match the authenticated manifest",
        ));
    }
    if root.join("scheduler.sqlite").exists() {
        let mut legacy = Connection::open_with_flags(
            root.join("scheduler.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| restore_invalid())?;
        crate::schema_migrations::inspect(
            &mut legacy,
            crate::schema_migrations::DatabaseKind::Scheduler,
        )
        .map_err(|error| restore_stage(&error, "restore scheduler authority is invalid"))?;
    } else {
        crate::scheduler::inspect_scheduler_schema_version(
            &root.join("control.sqlite"),
            busy_timeout_ms,
        )
        .map_err(|error| restore_stage(&error, "restore scheduler authority is invalid"))?;
    }
    validate_resource_catalog(root, busy_timeout_ms, manifest)
        .map_err(|error| restore_stage(&error, "restore resource catalog is invalid"))?;
    validate_artifact_catalog(root, busy_timeout_ms, manifest)
        .map_err(|error| restore_stage(&error, "restore Artifacts catalog is invalid"))
}

fn validate_artifact_catalog(
    root: &Path,
    busy_timeout_ms: u64,
    manifest: &PlatformSnapshotManifestV1,
) -> Result<(), PlatformError> {
    let control = ControlDb::open_readonly(&root.join("control.sqlite"), busy_timeout_ms)?;
    let expected = control.with_read(|connection| {
        let mut statement = connection
            .prepare(
                "SELECT id, state FROM artifact_repositories
                 WHERE state != 'tombstoned' ORDER BY id",
            )
            .map_err(|_| restore_invalid())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| restore_invalid())?;
        let mut expected = BTreeSet::new();
        for row in rows {
            let (id, state) = row.map_err(|_| restore_invalid())?;
            if state != "ready"
                || open_compute_core::ArtifactRepoId::from_str(&id).is_err()
                || !expected.insert(id)
            {
                return Err(restore_invalid());
            }
        }
        Ok(expected)
    })?;
    let mut actual = BTreeSet::new();
    let mut required = BTreeSet::new();
    for entry in manifest
        .files
        .iter()
        .filter(|entry| entry.role == SnapshotFileRole::ArtifactGitFile)
    {
        actual.insert(entry.logical_id.clone());
        if entry.restore_path.ends_with("/HEAD")
            || entry.restore_path.ends_with("/config")
            || entry.restore_path.ends_with("/description")
        {
            required.insert((
                entry.logical_id.clone(),
                entry
                    .restore_path
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
            ));
        }
    }
    if actual != expected
        || expected.iter().any(|id| {
            ["HEAD", "config", "description"]
                .iter()
                .any(|name| !required.contains(&(id.clone(), (*name).to_owned())))
        })
    {
        return Err(restore_invalid());
    }
    Ok(())
}

fn restore_artifact_directories(
    root: &Path,
    manifest: &PlatformSnapshotManifestV1,
) -> Result<(), PlatformError> {
    let ids = manifest
        .files
        .iter()
        .filter(|entry| entry.role == SnapshotFileRole::ArtifactGitFile)
        .map(|entry| entry.logical_id.as_str())
        .collect::<BTreeSet<_>>();
    for id in ids {
        let repository = root.join("artifacts").join("git").join(format!("{id}.git"));
        for relative in [
            "branches",
            "hooks",
            "info",
            "objects",
            "objects/info",
            "objects/pack",
            "refs",
            "refs/heads",
            "refs/tags",
        ] {
            let path = repository.join(relative);
            if !path.exists() {
                std::fs::create_dir(&path).map_err(|_| restore_invalid())?;
                crate::fs::chmod(&path, 0o700)?;
            }
            crate::fs::validate_owned_dir(&path)?;
        }
    }
    Ok(())
}

fn validate_resource_catalog(
    root: &Path,
    busy_timeout_ms: u64,
    manifest: &PlatformSnapshotManifestV1,
) -> Result<(), PlatformError> {
    let control = ControlDb::open_readonly(&root.join("control.sqlite"), busy_timeout_ms)?;
    let (catalog_rows, d1_snapshot_keys) = control.with_read(|connection| {
        let mut statement = connection
            .prepare(
                "SELECT (SELECT instance_id FROM instance_identity), r.id, r.kind,
                        COALESCE(k.storage_key, d.storage_key, v.storage_key, a.storage_key)
                 FROM resources r
                 LEFT JOIN kv_namespaces k ON k.resource_id = r.id
                 LEFT JOIN d1_databases d ON d.resource_id = r.id
                 LEFT JOIN vectorize_indexes v ON v.resource_id = r.id
                 LEFT JOIN ai_search_instances a ON a.resource_id = r.id
                 WHERE r.state != 'tombstoned'
                   AND r.kind IN ('kv_namespace', 'd1_database', 'vectorize_index', 'ai_search_instance')
                 ORDER BY r.kind, (SELECT instance_id FROM instance_identity), r.id",
            )
            .map_err(|_| restore_invalid())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|_| restore_invalid())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| restore_invalid())?;
        let mut d1_keys = BTreeSet::new();
        if crate::schema_migrations::table_exists(connection, "d1_snapshots").unwrap_or(false) {
            let mut snap_stmt = connection
                .prepare("SELECT snapshot_key FROM d1_snapshots ORDER BY snapshot_key")
                .map_err(|_| restore_invalid())?;
            let snap_rows = snap_stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| restore_invalid())?;
            for row in snap_rows {
                let key = row.map_err(|_| restore_invalid())?;
                let rel = key.strip_prefix("v1/").ok_or_else(restore_invalid)?;
                d1_keys.insert(format!("d1/{rel}"));
            }
        }
        Ok((rows, d1_keys))
    })?;

    let mut expected_legacy = BTreeMap::new();
    let mut allowed_kv_actors: BTreeMap<String, String> = BTreeMap::new();
    let mut allowed_d1_actors: BTreeMap<String, String> = BTreeMap::new();
    let mut allowed_d1_history_resources: BTreeSet<(String, String)> = BTreeSet::new();
    let has_hybrid_kv = manifest
        .files
        .iter()
        .any(|entry| entry.restore_path.starts_with("kv/workerd-do/"));
    let has_hybrid_d1 = manifest
        .files
        .iter()
        .any(|entry| entry.restore_path.starts_with("d1/workerd-do/"));
    let manifest_paths: BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|entry| entry.restore_path.as_str())
        .collect();

    for (instance, resource, kind, storage_key) in catalog_rows {
        let instance = InstanceId::from_str(&instance).map_err(|_| restore_invalid())?;
        let resource = ResourceId::from_str(&resource).map_err(|_| restore_invalid())?;
        if storage_key != format!("v1/{instance}/{resource}/data.sqlite") {
            return Err(restore_invalid());
        }
        match kind.as_str() {
            "kv_namespace" => {
                let ns_name = crate::kv::workerd_kv_namespace_name(instance, resource);
                let actor_hex =
                    crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &ns_name);
                let hybrid_path = format!(
                    "kv/workerd-do/{}/{actor_hex}.sqlite",
                    crate::kv::KV_DO_UNIQUE_KEY
                );
                let legacy_path = format!("kv/{instance}/{resource}/data.sqlite");
                let has_hybrid = manifest_paths.contains(hybrid_path.as_str());
                let has_legacy = manifest_paths.contains(legacy_path.as_str());
                if has_hybrid && has_legacy {
                    return Err(restore_invalid());
                }
                if has_hybrid {
                    allowed_kv_actors.insert(actor_hex, resource.to_string());
                } else if has_legacy || !has_hybrid_kv {
                    expected_legacy.insert(resource.to_string(), legacy_path);
                }
            }
            "d1_database" => {
                allowed_d1_history_resources.insert((instance.to_string(), resource.to_string()));
                let db_name = crate::d1::workerd_d1_database_name(instance, resource);
                let actor_hex =
                    crate::d1::workerd_actor_id_hex(crate::d1::D1_DO_UNIQUE_KEY, &db_name);
                let hybrid_path = format!(
                    "d1/workerd-do/{}/{actor_hex}.sqlite",
                    crate::d1::D1_DO_UNIQUE_KEY
                );
                let legacy_path = format!("d1/{instance}/{resource}/data.sqlite");
                let has_hybrid = manifest_paths.contains(hybrid_path.as_str());
                let has_legacy = manifest_paths.contains(legacy_path.as_str());
                if has_hybrid && has_legacy {
                    return Err(restore_invalid());
                }
                if has_hybrid {
                    allowed_d1_actors.insert(actor_hex, resource.to_string());
                } else if has_legacy || !has_hybrid_d1 {
                    expected_legacy.insert(resource.to_string(), legacy_path);
                }
            }
            "vectorize_index" => {
                expected_legacy.insert(
                    resource.to_string(),
                    format!("vectorize/{instance}/{resource}/data.sqlite"),
                );
            }
            "ai_search_instance" => {
                expected_legacy.insert(
                    resource.to_string(),
                    format!("ai-search/{instance}/{resource}/data.sqlite"),
                );
            }
            _ => return Err(restore_invalid()),
        }
    }

    let actual_legacy: BTreeMap<String, String> = manifest
        .files
        .iter()
        .filter(|entry| {
            matches!(
                entry.role,
                SnapshotFileRole::KvSqlite
                    | SnapshotFileRole::D1Sqlite
                    | SnapshotFileRole::VectorizeSqlite
                    | SnapshotFileRole::AiSearchSqlite
            )
        })
        .map(|entry| (entry.logical_id.clone(), entry.restore_path.clone()))
        .collect();
    if expected_legacy != actual_legacy {
        return Err(restore_invalid());
    }
    for key in &d1_snapshot_keys {
        if !manifest_paths.contains(key.as_str()) {
            return Err(restore_invalid());
        }
    }
    for entry in manifest.files.iter().filter(|entry| {
        matches!(
            entry.role,
            SnapshotFileRole::KvSqlite
                | SnapshotFileRole::D1Sqlite
                | SnapshotFileRole::VectorizeSqlite
                | SnapshotFileRole::AiSearchSqlite
        )
    }) {
        validate_owned_resource_db(root, entry, busy_timeout_ms)?;
    }

    let kv_blobs_root = crate::kv::workerd_kv_blobs_root(root);
    for entry in manifest
        .files
        .iter()
        .filter(|entry| entry.role == SnapshotFileRole::DurableObjectFile)
    {
        let segments = entry.restore_path.split('/').collect::<Vec<_>>();
        match segments.as_slice() {
            ["kv", "workerd-do", unique_key, file_name]
                if *unique_key == crate::kv::KV_DO_UNIQUE_KEY =>
            {
                if *file_name == "metadata.sqlite" {
                    continue;
                }
                let actor_hex = file_name
                    .strip_suffix(".sqlite")
                    .ok_or_else(restore_invalid)?;
                if allowed_kv_actors.get(actor_hex).map(String::as_str)
                    != Some(entry.logical_id.as_str())
                {
                    return Err(restore_invalid());
                }
                let path =
                    crate::control_db::canonical_database_path(&root.join(&entry.restore_path))?;
                let conn = Connection::open_with_flags(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )
                .map_err(|_| restore_invalid())?;
                conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
                    .map_err(|_| restore_invalid())?;
                crate::kv::verify_workerd_kv_do_preflight_snapshot(
                    &conn,
                    &kv_blobs_root,
                    actor_hex,
                )
                .map_err(|_| restore_invalid())?;
            }
            ["kv", "workerd-blobs", actor_hex, "b", _] => {
                if allowed_kv_actors.get(*actor_hex).map(String::as_str)
                    != Some(entry.logical_id.as_str())
                {
                    return Err(restore_invalid());
                }
            }
            ["d1", "workerd-do", unique_key, file_name]
                if *unique_key == crate::d1::D1_DO_UNIQUE_KEY =>
            {
                if *file_name == "metadata.sqlite" {
                    continue;
                }
                let actor_hex = file_name
                    .strip_suffix(".sqlite")
                    .ok_or_else(restore_invalid)?;
                if allowed_d1_actors.get(actor_hex).map(String::as_str)
                    != Some(entry.logical_id.as_str())
                {
                    return Err(restore_invalid());
                }
                let path =
                    crate::control_db::canonical_database_path(&root.join(&entry.restore_path))?;
                let compat = crate::d1::check_d1_compound_select_compatibility(&path)
                    .map_err(|_| restore_invalid())?;
                if !compat.is_compatible() {
                    return Err(restore_invalid());
                }
            }
            ["d1", inst, res, "history", _]
                if !allowed_d1_history_resources
                    .contains(&((*inst).to_owned(), (*res).to_owned())) =>
            {
                return Err(restore_invalid());
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_owned_resource_db(
    root: &Path,
    entry: &open_compute_core::SnapshotFileV1,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    let path = crate::control_db::canonical_database_path(&root.join(&entry.restore_path))?;
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| restore_invalid())?;
    connection
        .busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
        .map_err(|_| restore_invalid())?;
    let kind = match entry.role {
        SnapshotFileRole::KvSqlite => crate::schema_migrations::DatabaseKind::Kv,
        SnapshotFileRole::D1Sqlite => crate::schema_migrations::DatabaseKind::D1,
        SnapshotFileRole::VectorizeSqlite => crate::schema_migrations::DatabaseKind::Vectorize,
        SnapshotFileRole::AiSearchSqlite => crate::schema_migrations::DatabaseKind::AiSearch,
        SnapshotFileRole::ArtifactGitFile | SnapshotFileRole::DurableObjectFile => {
            return Err(restore_invalid());
        }
        _ => return Err(restore_invalid()),
    };
    crate::schema_migrations::inspect(&mut connection, kind).map_err(|_| restore_invalid())?;
    let resource_id = match entry.role {
        SnapshotFileRole::KvSqlite => connection
            .query_row(
                "SELECT value FROM kv_meta WHERE key='resource_id'",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(|_| restore_invalid())?,
        SnapshotFileRole::D1Sqlite => connection
            .query_row(
                "SELECT value FROM __open_compute_meta WHERE key='resource_id'",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(|_| restore_invalid())?,
        SnapshotFileRole::VectorizeSqlite => connection
            .query_row(
                "SELECT resource_id FROM index_meta WHERE singleton=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(String::into_bytes)
            .map_err(|_| restore_invalid())?,
        SnapshotFileRole::AiSearchSqlite => connection
            .query_row(
                "SELECT resource_id FROM instance_meta WHERE singleton=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .map(String::into_bytes)
            .map_err(|_| restore_invalid())?,
        SnapshotFileRole::ArtifactGitFile | SnapshotFileRole::DurableObjectFile => {
            return Err(restore_invalid());
        }
        _ => return Err(restore_invalid()),
    };
    if resource_id != entry.logical_id.as_bytes() {
        return Err(restore_invalid());
    }
    Ok(())
}

fn validate_empty_target(target: &Path) -> Result<(), PlatformError> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata)
            if metadata.file_type().is_dir() && !open_compute_host::is_reparse_point(&metadata) =>
        {
            if std::fs::read_dir(target)
                .map_err(|_| restore_invalid())?
                .next()
                .is_some()
            {
                return Err(restore_invalid());
            }
            Ok(())
        }
        Ok(_) => Err(restore_invalid()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(restore_invalid()),
    }
}

fn enumerate_regular_files(root: &Path) -> Result<BTreeSet<String>, PlatformError> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).map_err(|_| restore_invalid())? {
            let entry = entry.map_err(|_| restore_invalid())?;
            let metadata =
                std::fs::symlink_metadata(entry.path()).map_err(|_| restore_invalid())?;
            let kind = metadata.file_type();
            if open_compute_host::is_reparse_point(&metadata) || !(kind.is_dir() || kind.is_file())
            {
                return Err(restore_invalid());
            }
            if kind.is_dir() {
                crate::fs::validate_owned_dir(&entry.path())?;
                pending.push(entry.path());
            } else {
                let path = entry.path();
                let mut segments = Vec::new();
                for component in path
                    .strip_prefix(root)
                    .map_err(|_| restore_invalid())?
                    .components()
                {
                    let Component::Normal(segment) = component else {
                        return Err(restore_invalid());
                    };
                    segments.push(segment.to_str().ok_or_else(restore_invalid)?);
                }
                files.insert(segments.join("/"));
            }
        }
    }
    Ok(files)
}

fn sqlite_quick_check(path: &Path, busy_timeout_ms: u64) -> Result<(), PlatformError> {
    let open_path = crate::control_db::canonical_database_path(path)?;
    let connection = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| restore_invalid())?;
    connection
        .busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
        .map_err(|_| restore_invalid())?;
    let result: String = connection
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|_| restore_invalid())?;
    if result != "ok" {
        return Err(restore_invalid());
    }
    Ok(())
}

fn normalize_restored_hybrid_do_sqlite(
    root: &Path,
    manifest: &PlatformSnapshotManifestV1,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    for entry in &manifest.files {
        if entry.role == SnapshotFileRole::DurableObjectFile
            && (entry.restore_path.starts_with("kv/workerd-do/")
                || entry.restore_path.starts_with("d1/workerd-do/"))
            && entry.restore_path.ends_with(".sqlite")
        {
            let path = root.join(&entry.restore_path);
            let open_path = crate::control_db::canonical_database_path(&path)?;
            let conn = Connection::open_with_flags(
                open_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|_| restore_invalid())?;
            conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
                .map_err(|_| restore_invalid())?;
            conn.pragma_update(None, "journal_mode", "WAL")
                .and_then(|()| conn.pragma_update(None, "synchronous", "FULL"))
                .map_err(|_| restore_invalid())?;
            conn.close().map_err(|_| restore_invalid())?;
        }
    }
    Ok(())
}

fn reconcile_restored_d1_state(
    control_path: &Path,
    busy_timeout_ms: u64,
    now_ms: i64,
) -> Result<(), PlatformError> {
    let open_path = crate::control_db::canonical_database_path(control_path)?;
    let mut conn = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| restore_invalid())?;
    conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
        .map_err(|_| restore_invalid())?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|_| restore_invalid())?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| restore_invalid())?;
    if crate::schema_migrations::table_exists(&tx, "d1_transfer_sessions").unwrap_or(false) {
        tx.execute(
            "UPDATE d1_transfer_sessions
             SET state = 'failed',
                 updated_at_ms = MAX(updated_at_ms, ?1),
                 completed_at_ms = MAX(updated_at_ms, ?1),
                 error_code = 'RESOURCE_UNAVAILABLE'
             WHERE state IN ('preparing', 'uploading', 'uploaded', 'ingesting')",
            [now_ms.max(0)],
        )
        .map_err(|_| restore_invalid())?;
    }
    if crate::schema_migrations::table_exists(&tx, "d1_restore_intents").unwrap_or(false) {
        tx.execute("DELETE FROM d1_restore_intents", [])
            .map_err(|_| restore_invalid())?;
    }
    tx.commit().map_err(|_| restore_invalid())?;
    Ok(())
}

fn normalize_restored_scheduler(
    path: &Path,
    busy_timeout_ms: u64,
    now_ms: i64,
    instance_id: InstanceId,
) -> Result<(), PlatformError> {
    drop(
        crate::scheduler::SchedulerStore::open(path, busy_timeout_ms, now_ms, instance_id)
            .map_err(|error| {
                restore_stage(
                    &error,
                    "restore scheduler runtime mode could not be initialized",
                )
            })?,
    );
    let inspection = inspect_scheduler_db(path, busy_timeout_ms, now_ms).map_err(|error| {
        restore_stage(
            &error,
            "restore scheduler runtime mode could not be verified",
        )
    })?;
    if !inspection.journal_mode.eq_ignore_ascii_case("wal")
        || inspection.synchronous != 2
        || inspection.invalid_rows != 0
    {
        return Err(restore_invalid());
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String, PlatformError> {
    let mut file = File::open(path).map_err(|_| restore_invalid())?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|_| restore_invalid())?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex::encode(digest.finalize()))
}

fn sync_tree(root: &Path) -> Result<(), PlatformError> {
    let mut directories = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        directories.push(directory.clone());
        for entry in std::fs::read_dir(&directory).map_err(|_| restore_invalid())? {
            let entry = entry.map_err(|_| restore_invalid())?;
            let kind = entry.file_type().map_err(|_| restore_invalid())?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                crate::fs::sync_file(&entry.path()).map_err(|_| restore_invalid())?;
            } else {
                return Err(restore_invalid());
            }
        }
    }
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        crate::fs::fsync_dir(&directory)?;
    }
    Ok(())
}

fn restore_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::RestoreInvalid,
        "fresh-host restore failed validation",
    )
}

fn restore_stage(error: &PlatformError, message: &'static str) -> PlatformError {
    PlatformError::new(error.code(), message)
}

#[cfg(test)]
#[path = "platform_restore_tests.rs"]
mod coverage_tests;
