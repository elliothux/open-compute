//! Durable D1 backup and restore workflows routed through `WorkerdTransport`.

use crate::D1ApiState;
use crate::d1_coordinator::ensure_d1_storage_headroom;
use crate::runtime_bridge::d1_admin_database_name;
use open_compute_core::{
    BindingKind, ErrorCode, InstanceId, PlatformError, RequestId, ResourceId, ResourceState,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1_MAX_TRANSFER_SQL_BYTES, D1BackupState, D1DatabaseRepository,
    D1Engine, D1ExportOptions, D1Paths,
};
use open_compute_storage::resources::{
    ReserveResourceCreate, ResourceCreateReservation, ResourceRepository,
};
use open_compute_workers::{CreateResourceOutcome, CreateResourceResult};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;

const D1_BACKUP_MANIFEST_SCHEMA: u32 = 1;
const IDEMPOTENCY_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const HYBRID_SQLITE_USER_VERSION: u32 = 0;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct D1BackupManifest {
    backup_schema: u32,
    backup_id: String,
    source_resource_id: ResourceId,
    d1_schema_version: u32,
    sqlite_user_version: u32,
    sha256: String,
    size_bytes: u64,
    created_at_ms: i64,
}

/// Create or replay one immutable D1 database backup without opening `workerd`'s DO SQLite files.
pub(crate) async fn create_backup(
    api: &D1ApiState,
    instance_id: InstanceId,
    resource_id: ResourceId,
    key: String,
    now_ms: i64,
) -> Result<open_compute_storage::d1::D1BackupRecord, PlatformError> {
    let _admission = api
        .storage
        .reserve_mutation(api.config.database_quota_bytes)?;
    let mut canonical = b"open-compute/d1-backup/v1\0".to_vec();
    canonical.extend_from_slice(instance_id.as_uuid().as_bytes());
    canonical.extend_from_slice(resource_id.as_uuid().as_bytes());
    let fingerprint = api.storage.crypto().fingerprint_request(&canonical);
    let storage = api.storage.clone();
    let candidate = uuid::Uuid::now_v7().hyphenated().to_string();
    let (database, backup) = tokio::task::spawn_blocking(move || {
        let database = D1DatabaseRepository::new(storage.db()).get(instance_id, resource_id)?;
        let backup = D1DatabaseRepository::new(storage.db()).create_backup(
            resource_id,
            &candidate,
            database.schema_version,
            HYBRID_SQLITE_USER_VERSION,
            &key,
            &fingerprint,
            now_ms,
        )?;
        Ok::<_, PlatformError>((database, backup))
    })
    .await
    .map_err(|_| internal())??;
    if backup.state == D1BackupState::Ready {
        return Ok(backup);
    }
    if backup.state == D1BackupState::Failed {
        return Err(replayed_backup_failure(&backup));
    }
    if backup.state != D1BackupState::Creating {
        return Err(PlatformError::new(
            ErrorCode::IdempotencyConflict,
            "D1 backup cannot resume from its current state",
        ));
    }

    let backup_id = backup.id.clone();
    let stage = api
        .storage
        .data_dir()
        .backup_staging_dir()
        .join(format!("{backup_id}.d1.sqlite"));
    crate::sqlite_staging::remove_sqlite_staging(&stage);

    let exported = match api
        .coordinator()
        .export_live_sql(instance_id, resource_id, &D1ExportOptions::default())
        .await
    {
        Ok(exported) => exported,
        Err(error) => {
            fail_backup(&api.storage, &backup.id, error.code(), now_ms).await;
            crate::sqlite_staging::remove_sqlite_staging(&stage);
            return Err(error);
        }
    };

    let prepared = tokio::task::spawn_blocking({
        let stage = stage.clone();
        let config = api.config.clone();
        let quota_bytes = database.quota_bytes;
        move || {
            materialize_backup_sqlite(
                &stage,
                instance_id,
                resource_id,
                now_ms,
                quota_bytes,
                &config,
                &exported.sql,
            )
        }
    })
    .await
    .map_err(|_| internal())
    .and_then(|result| result);

    let (digest, size) = match prepared {
        Ok(value) => value,
        Err(error) => {
            fail_backup(&api.storage, &backup.id, error.code(), now_ms).await;
            crate::sqlite_staging::remove_sqlite_staging(&stage);
            return Err(error);
        }
    };

    let base = format!("backups/d1/{resource_id}/{backup_id}");
    let relative = format!("{base}/data.sqlite");
    let response = match api
        .artifacts
        .put_d1_backup_file(&relative, &stage, &hex::encode(digest), size)
        .await
    {
        Ok(object_key) => {
            let manifest = D1BackupManifest {
                backup_schema: D1_BACKUP_MANIFEST_SCHEMA,
                backup_id: backup.id.clone(),
                source_resource_id: resource_id,
                d1_schema_version: database.schema_version,
                sqlite_user_version: backup.sqlite_user_version,
                sha256: hex::encode(digest),
                size_bytes: size,
                created_at_ms: backup.created_at_ms,
            };
            match serde_json::to_vec(&manifest).map_err(|_| internal()) {
                Ok(encoded) => match api
                    .artifacts
                    .put_d1_backup_manifest(
                        &format!("{base}/manifest.json"),
                        bytes::Bytes::from(encoded),
                    )
                    .await
                {
                    Ok(_) => {
                        let storage = api.storage.clone();
                        let backup_id = backup.id.clone();
                        tokio::task::spawn_blocking(move || {
                            D1DatabaseRepository::new(storage.db()).complete_backup(
                                &backup_id,
                                &object_key,
                                &digest,
                                size,
                                now_ms,
                            )
                        })
                        .await
                        .map_err(|_| internal())
                        .and_then(|result| result)
                    }
                    Err(error) => {
                        let _ = api.artifacts.delete_d1_backup(&object_key).await;
                        Err(error)
                    }
                },
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    crate::sqlite_staging::remove_sqlite_staging(&stage);
    match response {
        Ok(backup) => Ok(backup),
        Err(error) => {
            fail_backup(&api.storage, &backup.id, error.code(), now_ms).await;
            Err(error)
        }
    }
}

/// Restore a ready D1 backup (new or legacy SQLite) as a new Hybrid D1 database.
pub(crate) async fn restore_backup(
    api: &D1ApiState,
    instance_id: InstanceId,
    backup_id: String,
    new_name: String,
    key: String,
    request_id: RequestId,
    now_ms: i64,
) -> Result<ResourceId, PlatformError> {
    let storage = api.storage.clone();
    let selected_backup_id = backup_id.clone();
    let backup = tokio::task::spawn_blocking(move || {
        D1DatabaseRepository::new(storage.db()).get_backup(instance_id, &selected_backup_id)
    })
    .await
    .map_err(|_| internal())??;
    if backup.state != D1BackupState::Ready {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotReady,
            "D1 backup is not ready",
        ));
    }
    let (Some(object_key), Some(digest), Some(size)) =
        (backup.object_key.clone(), backup.sha256, backup.size_bytes)
    else {
        return Err(internal());
    };
    let _admission = api
        .storage
        .reserve_mutation(size.saturating_mul(2).max(1))?;
    let manifest_key = api.artifacts.d1_backup_manifest_key(&object_key)?;
    let manifest_bytes = api.artifacts.get_d1_backup_manifest(&manifest_key).await?;
    match serde_json::from_slice::<D1BackupManifest>(&manifest_bytes) {
        Ok(value)
            if serde_json::to_vec(&value).ok().as_deref() == Some(manifest_bytes.as_ref())
                && value.backup_schema == D1_BACKUP_MANIFEST_SCHEMA
                && value.backup_id == backup.id
                && value.source_resource_id == backup.source_resource_id
                && value.d1_schema_version == backup.d1_schema_version
                && value.sqlite_user_version == backup.sqlite_user_version
                && value.sha256 == hex::encode(digest)
                && value.size_bytes == size
                && value.created_at_ms == backup.created_at_ms => {}
        _ => {
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "D1 backup manifest failed integrity validation",
            ));
        }
    }
    ensure_d1_storage_headroom(&api.storage)?;
    let stage = api
        .storage
        .data_dir()
        .backup_staging_dir()
        .join(format!("{}.d1.restore", uuid::Uuid::now_v7().hyphenated()));
    let stage_for_create = stage.clone();
    let mut file = tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(stage_for_create)
        }
        #[cfg(windows)]
        {
            open_compute_host::open_regular_nofollow(&stage_for_create, false, true, true)
        }
    })
    .await
    .map_err(|_| internal())?
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::D1DatabaseFull,
            "failed to create D1 restore staging file",
        )
    })?;
    if let Err(error) = api
        .artifacts
        .download_d1_backup(&object_key, &hex::encode(digest), size, &mut file)
        .await
    {
        crate::sqlite_staging::remove_sqlite_staging(&stage);
        return Err(error);
    }
    let synced = tokio::task::spawn_blocking(move || file.sync_all())
        .await
        .map_err(|_| internal())?;
    if synced.is_err() {
        crate::sqlite_staging::remove_sqlite_staging(&stage);
        return Err(internal());
    }
    let restore_key = format!(
        "restore-{}",
        hex::encode(sha2::Sha256::digest(key.as_bytes()))
    );
    let operation = RestoreOperation {
        instance_id,
        backup_id: backup.id,
        new_name,
        idempotency_key: restore_key,
        request_id,
        now_ms,
        quota_bytes: api.config.database_quota_bytes,
        max_resources_per_instance: api.max_resources_per_instance,
    };
    let restored = restore_downloaded_database(api, &stage, &operation).await;
    crate::sqlite_staging::remove_sqlite_staging(&stage);
    match restored? {
        CreateResourceOutcome::Applied(result) => Ok(result.resource_id),
        CreateResourceOutcome::Replay(bytes) => {
            serde_json::from_slice::<CreateResourceResult>(&bytes)
                .map(|result| result.resource_id)
                .map_err(|_| internal())
        }
    }
}

