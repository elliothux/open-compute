//! Copy-based migration and parity verification for product DBs, DO, Artifacts, objects, and keys.

use crate::schema_migrations::{self, DatabaseKind};
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::str::FromStr as _;
use std::time::Duration;

#[derive(Default)]
pub(super) struct ProductMigrationTotals {
    pub(super) kv_namespaces: u64,
    pub(super) kv_keys: u64,
    pub(super) d1_databases: u64,
    pub(super) d1_tables: u64,
    pub(super) d1_rows: u64,
    pub(super) vectorize_indexes: u64,
    pub(super) ai_search_instances: u64,
    pub(super) artifact_repos: u64,
    pub(super) do_files: u64,
    pub(super) local_objects: u64,
}

/// Consistent SQLite online backup from `source` to a new file at `destination`.
pub(super) fn sqlite_online_backup_to_file(
    source: &Path,
    destination: &Path,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    crate::fs::validate_owned_file(source)?;
    if destination.exists() || std::fs::symlink_metadata(destination).is_ok() {
        return Err(migration_err("migration destination file already exists"));
    }
    if let Some(parent) = destination.parent() {
        ensure_dir_tree_secure(parent)?;
    }
    let src_path = crate::control_db::canonical_database_path(source)?;
    let src_conn = Connection::open_with_flags(
        src_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to open source SQLite database for copy migration"))?;
    src_conn
        .busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure source SQLite busy timeout"))?;

    let dst_path = crate::control_db::canonical_database_path(destination)?;
    let mut dst_conn = Connection::open_with_flags(
        dst_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to create staged SQLite database"))?;
    crate::upgrade_preflight::run_sqlite_backup_with_deadline(
        &src_conn,
        &mut dst_conn,
        Duration::from_secs(120),
        "SQLite online backup failed during copy migration",
    )?;
    dst_conn
        .pragma_update(None, "journal_mode", "WAL")
        .and_then(|()| dst_conn.pragma_update(None, "synchronous", "FULL"))
        .and_then(|()| dst_conn.pragma_update(None, "foreign_keys", "ON"))
        .and_then(|()| dst_conn.pragma_update(None, "trusted_schema", "OFF"))
        .map_err(|_| migration_err("failed to configure staged SQLite database"))?;
    drop(dst_conn);
    crate::fs::chmod(destination, 0o600)?;
    Ok(())
}

pub(super) fn copy_and_verify_observability(
    source_root: &Path,
    staged_root: &Path,
    instance_id: InstanceId,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    let source = source_root.join("observability.sqlite");
    if !source.exists() {
        return Ok(());
    }
    let destination = staged_root.join("observability.sqlite");
    sqlite_online_backup_to_file(&source, &destination, busy_timeout_ms)?;
    let dst_path = crate::control_db::canonical_database_path(&destination)?;
    let mut conn = Connection::open_with_flags(
        dst_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to open staged observability database"))?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure staged observability timeout"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .and_then(|()| conn.pragma_update(None, "trusted_schema", "OFF"))
        .map_err(|_| migration_err("failed to configure staged observability pragmas"))?;
    schema_migrations::migrate(&mut conn, DatabaseKind::Observability)?;
    let quick: String = conn
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|_| migration_err("staged observability quick_check failed"))?;
    if quick != "ok" {
        return Err(migration_err("staged observability database is corrupt"));
    }
    let owner: Option<String> = conn
        .query_row(
            "SELECT instance_id FROM observability_identity WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .ok();
    if owner
        .as_deref()
        .is_some_and(|stored| stored != instance_id.as_str())
    {
        return Err(migration_err(
            "staged observability instance identity mismatch",
        ));
    }
    Ok(())
}

pub(super) fn copy_and_verify_product_databases(
    source_root: &Path,
    staged_root: &Path,
    staged_control: &Connection,
    instance_id: InstanceId,
    now_ms: i64,
    busy_timeout_ms: u64,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let mut stmt = staged_control
        .prepare(
            "SELECT kind, id FROM resources
             WHERE state = 'ready'
               AND kind IN ('kv_namespace', 'd1_database', 'vectorize_index', 'ai_search_instance')
             ORDER BY kind, id",
        )
        .map_err(|_| migration_err("failed to enumerate cataloged product databases"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| migration_err("failed to read cataloged product databases"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect cataloged product databases"))?;

    for (kind, raw_id) in rows {
        let resource_id = ResourceId::from_str(&raw_id)
            .map_err(|_| migration_err("cataloged resource ID is invalid"))?;
        if kind == "kv_namespace" {
            migrate_or_copy_kv_namespace(
                source_root,
                staged_root,
                instance_id,
                resource_id,
                now_ms,
                busy_timeout_ms,
                totals,
            )?;
            continue;
        }
        if kind == "d1_database" {
            migrate_or_copy_d1_database(
                source_root,
                staged_root,
                staged_control,
                instance_id,
                resource_id,
                busy_timeout_ms,
                totals,
            )?;
            continue;
        }
        let (product_dir, db_kind) = match kind.as_str() {
            "vectorize_index" => ("vectorize", DatabaseKind::Vectorize),
            "ai_search_instance" => ("ai-search", DatabaseKind::AiSearch),
            _ => continue,
        };
        let relative = format!("{product_dir}/{instance_id}/{resource_id}/data.sqlite");
        let source = source_root.join(&relative);
        let destination = staged_root.join(&relative);
        crate::fs::validate_contained(source_root, &source)?;
        crate::fs::validate_contained(staged_root, &destination)?;
        if !source.exists() {
            return Err(migration_err(
                "cataloged ready product database is missing from source root",
            ));
        }
        sqlite_online_backup_to_file(&source, &destination, busy_timeout_ms)?;
        let dst_path = crate::control_db::canonical_database_path(&destination)?;
        let mut dst_conn = Connection::open_with_flags(
            dst_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| migration_err("failed to open staged product database"))?;
        dst_conn
            .busy_timeout(Duration::from_millis(busy_timeout_ms))
            .map_err(|_| migration_err("failed to configure staged product timeout"))?;
        dst_conn
            .pragma_update(None, "foreign_keys", "ON")
            .and_then(|()| dst_conn.pragma_update(None, "trusted_schema", "OFF"))
            .map_err(|_| migration_err("failed to configure staged product pragmas"))?;
        schema_migrations::migrate(&mut dst_conn, db_kind)?;
        let quick: String = dst_conn
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .map_err(|_| migration_err("staged product quick_check failed"))?;
        if quick != "ok" {
            return Err(migration_err("staged product database is corrupt"));
        }

        match db_kind {
            DatabaseKind::Vectorize => {
                totals.vectorize_indexes += 1;
            }
            DatabaseKind::AiSearch => {
                totals.ai_search_instances += 1;
            }
            _ => {}
        }
    }
    Ok(())
}

fn migrate_or_copy_kv_namespace(
    source_root: &Path,
    staged_root: &Path,
    instance_id: InstanceId,
    resource_id: ResourceId,
    now_ms: i64,
    busy_timeout_ms: u64,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let namespace_name = crate::kv::workerd_kv_namespace_name(instance_id, resource_id);
    let actor_hex = crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &namespace_name);
    let src_do_root = crate::kv::workerd_kv_do_storage_root(source_root);
    let src_do_db = crate::kv::workerd_kv_actor_sqlite_path(&src_do_root, &actor_hex);
    let src_legacy = source_root
        .join("kv")
        .join(instance_id.to_string())
        .join(resource_id.to_string())
        .join("data.sqlite");
    crate::fs::validate_contained(source_root, &src_do_db)?;
    crate::fs::validate_contained(source_root, &src_legacy)?;

    let dst_do_root = crate::kv::workerd_kv_do_storage_root(staged_root);
    let dst_blobs_root = crate::kv::workerd_kv_blobs_root(staged_root);

    if std::fs::symlink_metadata(&src_do_db).is_ok() {
        let keys = crate::kv::copy_workerd_kv_namespace_to_staging(
            source_root,
            staged_root,
            instance_id,
            resource_id,
            busy_timeout_ms,
        )?;
        totals.kv_namespaces += 1;
        totals.kv_keys += keys;
    } else if std::fs::symlink_metadata(&src_legacy).is_ok() {
        let outcome = crate::kv::migrate_legacy_kv_namespace_to_workerd_do(
            &crate::kv::KvDoNamespaceMigrationRequest {
                legacy_db_path: &src_legacy,
                kv_do_storage_root: &dst_do_root,
                kv_blobs_root: &dst_blobs_root,
                instance_id,
                resource_id,
                now_ms,
                busy_timeout_ms,
            },
        )?;
        totals.kv_namespaces += 1;
        totals.kv_keys += outcome.migrated_keys;
    } else if src_do_root.is_dir() {
        ensure_dir_tree_secure(&dst_do_root)?;
        ensure_dir_tree_secure(&dst_blobs_root)?;
        totals.kv_namespaces += 1;
    } else {
        return Err(migration_err(
            "cataloged ready product database is missing from source root",
        ));
    }
    Ok(())
}

fn migrate_or_copy_d1_database(
    source_root: &Path,
    staged_root: &Path,
    staged_control: &Connection,
    instance_id: InstanceId,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let database_name = crate::d1::workerd_d1_database_name(instance_id, resource_id);
    let actor_hex = crate::d1::workerd_actor_id_hex(crate::d1::D1_DO_UNIQUE_KEY, &database_name);
    let src_do_root = crate::d1::workerd_d1_do_storage_root(source_root);
    let src_do_db = crate::d1::workerd_d1_actor_sqlite_path(&src_do_root, &actor_hex);
    let src_db_dir = source_root
        .join("d1")
        .join(instance_id.to_string())
        .join(resource_id.to_string());
    let src_legacy = src_db_dir.join("data.sqlite");
    crate::fs::validate_contained(source_root, &src_do_db)?;
    crate::fs::validate_contained(source_root, &src_legacy)?;

    let dst_do_root = crate::d1::workerd_d1_do_storage_root(staged_root);

    if std::fs::symlink_metadata(&src_do_db).is_ok() {
        let (tables, rows) = crate::d1::copy_workerd_d1_database_to_staging(
            source_root,
            staged_root,
            instance_id,
            resource_id,
            busy_timeout_ms,
        )?;
        totals.d1_databases += 1;
        totals.d1_tables += tables;
        totals.d1_rows += rows;
    } else if std::fs::symlink_metadata(&src_legacy).is_ok() {
        let outcome = crate::d1::migrate_legacy_d1_database_to_workerd_do(
            &crate::d1::D1DoDatabaseMigrationRequest {
                legacy_db_path: &src_legacy,
                d1_do_storage_root: &dst_do_root,
                instance_id,
                resource_id,
                busy_timeout_ms,
            },
        )?;
        totals.d1_databases += 1;
        totals.d1_tables += outcome.migrated_tables;
        totals.d1_rows += outcome.migrated_rows;
    } else if src_do_root.is_dir() {
        ensure_dir_tree_secure(&dst_do_root)?;
        ensure_dir_tree_secure(&dst_do_root.join(crate::d1::D1_DO_UNIQUE_KEY))?;
        totals.d1_databases += 1;
    } else {
        return Err(migration_err(
            "cataloged ready product database is missing from source root",
        ));
    }

    // Preserve Time Travel snapshot files (`d1/<instance>/<resource>/history/*`) alongside
    // `d1_snapshots` metadata copied in `control.sqlite`.
    let src_history = src_db_dir.join("history");
    crate::fs::validate_contained(source_root, &src_history)?;
    if std::fs::symlink_metadata(&src_history).is_ok() {
        let dst_db_dir = staged_root
            .join("d1")
            .join(instance_id.to_string())
            .join(resource_id.to_string());
        let dst_history = dst_db_dir.join("history");
        crate::fs::validate_contained(staged_root, &dst_history)?;
        ensure_dir_tree_secure(&dst_db_dir)?;
        let _ = copy_tree_verified(&src_history, &dst_history, 0o600)?;
    }

    // Preserve referenced D1 transfer files (`d1/.transfers/<instance>/<resource>/<session>/<file>`).
    if schema_migrations::table_exists(staged_control, "d1_transfer_sessions").unwrap_or(false) {
        let mut stmt = staged_control
            .prepare(
                "SELECT id, state, filename, file_key FROM d1_transfer_sessions
                 WHERE resource_id = ?1 AND file_key IS NOT NULL
                   AND state NOT IN ('failed', 'expired')
                 ORDER BY id",
            )
            .map_err(|_| migration_err("failed to inspect D1 transfer session files"))?;
        let rows = stmt
            .query_map([resource_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|_| migration_err("failed to query D1 transfer session files"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| migration_err("failed to collect D1 transfer session files"))?;
        for (session_id, state, filename, file_key) in rows {
            let expected_key =
                crate::d1::D1Paths::transfer_key(instance_id, resource_id, &session_id, &filename);
            if file_key != expected_key {
                return Err(migration_err(
                    "cataloged D1 transfer file_key does not match expected identity",
                ));
            }
            let rel = format!("d1/.transfers/{instance_id}/{resource_id}/{session_id}/{filename}");
            let src_file = source_root.join(&rel);
            let dst_file = staged_root.join(&rel);
            crate::fs::validate_contained(source_root, &src_file)?;
            crate::fs::validate_contained(staged_root, &dst_file)?;
            if !src_file.is_file() {
                // `platform_snapshot.rs` omits `d1/.transfers/`; completed sessions may carry
                // a dangling `file_key` after platform restore. Active sessions still require it.
                if state == "complete" {
                    continue;
                }
                return Err(migration_err(
                    "cataloged D1 transfer file is missing from source root",
                ));
            }
            crate::fs::validate_owned_file(&src_file)?;
            if let Some(parent) = dst_file.parent() {
                ensure_dir_tree_secure(parent)?;
            }
            copy_file_verified(&src_file, &dst_file, 0o600)?;
        }
    }

    Ok(())
}

pub(super) fn copy_and_verify_durable_objects(
    source_root: &Path,
    staged_root: &Path,
    instance_id: InstanceId,
    expected_workerd_version: Option<&str>,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let src_do = source_root.join("do");
    if !src_do.exists() {
        return Ok(());
    }
    let dst_do = staged_root.join("do");
    let copied = copy_tree_verified(&src_do, &dst_do, 0o600)?;
    if let Some(workerd_version) = expected_workerd_version {
        crate::data_dir::inspect_durable_object_storage(
            staged_root,
            &instance_id.to_string(),
            workerd_version,
        )?;
    }
    totals.do_files = copied;
    Ok(())
}

pub(super) fn copy_and_verify_artifacts(
    source_root: &Path,
    staged_root: &Path,
    staged_control: &Connection,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let mut stmt = staged_control
        .prepare("SELECT id FROM artifact_repositories WHERE state = 'ready' ORDER BY id")
        .map_err(|_| migration_err("failed to enumerate Cloudflare Artifacts repositories"))?;
    let repos = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to read Cloudflare Artifacts repositories"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| migration_err("failed to collect Cloudflare Artifacts repositories"))?;
    let src_git = source_root.join("artifacts").join("git");
    let dst_git = staged_root.join("artifacts").join("git");
    if !repos.is_empty() {
        crate::fs::ensure_dir_secure(&staged_root.join("artifacts"))?;
        crate::fs::ensure_dir_secure(&dst_git)?;
    }
    for repo_id in repos {
        let dir_name = format!("{repo_id}.git");
        let src_repo = src_git.join(&dir_name);
        let dst_repo = dst_git.join(&dir_name);
        crate::fs::validate_contained(source_root, &src_repo)?;
        crate::fs::validate_contained(staged_root, &dst_repo)?;
        if !src_repo.is_dir() {
            return Err(migration_err(
                "cataloged Cloudflare Artifacts repository directory is missing",
            ));
        }
        copy_tree_verified(&src_repo, &dst_repo, 0o600)?;
        for required in ["HEAD", "config", "description"] {
            crate::fs::validate_owned_file(&dst_repo.join(required))?;
        }
        totals.artifact_repos += 1;
    }
    Ok(())
}

pub(super) fn copy_and_verify_local_objects(
    source_root: &Path,
    staged_root: &Path,
    totals: &mut ProductMigrationTotals,
) -> Result<(), PlatformError> {
    let src_objects = source_root.join("objects");
    if !src_objects.exists() {
        return Ok(());
    }
    let dst_objects = staged_root.join("objects");
    totals.local_objects = copy_tree_verified(&src_objects, &dst_objects, 0o600)?;
    Ok(())
}

pub(super) fn copy_local_keys(source_root: &Path, staged_root: &Path) -> Result<(), PlatformError> {
    let src_keys = source_root.join("keys");
    if !src_keys.exists() {
        return Ok(());
    }
    let dst_keys = staged_root.join("keys");
    let _ = copy_tree_verified(&src_keys, &dst_keys, 0o600)?;
    Ok(())
}

pub(super) fn estimate_directory_bytes(root: &Path) -> Result<u64, PlatformError> {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|_| migration_err("failed to inspect source data directory size"))?;
        for entry in entries {
            let entry =
                entry.map_err(|_| migration_err("failed to read source data directory entry"))?;
            let meta = std::fs::symlink_metadata(entry.path())
                .map_err(|_| migration_err("failed to stat source data entry"))?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                let name = entry.file_name();
                if matches!(name.to_str(), Some("cache" | "runtime" | "tmp")) {
                    continue;
                }
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

pub(super) fn copy_tree_verified(
    source: &Path,
    destination: &Path,
    file_mode: u32,
) -> Result<u64, PlatformError> {
    crate::fs::validate_owned_dir(source)?;
    crate::fs::ensure_dir_secure(destination)?;
    let mut copied = 0_u64;
    let mut stack = vec![(source.to_path_buf(), destination.to_path_buf())];
    while let Some((src_dir, dst_dir)) = stack.pop() {
        let entries = std::fs::read_dir(&src_dir)
            .map_err(|_| migration_err("failed to read source directory during copy migration"))?;
        for entry in entries {
            let entry = entry.map_err(|_| {
                migration_err("failed to inspect source entry during copy migration")
            })?;
            let meta = std::fs::symlink_metadata(entry.path())
                .map_err(|_| migration_err("failed to stat source entry during copy migration"))?;
            if meta.file_type().is_symlink() {
                return Err(migration_err(
                    "refusing to copy symbolic link inside authoritative data directory",
                ));
            }
            let src_path = entry.path();
            let dst_path = dst_dir.join(entry.file_name());
            if meta.is_dir() {
                crate::fs::validate_owned_dir(&src_path)?;
                crate::fs::ensure_dir_secure(&dst_path)?;
                stack.push((src_path, dst_path));
            } else if meta.is_file() {
                crate::fs::validate_owned_file(&src_path)?;
                copy_file_verified(&src_path, &dst_path, file_mode)?;
                copied += 1;
            } else {
                return Err(migration_err(
                    "unsupported file type inside authoritative data directory",
                ));
            }
        }
    }
    Ok(copied)
}

fn copy_file_verified(source: &Path, destination: &Path, mode: u32) -> Result<(), PlatformError> {
    let mut src = File::open(source)
        .map_err(|_| migration_err("failed to open source file during copy migration"))?;
    let mut dst = crate::fs::open_file(destination, true, true)?;
    let mut src_hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = src
            .read(&mut buf)
            .map_err(|_| migration_err("failed to read source file during copy migration"))?;
        if read == 0 {
            break;
        }
        src_hasher.update(&buf[..read]);
        dst.write_all(&buf[..read])
            .map_err(|_| migration_err("failed to write staged file during copy migration"))?;
    }
    dst.sync_all()
        .map_err(|_| migration_err("failed to fsync staged file during copy migration"))?;
    drop(dst);
    crate::fs::chmod(destination, mode)?;

    // Read-back verification of copied bytes.
    let expected: [u8; 32] = src_hasher.finalize().into();
    let mut verify = File::open(destination)
        .map_err(|_| migration_err("failed to re-open staged file for verification"))?;
    let mut dst_hasher = Sha256::new();
    loop {
        let read = verify
            .read(&mut buf)
            .map_err(|_| migration_err("failed to read staged file for verification"))?;
        if read == 0 {
            break;
        }
        dst_hasher.update(&buf[..read]);
    }
    let actual: [u8; 32] = dst_hasher.finalize().into();
    if actual != expected {
        return Err(migration_err("staged file read-back digest mismatch"));
    }
    Ok(())
}

pub(super) fn sync_tree(root: &Path) -> Result<(), PlatformError> {
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        dirs.push(dir.clone());
        let entries = std::fs::read_dir(&dir)
            .map_err(|_| migration_err("failed to traverse staged directory for sync"))?;
        for entry in entries {
            let entry =
                entry.map_err(|_| migration_err("failed to read staged directory entry"))?;
            let kind = entry
                .file_type()
                .map_err(|_| migration_err("failed to inspect staged file type"))?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                crate::fs::sync_file(&entry.path())
                    .map_err(|_| migration_err("failed to fsync staged file"))?;
            }
        }
    }
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        crate::fs::fsync_dir(&dir)?;
    }
    Ok(())
}

pub(super) fn migration_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::MigrationFailed, message)
}

fn ensure_dir_tree_secure(path: &Path) -> Result<(), PlatformError> {
    if path.is_dir() {
        return crate::fs::validate_owned_dir(path);
    }
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    while !current.exists() {
        missing.push(current.clone());
        let Some(parent) = current.parent() else {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "staging parent directory has no existing ancestor",
            ));
        };
        current = parent.to_path_buf();
    }
    for dir in missing.into_iter().rev() {
        crate::fs::ensure_dir_secure(&dir)?;
    }
    Ok(())
}
