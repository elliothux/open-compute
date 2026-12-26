//! Exact `workerd` Durable Object actor ID derivation and offline KV-to-DO migrator.
//!
//! Converts legacy namespace-local SQLite KV databases (`kv/<instance>/<resource>/data.sqlite`)
//! into the on-disk layout expected by `workerd`'s bundled `/workerd/kv.js` `KVNamespace`
//! Durable Object (`kv/workerd-do/open-compute-kv-v1/<actorHex>.sqlite`,
//! `kv/workerd-do/open-compute-kv-v1/metadata.sqlite`, and `kv/workerd-blobs/<actorHex>/b/<hex>`).

use crate::PlatformStorage;
use crate::control_db::ControlDb;
use crate::fs;
use hmac::{Hmac, Mac};
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

/// Built-in `workerd` KV Durable Object namespace `uniqueKey` (`config.capnp`).
pub const KV_DO_UNIQUE_KEY: &str = "open-compute-kv-v1";
/// Relative data-root directory for `workerd` KV Durable Object SQLite files (`kv-do-storage`).
pub const KV_DO_STORAGE_SUBDIR: &str = "kv/workerd-do";
/// Relative data-root directory for `workerd` KV external blob files (`kv-blobs`).
pub const KV_BLOBS_SUBDIR: &str = "kv/workerd-blobs";
/// Maximum inline value length in bytes in `workerd`'s `/workerd/kv.js` (`INLINE = 64 * 1024`).
pub const KV_DO_INLINE_LIMIT_BYTES: usize = 65_536;

const LEGACY_KV_FORMAT: &[u8] = b"open-compute-kv";
const BLOB_ID_DOMAIN: &[u8] = b"open-compute-kv-blob-v1\0";
const KV_DO_SCHEMA_VERSION: i64 = 1;
const CF_METADATA_ALARM_KEY: i64 = 1;
const DATABASE_FILE_MODE: u32 = 0o600;

/// Canonical `SHARD.idFromName(...)` namespace key for one KV namespace.
#[must_use]
pub fn workerd_kv_namespace_name(instance_id: InstanceId, resource_id: ResourceId) -> String {
    format!("{instance_id}:{resource_id}")
}

/// Exact `workerd` `ActorIdFactoryImpl::idFromName` 64-character lowercase hex ID derivation.
///
/// Mirrors `third_party/workerd/src/workerd/server/actor-id-impl.c++`:
/// - `key = SHA256(utf8(unique_key))`
/// - `first16 = HMAC_SHA256(key, utf8(name))[0..16]`
/// - `mac16 = HMAC_SHA256(key, first16)[0..16]`
/// - `hex_lower(first16 || mac16)`
#[must_use]
pub fn workerd_actor_id_hex(unique_key: &str, name: &str) -> String {
    let key: [u8; 32] = Sha256::digest(unique_key.as_bytes()).into();
    // In RFC 2104 HMAC-SHA256, keys shorter than the 64-byte block size are zero-padded to 64 bytes.
    let mut padded_key = [0_u8; 64];
    padded_key[..32].copy_from_slice(&key);

    let mut first_mac = <Hmac<Sha256> as Mac>::new(&padded_key.into());
    first_mac.update(name.as_bytes());
    let first_digest = first_mac.finalize().into_bytes();

    let mut second_mac = <Hmac<Sha256> as Mac>::new(&padded_key.into());
    second_mac.update(&first_digest[..16]);
    let second_digest = second_mac.finalize().into_bytes();

    let mut actor_id = [0_u8; 32];
    actor_id[..16].copy_from_slice(&first_digest[..16]);
    actor_id[16..].copy_from_slice(&second_digest[..16]);
    hex::encode(actor_id)
}

/// Path to `<data_root>/kv/workerd-do`.
#[must_use]
pub fn workerd_kv_do_storage_root(data_root: &Path) -> PathBuf {
    data_root.join(KV_DO_STORAGE_SUBDIR)
}

/// Path to `<data_root>/kv/workerd-blobs`.
#[must_use]
pub fn workerd_kv_blobs_root(data_root: &Path) -> PathBuf {
    data_root.join(KV_BLOBS_SUBDIR)
}

/// Path to `<kv_do_storage_root>/open-compute-kv-v1/<actor_hex>.sqlite`.
#[must_use]
pub fn workerd_kv_actor_sqlite_path(kv_do_storage_root: &Path, actor_hex: &str) -> PathBuf {
    kv_do_storage_root
        .join(KV_DO_UNIQUE_KEY)
        .join(format!("{actor_hex}.sqlite"))
}

/// Path to `<kv_do_storage_root>/open-compute-kv-v1/metadata.sqlite`.
#[must_use]
pub fn workerd_kv_alarm_metadata_path(kv_do_storage_root: &Path) -> PathBuf {
    kv_do_storage_root
        .join(KV_DO_UNIQUE_KEY)
        .join("metadata.sqlite")
}

/// Inputs for migrating one legacy KV SQLite namespace into `workerd` KV DO storage.
#[derive(Clone, Copy, Debug)]
pub struct KvDoNamespaceMigrationRequest<'a> {
    /// Legacy `kv/<instance>/<resource>/data.sqlite` path (opened read-only via online backup).
    pub legacy_db_path: &'a Path,
    /// Target `kv-do-storage` root directory (`<data_root>/kv/workerd-do`).
    pub kv_do_storage_root: &'a Path,
    /// Target `kv-blobs` root directory (`<data_root>/kv/workerd-blobs`).
    pub kv_blobs_root: &'a Path,
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning KV namespace resource identity.
    pub resource_id: ResourceId,
    /// Current wall clock time in Unix epoch milliseconds (keys with `expires_at_ms <= now_ms` are skipped).
    pub now_ms: i64,
    /// SQLite busy timeout in milliseconds.
    pub busy_timeout_ms: u64,
}