struct RestoreOperation {
    instance_id: InstanceId,
    backup_id: String,
    new_name: String,
    idempotency_key: String,
    request_id: RequestId,
    now_ms: i64,
    quota_bytes: u64,
    max_resources_per_instance: u32,
}

async fn restore_downloaded_database(
    api: &D1ApiState,
    source: &Path,
    operation: &RestoreOperation,
) -> Result<CreateResourceOutcome, PlatformError> {
    // Validate the downloaded SQLite backup offline and export its SQL BEFORE creating any resource.
    let source_path = source.to_path_buf();
    let sql_bytes = tokio::task::spawn_blocking(move || {
        D1Engine::export_sqlite_to_sql(
            &source_path,
            &D1ExportOptions::default(),
            D1_MAX_TRANSFER_SQL_BYTES,
        )
    })
    .await
    .map_err(|_| internal())??;

    let operation_now = operation.now_ms;
    let mut canonical = b"open-compute/d1-restore/v1\0".to_vec();
    canonical.extend_from_slice(operation.instance_id.as_uuid().as_bytes());
    canonical.extend_from_slice(operation.backup_id.as_bytes());
    canonical.push(0);
    canonical.extend_from_slice(operation.new_name.as_bytes());
    canonical.extend_from_slice(&operation.quota_bytes.to_be_bytes());
    let fingerprint = api.storage.crypto().fingerprint_request(&canonical);

    let storage = api.storage.clone();
    let instance_id = operation.instance_id;
    let new_name = operation.new_name.clone();
    let idempotency_key = operation.idempotency_key.clone();
    let backup_id = operation.backup_id.clone();
    let request_id = operation.request_id;
    let quota_bytes = operation.quota_bytes;
    let max_resources = operation.max_resources_per_instance;
    let reserved = tokio::task::spawn_blocking(move || {
        let repository = ResourceRepository::new(storage.db());
        let reservation = repository.reserve_create(
            &ReserveResourceCreate {
                instance_id,
                kind: BindingKind::D1Database,
                name: &new_name,
                idempotency_key: &idempotency_key,
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &fingerprint,
                resource_id: ResourceId::generate(),
                driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
                request_id,
                now_ms: operation_now,
                expires_at_ms: operation_now.saturating_add(IDEMPOTENCY_TTL_MS),
            },
            max_resources,
        )?;
        let resource = match reservation {
            ResourceCreateReservation::Complete(response) => {
                return Ok::<_, PlatformError>(Err(CreateResourceOutcome::Replay(response)));
            }
            ResourceCreateReservation::Reserved(resource)
            | ResourceCreateReservation::Continue(resource) => resource,
        };
        let catalog = D1DatabaseRepository::new(storage.db());
        let storage_key = D1Paths::storage_key(resource.instance_id, resource.id);
        let record = if resource.state == ResourceState::Creating {
            catalog.ensure_restoring_database(
                &resource,
                &storage_key,
                D1_DATABASE_SCHEMA_VERSION,
                quota_bytes,
                &backup_id,
            )?
        } else {
            catalog.get(resource.instance_id, resource.id)?
        };
        if record.restore_backup_id.as_deref() != Some(backup_id.as_str()) {
            return Err(PlatformError::new(
                ErrorCode::ResourceInvariantViolation,
                "D1 restore intent does not match durable authority",
            ));
        }
        Ok(Ok(resource))
    })
    .await
    .map_err(|_| internal())??;

    let resource = match reserved {
        Ok(resource) => resource,
        Err(replay) => return Ok(replay),
    };

    // Serialize restore per resource and never wipe/import into an already-Ready database.
    let _restore_guard = lock_d1_restore(resource.id).await;
    let storage_check = api.storage.clone();
    let current_state = tokio::task::spawn_blocking(move || {
        ResourceRepository::new(storage_check.db())
            .get(resource.instance_id, resource.id)
            .map(|r| r.state)
    })
    .await
    .map_err(|_| internal())??;
    if current_state == ResourceState::Creating {
        let db_name = d1_admin_database_name(resource.instance_id, resource.id);
        api.transport().d1_restore(&db_name, sql_bytes).await?;
    } else if current_state != ResourceState::Ready {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotReady,
            "D1 restore cannot resume from this resource state",
        ));
    }

    let storage = api.storage.clone();
    let idempotency_key = operation.idempotency_key.clone();
    tokio::task::spawn_blocking(move || {
        let repository = ResourceRepository::new(storage.db());
        let result = CreateResourceResult {
            resource_id: resource.id,
            state: ResourceState::Ready,
        };
        let response = serde_json::to_vec(&result).map_err(|_| internal())?;
        let replay = repository.complete_create_and_mark_ready(
            resource.instance_id,
            &idempotency_key,
            &fingerprint,
            resource.id,
            &response,
            operation_now,
        )?;
        Ok(match replay {
            Some(bytes) => CreateResourceOutcome::Replay(bytes),
            None => CreateResourceOutcome::Applied(result),
        })
    })
    .await
    .map_err(|_| internal())?
}

async fn lock_d1_restore(resource_id: ResourceId) -> tokio::sync::OwnedMutexGuard<()> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<ResourceId, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mutex = {
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|_, value| Arc::strong_count(value) > 1);
        guard
            .entry(resource_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    mutex.lock_owned().await
}

fn materialize_backup_sqlite(
    stage: &Path,
    instance_id: InstanceId,
    resource_id: ResourceId,
    now_ms: i64,
    quota_bytes: u64,
    config: &open_compute_core::D1Config,
    sql_bytes: &[u8],
) -> Result<([u8; 32], u64), PlatformError> {
    let sql = std::str::from_utf8(sql_bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::D1DatabaseCorrupt,
            "D1 backup export was not valid UTF-8 SQL",
        )
    })?;
    let filtered = strip_backup_sql_wrappers(sql);
    let work_stage = stage.with_extension("work.sqlite");
    crate::sqlite_staging::remove_sqlite_staging(&work_stage);
    let build = (|| -> Result<(), PlatformError> {
        let engine = D1Engine::create(&work_stage, instance_id, resource_id, now_ms, quota_bytes)?;
        if !filtered.trim().is_empty() {
            let limits = open_compute_storage::d1::D1QueryLimits::batch(config)?;
            engine.import_sql(&filtered, limits, |_| Ok(()))?;
        }
        engine.quick_check()?;
        engine.online_backup(stage)?;
        Ok(())
    })();
    crate::sqlite_staging::remove_sqlite_staging(&work_stage);
    build?;
    hash_file(stage)
}