/// Outcome of migrating one legacy KV SQLite namespace into `workerd` KV DO storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KvDoNamespaceMigrationOutcome {
    /// Logical KV namespace resource ID.
    pub resource_id: ResourceId,
    /// Exact `SHARD.idFromName(...)` key used for this namespace.
    pub namespace_name: String,
    /// Derived 64-character lowercase `workerd` actor ID hex.
    pub actor_hex: String,
    /// True when the target DO SQLite already existed and was preserved untouched.
    pub skipped_existing: bool,
    /// Number of unexpired KV entries migrated into `entries`.
    pub migrated_keys: u64,
    /// Number of inline (`<= 65536` bytes) entries migrated.
    pub inline_keys: u64,
    /// Number of external (`> 65536` bytes) blob entries migrated.
    pub blob_keys: u64,
    /// Number of already-expired entries (`expires_at_ms <= now_ms`) skipped.
    pub skipped_expired_keys: u64,
    /// Earliest unexpired key expiration in Unix epoch milliseconds (if any), scheduled as alarm.
    pub scheduled_alarm_ms: Option<i64>,
}

/// Aggregate summary of migrating all ready legacy KV namespaces in an instance.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KvDoMigrationSummary {
    /// Namespaces newly migrated from legacy `kv/<inst>/<res>/data.sqlite`.
    pub migrated_namespaces: u64,
    /// Namespaces skipped because target DO `.sqlite` already existed (idempotent).
    pub skipped_existing_namespaces: u64,
    /// Namespaces skipped because no legacy `data.sqlite` existed on disk (new Hybrid namespace).
    pub skipped_missing_legacy_namespaces: u64,
    /// Total unexpired keys migrated across newly migrated namespaces.
    pub migrated_keys: u64,
    /// Total external `> 64 KiB` blobs written.
    pub blob_keys: u64,
    /// Total expired keys skipped during migration.
    pub skipped_expired_keys: u64,
}

struct LegacyEntryRow {
    key: String,
    value: Vec<u8>,
    expires_at_ms: Option<i64>,
    metadata_json: Option<String>,
}

/// Migrate a single legacy KV SQLite namespace into `workerd` `KVNamespace` DO + `kv-blobs` storage.
///
/// The source database is read strictly read-only via SQLite Online Backup and is never mutated.
/// Target files are staged, parity-verified, WAL-checkpointed cleanly, and atomically renamed into
/// place. If the target DO `.sqlite` file already exists, migration is skipped idempotently.
pub fn migrate_legacy_kv_namespace_to_workerd_do(
    request: &KvDoNamespaceMigrationRequest<'_>,
) -> Result<KvDoNamespaceMigrationOutcome, PlatformError> {
    if request.now_ms < 0 {
        return Err(migration_err("KV migration timestamp must be non-negative"));
    }
    fs::require_absolute(request.legacy_db_path)?;
    fs::require_absolute(request.kv_do_storage_root)?;
    fs::require_absolute(request.kv_blobs_root)?;

    let namespace_name = workerd_kv_namespace_name(request.instance_id, request.resource_id);
    let actor_hex = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &namespace_name);

    let do_ns_dir = request.kv_do_storage_root.join(KV_DO_UNIQUE_KEY);
    ensure_dir_tree_secure(request.kv_do_storage_root)?;
    ensure_dir_tree_secure(&do_ns_dir)?;
    ensure_dir_tree_secure(request.kv_blobs_root)?;

    let target_db_path = workerd_kv_actor_sqlite_path(request.kv_do_storage_root, &actor_hex);
    fs::validate_contained(request.kv_do_storage_root, &target_db_path)?;

    if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
        fs::validate_owned_file(&target_db_path)?;
        return Ok(KvDoNamespaceMigrationOutcome {
            resource_id: request.resource_id,
            namespace_name,
            actor_hex,
            skipped_existing: true,
            migrated_keys: 0,
            inline_keys: 0,
            blob_keys: 0,
            skipped_expired_keys: 0,
            scheduled_alarm_ms: None,
        });
    }

    let snapshot = snapshot_sqlite_readonly_in_memory(
        request.legacy_db_path,
        request.busy_timeout_ms,
        "failed to open legacy KV SQLite database for offline migration",
    )?;
    verify_legacy_kv_snapshot(&snapshot, request.instance_id, request.resource_id)?;

    let (entries, skipped_expired_keys, min_expiration_ms, expected_digest) =
        extract_unexpired_legacy_entries(&snapshot, request.now_ms)?;
    drop(snapshot);

    let token = uuid::Uuid::now_v7().hyphenated().to_string();
    let staged_db_path = do_ns_dir.join(format!(".migrate-{actor_hex}-{token}.sqlite"));
    fs::validate_contained(&do_ns_dir, &staged_db_path)?;

    let write_result = write_and_verify_staged_kv_do(
        &staged_db_path,
        request.kv_blobs_root,
        &actor_hex,
        &entries,
        min_expiration_ms,
        expected_digest,
    );
    let (inline_keys, blob_keys) = match write_result {
        Ok(counts) => counts,
        Err(err) => {
            cleanup_sqlite_and_sidecars(&staged_db_path);
            return Err(err);
        }
    };

    if let Some(min_exp_ms) = min_expiration_ms {
        let min_exp_ns = ms_to_alarm_ns(min_exp_ms);
        if let Err(err) = upsert_workerd_alarm_metadata(
            request.kv_do_storage_root,
            &actor_hex,
            min_exp_ns,
            &namespace_name,
            request.busy_timeout_ms,
        ) {
            cleanup_sqlite_and_sidecars(&staged_db_path);
            return Err(err);
        }
    }

    if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "target workerd KV Durable Object database appeared concurrently during migration",
        ));
    }
    if std::fs::rename(&staged_db_path, &target_db_path).is_err() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "failed to publish migrated workerd KV Durable Object database",
        ));
    }
    fs::fsync_dir(&do_ns_dir)?;

    let migrated_keys = u64::try_from(entries.len()).unwrap_or(0);
    Ok(KvDoNamespaceMigrationOutcome {
        resource_id: request.resource_id,
        namespace_name,
        actor_hex,
        skipped_existing: false,
        migrated_keys,
        inline_keys,
        blob_keys,
        skipped_expired_keys,
        scheduled_alarm_ms: min_expiration_ms,
    })
}

/// Idempotently migrate all `ready` legacy KV namespaces in an instance before starting `workerd`.
pub fn migrate_instance_legacy_kv_to_workerd_do(
    data_root: &Path,
    db: &ControlDb,
    instance_id: InstanceId,
    now_ms: i64,
    busy_timeout_ms: u64,
) -> Result<KvDoMigrationSummary, PlatformError> {
    if now_ms < 0 {
        return Err(migration_err("KV migration timestamp must be non-negative"));
    }
    fs::validate_root(data_root)?;

    let kv_do_storage_root = workerd_kv_do_storage_root(data_root);
    let kv_blobs_root = workerd_kv_blobs_root(data_root);
    ensure_dir_tree_secure(&kv_do_storage_root)?;
    ensure_dir_tree_secure(&kv_do_storage_root.join(KV_DO_UNIQUE_KEY))?;
    ensure_dir_tree_secure(&kv_blobs_root)?;

    let resource_ids = db.with_read(list_ready_kv_resource_ids)?;
    let mut summary = KvDoMigrationSummary::default();

    for resource_id in resource_ids {
        let namespace_name = workerd_kv_namespace_name(instance_id, resource_id);
        let actor_hex = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &namespace_name);
        let target_db_path = workerd_kv_actor_sqlite_path(&kv_do_storage_root, &actor_hex);
        fs::validate_contained(&kv_do_storage_root, &target_db_path)?;

        if target_db_path.exists() || std::fs::symlink_metadata(&target_db_path).is_ok() {
            fs::validate_owned_file(&target_db_path)?;
            summary.skipped_existing_namespaces += 1;
            continue;
        }

        let legacy_db_path = data_root
            .join("kv")
            .join(instance_id.to_string())
            .join(resource_id.to_string())
            .join("data.sqlite");
        fs::validate_contained(data_root, &legacy_db_path)?;
        if std::fs::symlink_metadata(&legacy_db_path).is_err() {
            summary.skipped_missing_legacy_namespaces += 1;
            continue;
        }

        let outcome = migrate_legacy_kv_namespace_to_workerd_do(&KvDoNamespaceMigrationRequest {
            legacy_db_path: &legacy_db_path,
            kv_do_storage_root: &kv_do_storage_root,
            kv_blobs_root: &kv_blobs_root,
            instance_id,
            resource_id,
            now_ms,
            busy_timeout_ms,
        })?;
        if outcome.skipped_existing {
            summary.skipped_existing_namespaces += 1;
        } else {
            summary.migrated_namespaces += 1;
            summary.migrated_keys += outcome.migrated_keys;
            summary.blob_keys += outcome.blob_keys;
            summary.skipped_expired_keys += outcome.skipped_expired_keys;
        }
    }

    Ok(summary)
}

/// Convenience wrapper over [`migrate_instance_legacy_kv_to_workerd_do`] using [`PlatformStorage`].
pub fn migrate_storage_legacy_kv_to_workerd_do(
    storage: &PlatformStorage,
    now_ms: i64,
) -> Result<KvDoMigrationSummary, PlatformError> {
    migrate_instance_legacy_kv_to_workerd_do(
        storage.data_dir().root(),
        storage.db(),
        storage.identity().instance_id,
        now_ms,
        storage.sqlite_busy_timeout_ms(),
    )
}