fn strip_backup_sql_wrappers(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    for statement in split_sql_statements_quote_aware(sql) {
        let body = strip_leading_comments(&statement);
        if body.is_empty() || is_wrapper_or_excluded_internal_statement(body) {
            continue;
        }
        let rewritten = coerce_legacy_migration_ledger_insert(&statement);
        out.push_str(rewritten.trim());
        out.push_str(";\n");
    }
    out
}

fn split_sql_statements_quote_aware(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0_usize;
    let mut i = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut is_trigger = false;
    let mut trigger_block_depth = 0_usize;
    let mut saw_create = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                } else {
                    in_single = false;
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                } else {
                    in_double = false;
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if in_backtick {
            if b == b'`' {
                if bytes.get(i + 1) == Some(&b'`') {
                    i += 2;
                } else {
                    in_backtick = false;
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                in_line_comment = true;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block_comment = true;
                i += 2;
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'`' => {
                in_backtick = true;
                i += 1;
            }
            b'[' => {
                in_bracket = true;
                i += 1;
            }
            b';' if trigger_block_depth == 0 => {
                statements.push(sql[start..i].to_owned());
                i += 1;
                start = i;
                saw_create = false;
                is_trigger = false;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let word_start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &sql[word_start..i];
                if word.eq_ignore_ascii_case("CREATE") {
                    saw_create = true;
                } else if saw_create && word.eq_ignore_ascii_case("TRIGGER") {
                    is_trigger = true;
                    saw_create = false;
                } else if saw_create
                    && !word.eq_ignore_ascii_case("TEMP")
                    && !word.eq_ignore_ascii_case("TEMPORARY")
                {
                    saw_create = false;
                } else if is_trigger
                    && (word.eq_ignore_ascii_case("BEGIN") || word.eq_ignore_ascii_case("CASE"))
                {
                    trigger_block_depth += 1;
                } else if is_trigger && word.eq_ignore_ascii_case("END") {
                    trigger_block_depth = trigger_block_depth.saturating_sub(1);
                }
            }
            _ => i += 1,
        }
    }
    if start < sql.len() {
        statements.push(sql[start..].to_owned());
    }
    statements
}

fn strip_leading_comments(mut input: &str) -> &str {
    loop {
        let trimmed = input.trim_start();
        if let Some(rest) = trimmed.strip_prefix("--") {
            input = rest.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(rest) = trimmed.strip_prefix("/*") {
            input = rest.split_once("*/").map_or("", |(_, tail)| tail);
        } else {
            return trimmed;
        }
    }
}

fn is_wrapper_or_excluded_internal_statement(stmt: &str) -> bool {
    let tokens = scan_header_tokens(stmt, 12);
    let Some(first) = tokens.first() else {
        return true;
    };
    let kw = |idx: usize, expected: &str| {
        tokens
            .get(idx)
            .is_some_and(|t| !t.quoted && t.text.eq_ignore_ascii_case(expected))
    };
    if first.quoted {
        return false;
    }
    if (kw(0, "BEGIN") || kw(0, "COMMIT") || kw(0, "ROLLBACK") || kw(0, "END"))
        && (tokens.len() == 1 || (tokens.len() == 2 && kw(1, "TRANSACTION")))
    {
        return true;
    }
    if kw(0, "PRAGMA") && kw(1, "defer_foreign_keys") {
        return true;
    }
    let mut is_create_migrations_table = false;
    let target = if kw(0, "CREATE") {
        let mut idx = 1;
        if kw(idx, "TEMP") || kw(idx, "TEMPORARY") {
            idx += 1;
        }
        if kw(idx, "TABLE") {
            idx += 1;
            if kw(idx, "IF") && kw(idx + 1, "NOT") && kw(idx + 2, "EXISTS") {
                idx += 3;
            }
            is_create_migrations_table = true;
            tokens.get(idx).map(|t| t.table_name.as_str())
        } else if kw(idx, "UNIQUE") && kw(idx + 1, "INDEX")
            || kw(idx, "INDEX")
            || kw(idx, "TRIGGER")
        {
            tokens
                .iter()
                .position(|t| !t.quoted && t.text.eq_ignore_ascii_case("ON"))
                .and_then(|pos| tokens.get(pos + 1).map(|t| t.table_name.as_str()))
        } else {
            None
        }
    } else if kw(0, "DROP") && kw(1, "TABLE") {
        let idx = if kw(2, "IF") && kw(3, "EXISTS") { 4 } else { 2 };
        tokens.get(idx).map(|t| t.table_name.as_str())
    } else if kw(0, "INSERT") {
        let idx = if kw(1, "OR") { 3 } else { 1 };
        if kw(idx, "INTO") {
            tokens.get(idx + 1).map(|t| t.table_name.as_str())
        } else {
            None
        }
    } else if kw(0, "REPLACE") && kw(1, "INTO") || kw(0, "DELETE") && kw(1, "FROM") {
        tokens.get(2).map(|t| t.table_name.as_str())
    } else if kw(0, "UPDATE") {
        let idx = if kw(1, "OR") { 3 } else { 1 };
        tokens.get(idx).map(|t| t.table_name.as_str())
    } else {
        None
    };
    target.is_some_and(|unqualified| {
        // `D1Engine::create` already creates `__open_compute_migrations`, so skip its duplicate
        // CREATE TABLE while preserving all INSERT/data rows (R8.3 / 3B-F5).
        // `table_name` only splits on dots outside quoted identifiers (3B-R12).
        (is_create_migrations_table
            && unqualified.eq_ignore_ascii_case("__open_compute_migrations"))
            || unqualified.eq_ignore_ascii_case("__open_compute_meta")
            || unqualified.eq_ignore_ascii_case("refinery_schema_history")
    })
}

struct SqlHeaderToken {
    text: String,
    /// Unquoted table name after splitting any unquoted `schema.` qualifier.
    table_name: String,
    quoted: bool,
}

fn scan_header_tokens(stmt: &str, max_tokens: usize) -> Vec<SqlHeaderToken> {
    let bytes = stmt.as_bytes();
    let mut i = 0_usize;
    let mut out = Vec::new();
    while i < bytes.len() && out.len() < max_tokens {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                let mut text = String::new();
                while i < bytes.len() {
                    if bytes[i] == quote {
                        if bytes.get(i + 1) == Some(&quote) {
                            text.push(quote as char);
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        text.push(bytes[i] as char);
                        i += 1;
                    }
                }
                out.push(SqlHeaderToken {
                    table_name: text.clone(),
                    text,
                    quoted: true,
                });
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                let text = stmt[start..i].to_owned();
                out.push(SqlHeaderToken {
                    table_name: text.clone(),
                    text,
                    quoted: true,
                });
                i = (i + 1).min(bytes.len());
            }
            b'.' => {
                if let Some(last) = out.last_mut() {
                    last.text.push('.');
                    i += 1;
                    let mut next = String::new();
                    if bytes.get(i) == Some(&b'"') || bytes.get(i) == Some(&b'`') {
                        let q = bytes[i];
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == q {
                                if bytes.get(i + 1) == Some(&q) {
                                    next.push(q as char);
                                    i += 2;
                                } else {
                                    i += 1;
                                    break;
                                }
                            } else {
                                next.push(bytes[i] as char);
                                i += 1;
                            }
                        }
                    } else if bytes.get(i) == Some(&b'[') {
                        i += 1;
                        let start_next = i;
                        while i < bytes.len() && bytes[i] != b']' {
                            i += 1;
                        }
                        next.push_str(&stmt[start_next..i]);
                        i = (i + 1).min(bytes.len());
                    } else {
                        let start_next = i;
                        while i < bytes.len()
                            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                        {
                            i += 1;
                        }
                        next.push_str(&stmt[start_next..i]);
                    }
                    last.text.push_str(&next);
                    last.table_name = next;
                } else {
                    i += 1;
                }
            }
            b'(' | b')' | b',' | b'=' => break,
            b'\'' => break,
            _ if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let text = stmt[start..i].to_owned();
                out.push(SqlHeaderToken {
                    table_name: text.clone(),
                    text,
                    quoted: false,
                });
            }
            _ => i += 1,
        }
    }
    out
}