/// Copy an already-Hybrid `workerd` KV DO database, its external blobs, and its alarm registration
/// into a clean R5 staging root with full parity verification.
pub(crate) fn copy_workerd_kv_namespace_to_staging(
    source_root: &Path,
    staged_root: &Path,
    instance_id: InstanceId,
    resource_id: ResourceId,
    busy_timeout_ms: u64,
) -> Result<u64, PlatformError> {
    let namespace_name = workerd_kv_namespace_name(instance_id, resource_id);
    let actor_hex = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &namespace_name);
    let src_do_root = workerd_kv_do_storage_root(source_root);
    let src_blobs_root = workerd_kv_blobs_root(source_root);
    let src_db_path = workerd_kv_actor_sqlite_path(&src_do_root, &actor_hex);
    fs::validate_contained(source_root, &src_db_path)?;

    let dst_do_root = workerd_kv_do_storage_root(staged_root);
    let dst_do_ns_dir = dst_do_root.join(KV_DO_UNIQUE_KEY);
    let dst_blobs_root = workerd_kv_blobs_root(staged_root);
    ensure_dir_tree_secure(&dst_do_root)?;
    ensure_dir_tree_secure(&dst_do_ns_dir)?;
    ensure_dir_tree_secure(&dst_blobs_root)?;

    let dst_db_path = workerd_kv_actor_sqlite_path(&dst_do_root, &actor_hex);
    fs::validate_contained(staged_root, &dst_db_path)?;
    if dst_db_path.exists() || std::fs::symlink_metadata(&dst_db_path).is_ok() {
        return Err(migration_err(
            "staged workerd KV Durable Object database already exists",
        ));
    }

    // Read-only online backup snapshot of source DO SQLite and compute source parity digest.
    let src_snapshot = snapshot_sqlite_readonly_in_memory(
        &src_db_path,
        busy_timeout_ms,
        "failed to snapshot source workerd KV Durable Object database",
    )?;
    verify_workerd_kv_do_schema(&src_snapshot)?;
    let (src_count, src_digest, referenced_blobs, alarm_ns) =
        inspect_workerd_kv_do_entries(&src_snapshot, &src_blobs_root, &actor_hex)?;

    // Copy every referenced external blob with read-back verification.
    for blob_rel in &referenced_blobs {
        let src_blob = resolve_valid_blob_path(&src_blobs_root, &actor_hex, blob_rel)?;
        let dst_blob = resolve_valid_blob_path(&dst_blobs_root, &actor_hex, blob_rel)?;
        let bytes = std::fs::read(&src_blob).map_err(|_| {
            migration_err("failed to read source workerd KV blob during copy migration")
        })?;
        if let Some(parent) = dst_blob.parent() {
            ensure_dir_tree_secure(parent)?;
        }
        fs::atomic_write(&dst_blob, &bytes)?;
        fs::chmod(&dst_blob, DATABASE_FILE_MODE)?;
    }

    // Materialize target DO SQLite from the consistent source snapshot via SQLite online backup.
    let token = uuid::Uuid::now_v7().hyphenated().to_string();
    let staged_db_path = dst_do_ns_dir.join(format!(".copy-{actor_hex}-{token}.sqlite"));
    let copy_result = (|| -> Result<(), PlatformError> {
        let dst_open = crate::control_db::canonical_database_path(&staged_db_path)?;
        let mut dst_conn = Connection::open_with_flags(
            dst_open,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| migration_err("failed to create staged workerd KV DO database"))?;
        {
            let backup = rusqlite::backup::Backup::new(&src_snapshot, &mut dst_conn)
                .map_err(|_| migration_err("failed to initialize workerd KV DO backup"))?;
            backup
                .run_to_completion(256, Duration::from_millis(5), None)
                .map_err(|_| migration_err("failed to copy workerd KV DO database"))?;
        }
        dst_conn
            .pragma_update(None, "journal_mode", "WAL")
            .and_then(|()| dst_conn.pragma_update(None, "synchronous", "FULL"))
            .map_err(|_| migration_err("failed to configure staged workerd KV DO pragmas"))?;
        let quick: String = dst_conn
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .map_err(|_| migration_err("staged workerd KV DO quick_check failed"))?;
        if quick != "ok" {
            return Err(migration_err(
                "staged workerd KV DO database failed quick_check",
            ));
        }
        checkpoint_wal_truncate(&dst_conn)?;
        drop(dst_conn);
        ensure_no_wal_sidecars(&staged_db_path)?;
        fs::chmod(&staged_db_path, DATABASE_FILE_MODE)?;
        fs::sync_file(&staged_db_path)
            .map_err(|_| migration_err("failed to fsync staged workerd KV DO database"))?;

        let dst_verify = snapshot_sqlite_readonly_in_memory(
            &staged_db_path,
            busy_timeout_ms,
            "failed to re-open staged workerd KV DO database for parity verification",
        )?;
        let (dst_count, dst_digest, _, _) =
            inspect_workerd_kv_do_entries(&dst_verify, &dst_blobs_root, &actor_hex)?;
        drop(dst_verify);
        ensure_no_wal_sidecars(&staged_db_path)?;
        if dst_count != src_count || dst_digest != src_digest {
            return Err(migration_err(
                "staged workerd KV DO database parity verification failed",
            ));
        }
        Ok(())
    })();
    drop(src_snapshot);
    if let Err(err) = copy_result {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(err);
    }

    if let Some(scheduled_ns) = alarm_ns
        && let Err(err) = upsert_workerd_alarm_metadata(
            &dst_do_root,
            &actor_hex,
            scheduled_ns,
            &namespace_name,
            busy_timeout_ms,
        )
    {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(err);
    }

    if std::fs::rename(&staged_db_path, &dst_db_path).is_err() {
        cleanup_sqlite_and_sidecars(&staged_db_path);
        return Err(migration_err(
            "failed to publish copied workerd KV DO database",
        ));
    }
    fs::fsync_dir(&dst_do_ns_dir)?;
    Ok(src_count)
}

/// Validate a read-only in-memory snapshot of a Hybrid `workerd` KV DO SQLite database and its
/// referenced external blob files (used by upgrade preflight).
pub(crate) fn verify_workerd_kv_do_preflight_snapshot(
    snapshot: &Connection,
    kv_blobs_root: &Path,
    actor_hex: &str,
) -> Result<(), PlatformError> {
    verify_workerd_kv_do_schema(snapshot)?;
    let mut stmt = snapshot
        .prepare("SELECT blob FROM entries WHERE blob IS NOT NULL ORDER BY key")
        .map_err(|_| migration_err("failed to inspect workerd KV DO blob references"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to read workerd KV DO blob references"))?;
    for row in rows {
        let blob_rel = row.map_err(|_| migration_err("invalid blob reference in workerd KV DO"))?;
        let blob_path = resolve_valid_blob_path(kv_blobs_root, actor_hex, &blob_rel)?;
        fs::validate_owned_file(&blob_path)?;
    }
    Ok(())
}

/// Remove empty `-wal`/`-shm` sidecars created when post-staging read-only preflight opens
/// WAL-mode `workerd` KV DO SQLite files inside an exclusively owned staging root.
pub(crate) fn cleanup_staged_workerd_kv_wal_sidecars(
    staged_root: &Path,
) -> Result<(), PlatformError> {
    let ns_dir = workerd_kv_do_storage_root(staged_root).join(KV_DO_UNIQUE_KEY);
    if !ns_dir.is_dir() {
        return Ok(());
    }
    fs::validate_contained(staged_root, &ns_dir)?;
    for entry in std::fs::read_dir(&ns_dir)
        .map_err(|_| migration_err("failed to scan staged workerd KV DO directory"))?
    {
        let entry =
            entry.map_err(|_| migration_err("failed to read staged workerd KV DO entry"))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("sqlite") {
            ensure_no_wal_sidecars(&path)?;
        }
    }
    fs::fsync_dir(&ns_dir)
}

fn list_ready_kv_resource_ids(conn: &Connection) -> Result<Vec<ResourceId>, PlatformError> {
    let mut stmt = conn
        .prepare(
            "SELECT id FROM resources
             WHERE state = 'ready' AND kind = 'kv_namespace'
             ORDER BY id",
        )
        .map_err(|_| migration_err("failed to enumerate ready KV namespaces"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| migration_err("failed to query ready KV namespaces"))?;
    let mut ids = Vec::new();
    for row in rows {
        let raw = row.map_err(|_| migration_err("failed to decode KV namespace resource ID"))?;
        let id = ResourceId::from_str(&raw)
            .map_err(|_| migration_err("cataloged KV namespace resource ID is invalid"))?;
        ids.push(id);
    }
    Ok(ids)
}

fn snapshot_sqlite_readonly_in_memory(
    source_path: &Path,
    busy_timeout_ms: u64,
    open_error_msg: &'static str,
) -> Result<Connection, PlatformError> {
    fs::validate_owned_file(source_path)?;
    let open_path = crate::control_db::canonical_database_path(source_path)?;
    let source_conn = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err(open_error_msg))?;
    source_conn
        .busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure SQLite busy timeout for KV migration"))?;

    let mut snapshot = Connection::open_in_memory()
        .map_err(|_| migration_err("failed to open in-memory SQLite snapshot for KV migration"))?;
    {
        let backup = rusqlite::backup::Backup::new(&source_conn, &mut snapshot)
            .map_err(|_| migration_err("failed to start SQLite online backup for KV migration"))?;
        backup
            .run_to_completion(256, Duration::from_millis(5), None)
            .map_err(|_| migration_err("SQLite online backup failed during KV migration"))?;
    }
    drop(source_conn);

    snapshot
        .pragma_update(None, "trusted_schema", "OFF")
        .map_err(|_| migration_err("failed to harden KV migration snapshot connection"))?;
    let quick: String = snapshot
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|_| migration_err("KV migration source quick_check failed"))?;
    if quick != "ok" {
        return Err(migration_err(
            "source KV database failed SQLite quick_check during migration",
        ));
    }
    Ok(snapshot)
}

fn verify_legacy_kv_snapshot(
    snapshot: &Connection,
    instance_id: InstanceId,
    resource_id: ResourceId,
) -> Result<(), PlatformError> {
    let instance_actual: Vec<u8> = snapshot
        .query_row(
            "SELECT value FROM kv_meta WHERE key = 'instance_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("legacy KV database is missing instance_id identity"))?;
    if instance_actual != instance_id.to_string().as_bytes() {
        return Err(migration_err(
            "legacy KV database instance_id does not match catalog",
        ));
    }

    let resource_actual: Vec<u8> = snapshot
        .query_row(
            "SELECT value FROM kv_meta WHERE key = 'resource_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("legacy KV database is missing resource_id identity"))?;
    if resource_actual != resource_id.to_string().as_bytes() {
        return Err(migration_err(
            "legacy KV database resource_id does not match catalog",
        ));
    }

    let format_actual: Option<Vec<u8>> = snapshot
        .query_row(
            "SELECT value FROM kv_meta WHERE key = 'format'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| migration_err("failed to inspect legacy KV database format metadata"))?;
    if let Some(format_bytes) = format_actual
        && format_bytes != LEGACY_KV_FORMAT
    {
        return Err(migration_err("legacy KV database format marker is invalid"));
    }
    Ok(())
}

fn extract_unexpired_legacy_entries(
    snapshot: &Connection,
    now_ms: i64,
) -> Result<(Vec<LegacyEntryRow>, u64, Option<i64>, [u8; 32]), PlatformError> {
    let mut stmt = snapshot
        .prepare(
            "SELECT key, value, expires_at_ms, metadata_json
             FROM kv_entries
             ORDER BY key",
        )
        .map_err(|_| migration_err("failed to prepare legacy KV entry query"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
            ))
        })
        .map_err(|_| migration_err("failed to read legacy KV entries"))?;

    let mut entries = Vec::new();
    let mut skipped_expired = 0_u64;
    let mut min_expiration_ms: Option<i64> = None;
    let mut hasher = Sha256::new();

    for row in rows {
        let (raw_key, value, expires_at_ms, raw_metadata) =
            row.map_err(|_| migration_err("failed to decode legacy KV entry row"))?;
        if expires_at_ms.is_some_and(|exp| exp <= now_ms) {
            skipped_expired += 1;
            continue;
        }
        let key = String::from_utf8(raw_key)
            .map_err(|_| migration_err("legacy KV entry key is not valid UTF-8"))?;
        let metadata_json = raw_metadata
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| migration_err("legacy KV entry metadata is not valid UTF-8"))
            })
            .transpose()?;

        if let Some(exp) = expires_at_ms {
            min_expiration_ms = Some(match min_expiration_ms {
                Some(current) => current.min(exp),
                None => exp,
            });
        }
        hash_kv_entry(
            &mut hasher,
            &key,
            &value,
            expires_at_ms,
            metadata_json.as_deref(),
        );
        entries.push(LegacyEntryRow {
            key,
            value,
            expires_at_ms,
            metadata_json,
        });
    }

    Ok((
        entries,
        skipped_expired,
        min_expiration_ms,
        hasher.finalize().into(),
    ))
}