/// Coerce legacy 64-character hex TEXT digests in `__open_compute_migrations` inserts to
/// `X'...'` BLOB literals so backups from pre-BLOB Hybrid ledgers replay cleanly (3B-R13).
fn coerce_legacy_migration_ledger_insert(stmt: &str) -> std::borrow::Cow<'_, str> {
    let tokens = scan_header_tokens(stmt, 6);
    let kw = |idx: usize, expected: &str| {
        tokens
            .get(idx)
            .is_some_and(|t| !t.quoted && t.text.eq_ignore_ascii_case(expected))
    };
    let table_token = if kw(0, "INSERT") {
        let idx = if kw(1, "OR") { 3 } else { 1 };
        if kw(idx, "INTO") {
            tokens.get(idx + 1)
        } else {
            None
        }
    } else if kw(0, "REPLACE") && kw(1, "INTO") {
        tokens.get(2)
    } else {
        None
    };
    if !table_token.is_some_and(|t| {
        t.table_name
            .eq_ignore_ascii_case("__open_compute_migrations")
    }) {
        return std::borrow::Cow::Borrowed(stmt);
    }
    let Some(values_pos) = find_keyword_outside_quotes(stmt, "VALUES") else {
        return std::borrow::Cow::Borrowed(stmt);
    };
    let sha_col_idx = find_migration_sha_column_index(&stmt[..values_pos]);
    let Some(sha_idx) = sha_col_idx else {
        return std::borrow::Cow::Borrowed(stmt);
    };
    let bytes = stmt.as_bytes();
    let mut pos = skip_sql_ws_and_comments(bytes, values_pos + "VALUES".len());
    let mut replacements = Vec::new();
    while bytes.get(pos) == Some(&b'(') {
        let Some(tuple_end) = find_matching_paren(stmt, pos) else {
            break;
        };
        let spans = split_top_level_value_spans(stmt, pos + 1, tuple_end);
        if let Some(&(expr_start, expr_end)) = spans.get(sha_idx) {
            let expr = stmt[expr_start..expr_end].trim();
            if let Some(hex_digest) = decode_legacy_hex_text_literal(expr) {
                replacements.push((expr_start, expr_end, hex_digest));
            }
        }
        pos = skip_sql_ws_and_comments(bytes, tuple_end + 1);
        if bytes.get(pos) == Some(&b',') {
            pos = skip_sql_ws_and_comments(bytes, pos + 1);
        } else {
            break;
        }
    }
    if replacements.is_empty() {
        return std::borrow::Cow::Borrowed(stmt);
    }
    let mut updated = String::with_capacity(stmt.len());
    let mut cursor = 0_usize;
    for (expr_start, expr_end, hex_digest) in replacements {
        updated.push_str(&stmt[cursor..expr_start]);
        updated.push_str("X'");
        updated.push_str(&hex_digest);
        updated.push('\'');
        cursor = expr_end;
    }
    updated.push_str(&stmt[cursor..]);
    std::borrow::Cow::Owned(updated)
}