fn write_and_verify_staged_kv_do(
    staged_db_path: &Path,
    kv_blobs_root: &Path,
    actor_hex: &str,
    entries: &[LegacyEntryRow],
    min_expiration_ms: Option<i64>,
    expected_digest: [u8; 32],
) -> Result<(u64, u64), PlatformError> {
    let staged_open = crate::control_db::canonical_database_path(staged_db_path)?;
    let mut conn = Connection::open_with_flags(
        staged_open,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to create staged workerd KV DO SQLite database"))?;

    // PRAGMA page_size must be set before journal_mode=WAL initializes page 1.
    conn.pragma_update(None, "page_size", 4096_i64)
        .and_then(|()| conn.pragma_update(None, "journal_mode", "WAL"))
        .and_then(|()| conn.pragma_update(None, "synchronous", "FULL"))
        .map_err(|_| migration_err("failed to configure staged workerd KV DO SQLite pragmas"))?;

    let mut inline_keys = 0_u64;
    let mut blob_keys = 0_u64;
    let blob_dir = kv_blobs_root.join(actor_hex).join("b");

    {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| migration_err("failed to begin staged workerd KV DO transaction"))?;
        tx.execute_batch(
            "CREATE TABLE schema (v INTEGER NOT NULL);
             INSERT INTO schema VALUES (1);
             CREATE TABLE entries (
               key TEXT PRIMARY KEY, value BLOB, blob TEXT, expiration INTEGER,
               metadata TEXT);
             CREATE INDEX entries_expiration ON entries(expiration);
             CREATE TABLE garbage (
               blob TEXT PRIMARY KEY, due INTEGER NOT NULL, key TEXT);
             CREATE TABLE clock (v INTEGER NOT NULL);
             INSERT INTO clock VALUES (0);",
        )
        .map_err(|_| migration_err("failed to initialize workerd KV DO schema"))?;

        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO entries (key, value, blob, expiration, metadata)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|_| migration_err("failed to prepare workerd KV DO insert"))?;

            for entry in entries {
                if entry.value.len() <= KV_DO_INLINE_LIMIT_BYTES {
                    insert
                        .execute(params![
                            &entry.key,
                            entry.value.as_slice(),
                            Option::<&str>::None,
                            entry.expires_at_ms,
                            entry.metadata_json.as_deref(),
                        ])
                        .map_err(|_| {
                            migration_err("failed to insert inline entry into workerd KV DO")
                        })?;
                    inline_keys += 1;
                } else {
                    ensure_dir_tree_secure(&blob_dir)?;
                    let blob_hex = derive_blob_hex(&entry.key, &entry.value);
                    let blob_rel = format!("{actor_hex}/b/{blob_hex}");
                    let blob_path = resolve_valid_blob_path(kv_blobs_root, actor_hex, &blob_rel)?;
                    fs::atomic_write(&blob_path, &entry.value)?;
                    fs::chmod(&blob_path, DATABASE_FILE_MODE)?;

                    insert
                        .execute(params![
                            &entry.key,
                            Option::<&[u8]>::None,
                            &blob_rel,
                            entry.expires_at_ms,
                            entry.metadata_json.as_deref(),
                        ])
                        .map_err(|_| {
                            migration_err("failed to insert blob entry into workerd KV DO")
                        })?;
                    blob_keys += 1;
                }
            }
        }

        if let Some(min_exp_ms) = min_expiration_ms {
            let min_exp_ns = ms_to_alarm_ns(min_exp_ms);
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS _cf_METADATA (
                   key INTEGER PRIMARY KEY,
                   value BLOB
                 );",
            )
            .map_err(|_| migration_err("failed to create _cf_METADATA in workerd KV DO"))?;
            tx.execute(
                "INSERT INTO _cf_METADATA (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![CF_METADATA_ALARM_KEY, min_exp_ns],
            )
            .map_err(|_| migration_err("failed to write alarm timestamp to _cf_METADATA"))?;
        }

        tx.commit()
            .map_err(|_| migration_err("failed to commit staged workerd KV DO database"))?;
    }

    let quick: String = conn
        .pragma_query_value(None, "quick_check", |row| row.get(0))
        .map_err(|_| migration_err("staged workerd KV DO quick_check failed"))?;
    if quick != "ok" {
        return Err(migration_err(
            "staged workerd KV DO database failed quick_check",
        ));
    }
    checkpoint_wal_truncate(&conn)?;
    drop(conn);
    ensure_no_wal_sidecars(staged_db_path)?;
    fs::chmod(staged_db_path, DATABASE_FILE_MODE)?;
    fs::sync_file(staged_db_path)
        .map_err(|_| migration_err("failed to fsync staged workerd KV DO database"))?;

    // Full read-back parity verification (entries + external blobs + alarm metadata).
    let expected_count = u64::try_from(entries.len()).unwrap_or(0);
    let verify_snapshot = snapshot_sqlite_readonly_in_memory(
        staged_db_path,
        5_000,
        "failed to reopen staged workerd KV DO database for parity verification",
    )?;
    verify_workerd_kv_do_schema(&verify_snapshot)?;
    let (actual_count, actual_digest, _, actual_alarm_ns) =
        inspect_workerd_kv_do_entries(&verify_snapshot, kv_blobs_root, actor_hex)?;
    drop(verify_snapshot);
    ensure_no_wal_sidecars(staged_db_path)?;

    if actual_count != expected_count || actual_digest != expected_digest {
        return Err(migration_err(
            "migrated workerd KV DO read-back parity check failed",
        ));
    }
    let expected_alarm_ns = min_expiration_ms.map(ms_to_alarm_ns);
    if actual_alarm_ns != expected_alarm_ns {
        return Err(migration_err(
            "migrated workerd KV DO _cf_METADATA alarm parity check failed",
        ));
    }

    Ok((inline_keys, blob_keys))
}

fn verify_workerd_kv_do_schema(conn: &Connection) -> Result<(), PlatformError> {
    let schema_version: i64 = conn
        .query_row("SELECT v FROM schema", [], |row| row.get(0))
        .map_err(|_| migration_err("workerd KV DO database is missing schema version row"))?;
    if schema_version != KV_DO_SCHEMA_VERSION {
        return Err(migration_err(
            "workerd KV DO database has unsupported schema version",
        ));
    }
    let _clock: i64 = conn
        .query_row("SELECT v FROM clock", [], |row| row.get(0))
        .map_err(|_| migration_err("workerd KV DO database is missing clock row"))?;
    Ok(())
}

type InspectedWorkerdKvEntries = (u64, [u8; 32], Vec<String>, Option<i64>);

fn inspect_workerd_kv_do_entries(
    conn: &Connection,
    kv_blobs_root: &Path,
    actor_hex: &str,
) -> Result<InspectedWorkerdKvEntries, PlatformError> {
    let mut stmt = conn
        .prepare(
            "SELECT key, value, blob, expiration, metadata
             FROM entries
             ORDER BY key",
        )
        .map_err(|_| migration_err("failed to inspect workerd KV DO entries"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|_| migration_err("failed to read workerd KV DO entries"))?;

    let mut count = 0_u64;
    let mut hasher = Sha256::new();
    let mut blobs = Vec::new();
    for row in rows {
        let (key, value_opt, blob_opt, expiration, metadata) =
            row.map_err(|_| migration_err("failed to decode workerd KV DO entry row"))?;
        let value_bytes = match (value_opt, blob_opt) {
            (Some(inline), None) => {
                if inline.len() > KV_DO_INLINE_LIMIT_BYTES {
                    return Err(migration_err(
                        "workerd KV DO inline value exceeds 64 KiB limit",
                    ));
                }
                inline
            }
            (None, Some(blob_rel)) => {
                let blob_path = resolve_valid_blob_path(kv_blobs_root, actor_hex, &blob_rel)?;
                fs::validate_owned_file(&blob_path)?;
                let bytes = std::fs::read(&blob_path)
                    .map_err(|_| migration_err("failed to read workerd KV external blob"))?;
                if bytes.len() <= KV_DO_INLINE_LIMIT_BYTES {
                    return Err(migration_err(
                        "workerd KV DO external blob does not exceed 64 KiB inline threshold",
                    ));
                }
                blobs.push(blob_rel);
                bytes
            }
            _ => {
                return Err(migration_err(
                    "workerd KV DO entry must store either inline value or blob reference",
                ));
            }
        };
        hash_kv_entry(
            &mut hasher,
            &key,
            &value_bytes,
            expiration,
            metadata.as_deref(),
        );
        count += 1;
    }

    let has_metadata_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_cf_METADATA')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_err("failed to check _cf_METADATA table in workerd KV DO"))?;
    let alarm_ns = if has_metadata_table {
        conn.query_row(
            "SELECT value FROM _cf_METADATA WHERE key = ?1",
            [CF_METADATA_ALARM_KEY],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .map_err(|_| migration_err("failed to read alarm timestamp from _cf_METADATA"))?
        .flatten()
    } else {
        None
    };

    Ok((count, hasher.finalize().into(), blobs, alarm_ns))
}

fn upsert_workerd_alarm_metadata(
    kv_do_storage_root: &Path,
    actor_hex: &str,
    scheduled_time_ns: i64,
    actor_name: &str,
    busy_timeout_ms: u64,
) -> Result<(), PlatformError> {
    let ns_dir = kv_do_storage_root.join(KV_DO_UNIQUE_KEY);
    ensure_dir_tree_secure(&ns_dir)?;
    let metadata_path = workerd_kv_alarm_metadata_path(kv_do_storage_root);
    fs::validate_contained(kv_do_storage_root, &metadata_path)?;

    let is_new = std::fs::symlink_metadata(&metadata_path).is_err();
    if !is_new {
        fs::validate_owned_file(&metadata_path)?;
    }

    let open_path = crate::control_db::canonical_database_path(&metadata_path)?;
    let mut conn = Connection::open_with_flags(
        open_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| migration_err("failed to open workerd KV alarm metadata.sqlite"))?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(|_| migration_err("failed to configure busy timeout for metadata.sqlite"))?;

    if is_new {
        conn.pragma_update(None, "page_size", 4096_i64)
            .map_err(|_| migration_err("failed to set page_size on metadata.sqlite"))?;
    }
    conn.pragma_update(None, "journal_mode", "WAL")
        .and_then(|()| conn.pragma_update(None, "synchronous", "FULL"))
        .map_err(|_| migration_err("failed to configure WAL mode on metadata.sqlite"))?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| migration_err("failed to begin alarm metadata transaction"))?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS _cf_ALARM (
           actor_id TEXT PRIMARY KEY,
           scheduled_time INTEGER,
           actor_name TEXT
         ) WITHOUT ROWID;",
    )
    .map_err(|_| migration_err("failed to initialize _cf_ALARM table in metadata.sqlite"))?;
    tx.execute(
        "INSERT INTO _cf_ALARM (actor_id, scheduled_time, actor_name)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(actor_id) DO UPDATE SET
           scheduled_time = excluded.scheduled_time,
           actor_name = excluded.actor_name",
        params![actor_hex, scheduled_time_ns, actor_name],
    )
    .map_err(|_| migration_err("failed to upsert KV alarm row into metadata.sqlite"))?;
    tx.commit()
        .map_err(|_| migration_err("failed to commit KV alarm row into metadata.sqlite"))?;

    checkpoint_wal_truncate(&conn)?;
    drop(conn);
    ensure_no_wal_sidecars(&metadata_path)?;
    fs::chmod(&metadata_path, DATABASE_FILE_MODE)?;
    fs::sync_file(&metadata_path)
        .map_err(|_| migration_err("failed to fsync workerd KV metadata.sqlite"))?;
    fs::fsync_dir(&ns_dir)?;
    Ok(())
}