fn skip_sql_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    i
}

fn find_migration_sha_column_index(prefix: &str) -> Option<usize> {
    let Some(open_idx) = prefix.find('(') else {
        // Default column order in `__open_compute_migrations` is (id, name, sha256, applied_at_ms).
        return Some(2);
    };
    let close_idx = find_matching_paren(prefix, open_idx)?;
    let spans = split_top_level_value_spans(prefix, open_idx + 1, close_idx);
    spans.iter().position(|&(s, e)| {
        let name = prefix[s..e].trim();
        let unquoted = name
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| name.strip_prefix('`').and_then(|v| v.strip_suffix('`')))
            .or_else(|| name.strip_prefix('[').and_then(|v| v.strip_suffix(']')))
            .unwrap_or(name);
        unquoted.eq_ignore_ascii_case("sha256")
    })
}

fn find_keyword_outside_quotes(sql: &str, keyword: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                i += if bytes.get(i + 1) == Some(&b'\'') {
                    2
                } else {
                    in_single = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'"' {
                i += if bytes.get(i + 1) == Some(&b'"') {
                    2
                } else {
                    in_double = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        if in_backtick {
            if b == b'`' {
                i += if bytes.get(i + 1) == Some(&b'`') {
                    2
                } else {
                    in_backtick = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'`' => {
                in_backtick = true;
                i += 1;
            }
            b'[' => {
                in_bracket = true;
                i += 1;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if sql[start..i].eq_ignore_ascii_case(keyword) {
                    return Some(start);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn find_matching_paren(sql: &str, open_idx: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = open_idx + 1;
    let mut depth = 1_usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                i += if bytes.get(i + 1) == Some(&b'\'') {
                    2
                } else {
                    in_single = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'"' {
                i += if bytes.get(i + 1) == Some(&b'"') {
                    2
                } else {
                    in_double = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn split_top_level_value_spans(sql: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let bytes = sql.as_bytes();
    let mut spans = Vec::new();
    let mut item_start = start;
    let mut i = start;
    let mut depth = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < end {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                i += if bytes.get(i + 1) == Some(&b'\'') {
                    2
                } else {
                    in_single = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'"' {
                i += if bytes.get(i + 1) == Some(&b'"') {
                    2
                } else {
                    in_double = false;
                    1
                };
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                spans.push((item_start, i));
                i += 1;
                item_start = i;
            }
            _ => i += 1,
        }
    }
    spans.push((item_start, end));
    spans
}

fn decode_legacy_hex_text_literal(expr: &str) -> Option<String> {
    if let Some(inner) = expr.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
        && inner.len() == 64
        && inner.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(inner.to_ascii_lowercase());
    }
    let upper = expr.to_ascii_uppercase();
    if upper.starts_with("CAST(") && upper.ends_with("AS TEXT)") {
        let inner = expr[5..expr.len() - 8].trim();
        let hex_payload = inner
            .strip_prefix("X'")
            .or_else(|| inner.strip_prefix("x'"))
            .and_then(|s| s.strip_suffix('\''))?;
        let decoded = hex::decode(hex_payload).ok()?;
        if decoded.len() == 64 && decoded.iter().all(u8::is_ascii_hexdigit) {
            return String::from_utf8(decoded)
                .ok()
                .map(|s| s.to_ascii_lowercase());
        }
    }
    None
}

async fn fail_backup(
    storage: &Arc<PlatformStorage>,
    backup_id: &str,
    code: ErrorCode,
    now_ms: i64,
) {
    let storage = storage.clone();
    let backup_id = backup_id.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        D1DatabaseRepository::new(storage.db()).fail_backup(&backup_id, code, now_ms)
    })
    .await;
}

fn replayed_backup_failure(backup: &open_compute_storage::d1::D1BackupRecord) -> PlatformError {
    let code = backup
        .error_code
        .as_deref()
        .map_or(ErrorCode::Internal, d1_error_code);
    PlatformError::new(code, "D1 backup operation previously failed")
}

fn d1_error_code(value: &str) -> ErrorCode {
    [
        ErrorCode::ResourceNotFound,
        ErrorCode::ResourceNotReady,
        ErrorCode::ResourceInvariantViolation,
        ErrorCode::IdempotencyConflict,
        ErrorCode::ArtifactUnavailable,
        ErrorCode::ArtifactIntegrityError,
        ErrorCode::ObjectStorageUnavailable,
        ErrorCode::DiskHardLimit,
        ErrorCode::LimitInvalid,
        ErrorCode::D1DatabaseFull,
        ErrorCode::D1DatabaseCorrupt,
        ErrorCode::D1IdentityMismatch,
        ErrorCode::D1MigrationDrift,
        ErrorCode::Internal,
    ]
    .into_iter()
    .find(|code| code.as_str() == value)
    .unwrap_or(ErrorCode::Internal)
}

fn hash_file(path: &Path) -> Result<([u8; 32], u64), PlatformError> {
    let mut file = std::fs::File::open(path).map_err(|_| internal())?;
    let mut hasher = sha2::Sha256::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|_| internal())?;
        if count == 0 {
            break;
        }
        total = total.checked_add(count as u64).ok_or_else(internal)?;
        hasher.update(&buffer[..count]);
    }
    Ok((hasher.finalize().into(), total))
}

fn internal() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "D1 backup operation failed")
}

#[cfg(test)]
#[path = "d1_backup_tests.rs"]
mod tests;