/// Deterministic unique 64-lowercase-hex blob identifier per `(key, value)`.
///
/// `kv.js` treats every blob path as owned by a single `entries` row and deletes the blob when
/// that key is overwritten or removed. Domain-separating by `key` ensures two keys with identical
/// `> 64 KiB` values never alias the same blob file while staying deterministic across retries.
fn derive_blob_hex(key: &str, value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(BLOB_ID_DOMAIN);
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key.as_bytes());
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
    hex::encode(hasher.finalize())
}

fn resolve_valid_blob_path(
    kv_blobs_root: &Path,
    actor_hex: &str,
    blob_rel: &str,
) -> Result<PathBuf, PlatformError> {
    let prefix = format!("{actor_hex}/b/");
    let Some(hex_name) = blob_rel.strip_prefix(&prefix) else {
        return Err(migration_err(
            "workerd KV blob path does not belong to this namespace actor",
        ));
    };
    if hex_name.len() != 64
        || !hex_name
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(migration_err(
            "workerd KV blob identifier is not a 64-char lowercase hex digest",
        ));
    }
    let path = kv_blobs_root.join(actor_hex).join("b").join(hex_name);
    fs::validate_contained(kv_blobs_root, &path)?;
    Ok(path)
}

fn hash_kv_entry(
    hasher: &mut Sha256,
    key: &str,
    value: &[u8],
    expires_at_ms: Option<i64>,
    metadata_json: Option<&str>,
) {
    hasher.update((key.len() as u64).to_le_bytes());
    hasher.update(key.as_bytes());
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
    match expires_at_ms {
        Some(exp) => {
            hasher.update([1]);
            hasher.update(exp.to_le_bytes());
        }
        None => hasher.update([0]),
    }
    match metadata_json {
        Some(meta) => {
            hasher.update([1]);
            hasher.update((meta.len() as u64).to_le_bytes());
            hasher.update(meta.as_bytes());
        }
        None => hasher.update([0]),
    }
}

const fn ms_to_alarm_ns(ms: i64) -> i64 {
    ms.saturating_mul(1_000_000)
}

fn checkpoint_wal_truncate(conn: &Connection) -> Result<(), PlatformError> {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|_| migration_err("failed to run PRAGMA wal_checkpoint(TRUNCATE)"))?;
    if busy != 0 {
        return Err(migration_err(
            "WAL checkpoint was blocked by another connection during offline KV migration",
        ));
    }
    Ok(())
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn ensure_no_wal_sidecars(db_path: &Path) -> Result<(), PlatformError> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(db_path, suffix);
        if let Ok(meta) = std::fs::symlink_metadata(&sidecar) {
            if suffix == "-wal" && meta.len() > 0 {
                return Err(migration_err(
                    "non-empty SQLite -wal sidecar remained after TRUNCATE checkpoint",
                ));
            }
            let _ = std::fs::remove_file(&sidecar);
        }
    }
    Ok(())
}

fn cleanup_sqlite_and_sidecars(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(sqlite_sidecar_path(db_path, suffix));
    }
}

fn ensure_dir_tree_secure(path: &Path) -> Result<(), PlatformError> {
    if path.is_dir() {
        return fs::validate_owned_dir(path);
    }
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    while !current.exists() {
        missing.push(current.clone());
        let Some(parent) = current.parent() else {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "KV migration parent directory has no existing ancestor",
            ));
        };
        current = parent.to_path_buf();
    }
    for dir in missing.into_iter().rev() {
        fs::ensure_dir_secure(&dir)?;
    }
    Ok(())
}

fn migration_err(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::MigrationFailed, message)
}
