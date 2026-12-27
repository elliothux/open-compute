//! Durable KV backup and restore workflows routed through `WorkerdTransport`.

use super::*;
use crate::metrics::MetricsRegistry;
use crate::runtime_bridge::{KvAdminSnapshotEntry, kv_admin_namespace_name};
use base64::Engine as _;
use open_compute_storage::kv::KvPutOptions;
use std::path::Path;

const EXPORT_PAGE_LIMIT: u16 = 256;
const EXPORT_MAX_CONFLICT_RETRIES: usize = 5;
const EXPORT_DEADLINE: Duration = Duration::from_secs(60);
const IMPORT_BATCH_ENTRIES: usize = 256;
const IMPORT_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Create or replay one immutable KV namespace backup without opening `workerd`'s DO SQLite files.
pub(crate) async fn create_backup(
    api: &KvApiState,
    instance_id: InstanceId,
    resource_id: ResourceId,
    key: String,
    now_ms: i64,
) -> Result<open_compute_storage::kv::KvBackupRecord, PlatformError> {
    let _admission = api
        .storage
        .reserve_mutation(api.config.namespace_quota_bytes)?;
    let mut canonical = b"open-compute/kv-backup/v1\0".to_vec();
    canonical.extend_from_slice(instance_id.as_uuid().as_bytes());
    canonical.extend_from_slice(resource_id.as_uuid().as_bytes());
    let fingerprint = api.storage.crypto().fingerprint_request(&canonical);
    let storage = api.storage.clone();
    let reservation_storage = storage.clone();
    let candidate = uuid::Uuid::now_v7().hyphenated().to_string();
    let (namespace, backup) = tokio::task::spawn_blocking(move || {
        let namespace =
            KvNamespaceRepository::new(reservation_storage.db()).get(instance_id, resource_id)?;
        let backup = KvNamespaceRepository::new(reservation_storage.db()).create_backup(
            resource_id,
            &candidate,
            namespace.schema_version,
            &key,
            &fingerprint,
            now_ms,
        )?;
        Ok::<_, PlatformError>((namespace, backup))
    })
    .await
    .map_err(|_| internal())??;
    if backup.state == KvBackupState::Ready {
        return Ok(backup);
    }
    if backup.state == KvBackupState::Failed {
        return Err(replayed_backup_failure(&backup));
    }
    if backup.state != KvBackupState::Creating {
        return Err(PlatformError::new(
            ErrorCode::IdempotencyConflict,
            "KV backup operation cannot resume from its current state",
        ));
    }

    let pin = api.pins.try_pin(resource_id)?;
    let backup_id = backup.id.clone();
    let stage = storage
        .data_dir()
        .backup_staging_dir()
        .join(format!("{backup_id}.sqlite"));
    let prepared = export_namespace_to_staging(
        api,
        instance_id,
        resource_id,
        namespace.quota_bytes,
        now_ms,
        &stage,
    )
    .await;
    let (digest, size) = match prepared {
        Ok(value) => value,
        Err(error) => {
            drop(pin);
            crate::sqlite_staging::remove_sqlite_staging(&stage);
            fail_backup(&api.storage, &backup.id, error.code(), now_ms).await;
            return Err(error);
        }
    };

    let base = format!("backups/kv/{instance_id}/{resource_id}/{backup_id}");
    let relative = format!("{base}/data.sqlite");
    let response = match api
        .artifacts
        .put_kv_backup_file(&relative, &stage, &hex::encode(digest), size)
        .await
    {
        Ok(object_key) => {
            let manifest = KvBackupManifest {
                backup_schema: KV_BACKUP_MANIFEST_SCHEMA,
                backup_id: backup.id.clone(),
                source_resource_id: resource_id,
                kv_schema_version: backup.kv_schema_version,
                sha256: hex::encode(digest),
                size_bytes: size,
                created_at_ms: backup.created_at_ms,
            };
            match serde_json::to_vec(&manifest).map_err(|_| internal()) {
                Ok(encoded) => match api
                    .artifacts
                    .put_kv_backup_manifest(
                        &format!("{base}/manifest.json"),
                        bytes::Bytes::from(encoded),
                    )
                    .await
                {
                    Ok(_) => {
                        let storage = api.storage.clone();
                        let backup_id = backup.id.clone();
                        tokio::task::spawn_blocking(move || {
                            KvNamespaceRepository::new(storage.db()).complete_backup(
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
                        let _ = api.artifacts.delete_kv_backup(&object_key).await;
                        Err(error)
                    }
                },
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    drop(pin);
    crate::sqlite_staging::remove_sqlite_staging(&stage);
    match response {
        Ok(backup) => Ok(backup),
        Err(error) => {
            fail_backup(&api.storage, &backup.id, error.code(), now_ms).await;
            Err(error)
        }
    }
}

async fn export_namespace_to_staging(
    api: &KvApiState,
    instance_id: InstanceId,
    resource_id: ResourceId,
    quota_bytes: u64,
    now_ms: i64,
    stage: &Path,
) -> Result<([u8; 32], u64), PlatformError> {
    let work_stage = stage.with_extension("work.sqlite");
    let namespace_name = kv_admin_namespace_name(instance_id, resource_id);
    let deadline = std::time::Instant::now() + EXPORT_DEADLINE;

    for attempt in 0..=EXPORT_MAX_CONFLICT_RETRIES {
        if std::time::Instant::now() >= deadline {
            crate::sqlite_staging::remove_sqlite_staging(&work_stage);
            return Err(PlatformError::new(
                ErrorCode::KvBusy,
                "KV backup export exceeded consistency retry deadline",
            ));
        }
        let stage_init = stage.to_path_buf();
        let work_init = work_stage.clone();
        let engine = tokio::task::spawn_blocking(move || {
            crate::sqlite_staging::remove_sqlite_staging(&stage_init);
            crate::sqlite_staging::remove_sqlite_staging(&work_init);
            KvEngine::create(&work_init, instance_id, resource_id, now_ms, quota_bytes)
        })
        .await
        .map_err(|_| internal())??;
        let engine = Arc::new(engine);

        let mut cursor: Option<String> = None;
        let mut expected_mutation_version: Option<u64> = None;
        let mut as_of_ms: Option<i64> = None;
        let export_result: Result<(), PlatformError> = async {
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err(PlatformError::new(
                        ErrorCode::KvBusy,
                        "KV backup export exceeded consistency retry deadline",
                    ));
                }
                let page = api
                    .transport()
                    .kv_export_page(
                        &namespace_name,
                        cursor.as_deref(),
                        Some(EXPORT_PAGE_LIMIT),
                        expected_mutation_version,
                        as_of_ms,
                    )
                    .await?;
                match expected_mutation_version {
                    None => {
                        expected_mutation_version = Some(page.mutation_version);
                        as_of_ms = Some(page.as_of_ms);
                    }
                    Some(expected) if page.mutation_version != expected => {
                        return Err(PlatformError::new(
                            ErrorCode::KvBusy,
                            "KV namespace changed during export",
                        ));
                    }
                    Some(_) => {}
                }
                if !page.entries.is_empty() {
                    let engine_write = engine.clone();
                    let entries = page.entries;
                    let write_now_ms = as_of_ms.unwrap_or(now_ms).max(0);
                    tokio::task::spawn_blocking(move || {
                        for entry in entries {
                            let value = base64::engine::general_purpose::STANDARD
                                .decode(&entry.value_base64)
                                .map_err(|_| internal())?;
                            let options = KvPutOptions {
                                expires_at_ms: entry.expiration_ms.filter(|ms| *ms > 0),
                                metadata_json: entry.metadata_json.map(String::into_bytes),
                            };
                            engine_write.put_backup_entry(
                                &entry.key,
                                &value,
                                &options,
                                write_now_ms,
                            )?;
                        }
                        Ok::<_, PlatformError>(())
                    })
                    .await
                    .map_err(|_| internal())??;
                }
                if page.list_complete {
                    break;
                }
                let next = page.cursor.filter(|value| !value.is_empty());
                if next.is_none() || next == cursor {
                    return Err(PlatformError::new(
                        ErrorCode::KvUnavailable,
                        "KV export pagination did not advance",
                    ));
                }
                cursor = next;
            }
            Ok(())
        }
        .await;

        match export_result {
            Ok(()) => {
                let stage_final = stage.to_path_buf();
                let work_cleanup = work_stage.clone();
                let result = tokio::task::spawn_blocking(move || {
                    engine.quick_check()?;
                    engine.online_backup(&stage_final)?;
                    drop(engine);
                    crate::sqlite_staging::remove_sqlite_staging(&work_cleanup);
                    hash_file(&stage_final)
                })
                .await
                .map_err(|_| internal())?;
                if result.is_err() {
                    crate::sqlite_staging::remove_sqlite_staging(&work_stage);
                }
                return result;
            }
            Err(error)
                if error.code() == ErrorCode::KvBusy
                    && attempt < EXPORT_MAX_CONFLICT_RETRIES
                    && std::time::Instant::now() < deadline =>
            {
                drop(engine);
                crate::sqlite_staging::remove_sqlite_staging(&work_stage);
            }
            Err(error) => {
                drop(engine);
                crate::sqlite_staging::remove_sqlite_staging(&work_stage);
                return Err(error);
            }
        }
    }

    crate::sqlite_staging::remove_sqlite_staging(&work_stage);
    Err(PlatformError::new(
        ErrorCode::KvBusy,
        "KV namespace changed repeatedly during backup export",
    ))
}

/// Restore a ready KV backup (new or legacy SQLite) as a new Hybrid KV namespace.
pub(crate) async fn restore_backup(
    api: &KvApiState,
    metrics: &MetricsRegistry,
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
        KvNamespaceRepository::new(storage.db()).get_backup(instance_id, &selected_backup_id)
    })
    .await
    .map_err(|_| internal())??;
    if backup.state != KvBackupState::Ready {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotReady,
            "KV backup is not ready for restore",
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
    let manifest_key = api.artifacts.kv_backup_manifest_key(&object_key)?;
    let manifest_bytes = api.artifacts.get_kv_backup_manifest(&manifest_key).await?;
    match serde_json::from_slice::<KvBackupManifest>(&manifest_bytes) {
        Ok(value)
            if serde_json::to_vec(&value).ok().as_deref() == Some(manifest_bytes.as_ref())
                && value.backup_schema == KV_BACKUP_MANIFEST_SCHEMA
                && value.backup_id == backup.id
                && value.source_resource_id == backup.source_resource_id
                && value.kv_schema_version == backup.kv_schema_version
                && value.sha256 == hex::encode(digest)
                && value.size_bytes == size
                && value.created_at_ms == backup.created_at_ms => {}
        _ => {
            metrics.inc_kv_corruption(1);
            return Err(PlatformError::new(
                ErrorCode::ArtifactIntegrityError,
                "KV backup manifest failed integrity validation",
            ));
        }
    }
    let storage = api.storage.clone();
    let source_resource = backup.source_resource_id;
    let source = tokio::task::spawn_blocking(move || {
        ResourceRepository::new(storage.db()).get(instance_id, source_resource)
    })
    .await
    .map_err(|_| internal())??;
    let stage = api
        .storage
        .data_dir()
        .backup_staging_dir()
        .join(format!("{}.restore", uuid::Uuid::now_v7().hyphenated()));
    let stage_for_create = stage.clone();
    let mut file = tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        options.open(stage_for_create)
    })
    .await
    .map_err(|_| internal())?
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::KvStorageFull,
            "failed to create KV restore staging file",
        )
    })?;
    if let Err(error) = api
        .artifacts
        .download_kv_backup(&object_key, &hex::encode(digest), size, &mut file)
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
        source_account: source.instance_id,
        source_resource: source.id,
        backup_id: backup.id,
        new_name,
        idempotency_key: restore_key,
        request_id,
        now_ms,
        quota_bytes: api.config.namespace_quota_bytes,
        max_resources_per_instance: api.max_resources_per_instance,
    };
    let restored = restore_downloaded_namespace(api, &stage, &operation).await;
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
    source_account: InstanceId,
    source_resource: ResourceId,
    backup_id: String,
    new_name: String,
    idempotency_key: String,
    request_id: RequestId,
    now_ms: i64,
    quota_bytes: u64,
    max_resources_per_instance: u32,
}

enum ReservedRestore {
    Replay(Vec<u8>),
    Pending {
        resource: open_compute_storage::resources::ResourceRecord,
        fingerprint: [u8; 32],
    },
}

async fn restore_downloaded_namespace(
    api: &KvApiState,
    source: &Path,
    operation: &RestoreOperation,
) -> Result<CreateResourceOutcome, PlatformError> {
    // 1. Validate downloaded backup SQLite file via KvEngine::restore into a private temp file.
    let source_path = source.to_path_buf();
    let verify_stage = api
        .storage
        .data_dir()
        .backup_staging_dir()
        .join(format!("{}.verify", uuid::Uuid::now_v7().hyphenated()));
    let source_account = operation.source_account;
    let source_resource = operation.source_resource;
    let backup_id_for_read = operation.backup_id.clone();
    let now_for_read = operation.now_ms;
    let quota_for_read = operation.quota_bytes;
    let entries = tokio::task::spawn_blocking(move || {
        let res = read_and_validate_backup_sqlite(
            &source_path,
            &verify_stage,
            source_account,
            source_resource,
            &backup_id_for_read,
            now_for_read,
            quota_for_read,
        );
        crate::sqlite_staging::remove_sqlite_staging(&verify_stage);
        res
    })
    .await
    .map_err(|_| internal())??;

    // 2. Reserve target namespace resource + catalog row in control.sqlite.
    let storage = api.storage.clone();
    let instance_id = operation.instance_id;
    let backup_id = operation.backup_id.clone();
    let new_name = operation.new_name.clone();
    let idempotency_key = operation.idempotency_key.clone();
    let request_id = operation.request_id;
    let now_ms = operation.now_ms;
    let quota_bytes = operation.quota_bytes;
    let max_resources = operation.max_resources_per_instance;
    let reserved = tokio::task::spawn_blocking(move || {
        reserve_restore_namespace(
            &storage,
            instance_id,
            &backup_id,
            &new_name,
            &idempotency_key,
            request_id,
            now_ms,
            quota_bytes,
            max_resources,
        )
    })
    .await
    .map_err(|_| internal())??;

    let (resource, fingerprint) = match reserved {
        ReservedRestore::Replay(bytes) => return Ok(CreateResourceOutcome::Replay(bytes)),
        ReservedRestore::Pending {
            resource,
            fingerprint,
        } => (resource, fingerprint),
    };

    // 3. Serialize imports per target resource, never import into an already-Ready resource,
    //    and atomically publish Ready + completed idempotency state in one transaction.
    let _import_guard = lock_kv_restore(resource.id).await;
    let storage_check = api.storage.clone();
    let current_state = tokio::task::spawn_blocking(move || {
        ResourceRepository::new(storage_check.db())
            .get(resource.instance_id, resource.id)
            .map(|r| r.state)
    })
    .await
    .map_err(|_| internal())??;
    if current_state == ResourceState::Creating {
        let target_namespace = kv_admin_namespace_name(resource.instance_id, resource.id);
        let mut batch = Vec::new();
        let mut batch_bytes = 0_usize;
        for entry in entries {
            let entry_bytes = entry.key.len().saturating_add(entry.value_base64.len());
            if !batch.is_empty()
                && (batch.len() >= IMPORT_BATCH_ENTRIES
                    || batch_bytes.saturating_add(entry_bytes) > IMPORT_BATCH_BYTES)
            {
                api.transport()
                    .kv_import_entries(&target_namespace, &batch)
                    .await?;
                batch.clear();
                batch_bytes = 0;
            }
            batch_bytes = batch_bytes.saturating_add(entry_bytes);
            batch.push(entry);
        }
        if !batch.is_empty() {
            api.transport()
                .kv_import_entries(&target_namespace, &batch)
                .await?;
        }
    } else if current_state != ResourceState::Ready {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotReady,
            "KV restore cannot resume from this resource state",
        ));
    }

    // 4. Atomically mark target namespace Ready and finalize idempotency record.
    let storage = api.storage.clone();
    let idempotency_key = operation.idempotency_key.clone();
    let now_ms = operation.now_ms;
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
            now_ms,
        )?;
        Ok(match replay {
            Some(bytes) => CreateResourceOutcome::Replay(bytes),
            None => CreateResourceOutcome::Applied(result),
        })
    })
    .await
    .map_err(|_| internal())?
}

async fn lock_kv_restore(resource_id: ResourceId) -> tokio::sync::OwnedMutexGuard<()> {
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

#[allow(clippy::too_many_arguments)]
fn reserve_restore_namespace(
    storage: &PlatformStorage,
    instance_id: InstanceId,
    backup_id: &str,
    new_name: &str,
    idempotency_key: &str,
    request_id: RequestId,
    now_ms: i64,
    quota_bytes: u64,
    max_resources_per_instance: u32,
) -> Result<ReservedRestore, PlatformError> {
    let mut canonical = b"open-compute/kv-restore/v1\0".to_vec();
    canonical.extend_from_slice(instance_id.as_uuid().as_bytes());
    canonical.extend_from_slice(backup_id.as_bytes());
    canonical.push(0);
    canonical.extend_from_slice(new_name.as_bytes());
    canonical.extend_from_slice(&quota_bytes.to_be_bytes());
    let fingerprint = storage.crypto().fingerprint_request(&canonical);
    let repository = ResourceRepository::new(storage.db());
    let reservation = repository.reserve_create(
        &ReserveResourceCreate {
            instance_id,
            kind: BindingKind::KvNamespace,
            name: new_name,
            idempotency_key,
            fingerprint_key_id: storage.crypto().fingerprint_key_id(),
            request_fingerprint: &fingerprint,
            resource_id: ResourceId::generate(),
            driver_schema_version: open_compute_storage::kv::KV_SCHEMA_VERSION,
            request_id,
            now_ms,
            expires_at_ms: now_ms.saturating_add(24 * 60 * 60 * 1000),
        },
        max_resources_per_instance,
    )?;
    let resource = match reservation {
        ResourceCreateReservation::Complete(response) => {
            return Ok(ReservedRestore::Replay(response));
        }
        ResourceCreateReservation::Reserved(resource)
        | ResourceCreateReservation::Continue(resource) => resource,
    };
    let catalog = KvNamespaceRepository::new(storage.db());
    let storage_key = KvPaths::storage_key(resource.instance_id, resource.id);
    let record = if resource.state == ResourceState::Creating {
        catalog.ensure_restoring_namespace(
            &resource,
            &storage_key,
            open_compute_storage::kv::KV_SCHEMA_VERSION,
            quota_bytes,
            backup_id,
        )?
    } else {
        catalog.get(resource.instance_id, resource.id)?
    };
    if record.restore_backup_id.as_deref() != Some(backup_id) {
        return Err(PlatformError::new(
            ErrorCode::ResourceInvariantViolation,
            "KV restore intent does not match durable authority",
        ));
    }
    Ok(ReservedRestore::Pending {
        resource,
        fingerprint,
    })
}

fn read_and_validate_backup_sqlite(
    source: &Path,
    verify_stage: &Path,
    expected_instance: InstanceId,
    expected_resource: ResourceId,
    backup_id: &str,
    now_ms: i64,
    quota_bytes: u64,
) -> Result<Vec<KvAdminSnapshotEntry>, PlatformError> {
    crate::sqlite_staging::remove_sqlite_staging(verify_stage);
    let engine = KvEngine::restore(
        source,
        verify_stage,
        expected_instance,
        expected_resource,
        expected_instance,
        ResourceId::generate(),
        backup_id,
        now_ms.max(0),
        quota_bytes,
    )?;
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let page = engine.list("", after.as_deref(), 1000, now_ms.max(0))?;
        for row in &page.rows {
            let key = String::from_utf8(row.key.clone()).map_err(|_| corrupt_backup())?;
            if let Some(entry) = engine.get(&key, now_ms.max(0))? {
                let metadata_json = entry
                    .metadata_json
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(|_| corrupt_backup())?;
                out.push(KvAdminSnapshotEntry {
                    key,
                    value_base64: base64::engine::general_purpose::STANDARD.encode(&entry.value),
                    expiration_ms: entry.expires_at_ms,
                    metadata_json,
                });
            }
        }
        if page.complete {
            break;
        }
        after = page.rows.last().map(|row| row.key.clone());
        if after.is_none() {
            break;
        }
    }
    Ok(out)
}

fn corrupt_backup() -> PlatformError {
    PlatformError::new(
        ErrorCode::KvCorrupt,
        "KV backup SQLite snapshot failed integrity validation",
    )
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
        KvNamespaceRepository::new(storage.db()).fail_backup(&backup_id, code, now_ms)
    })
    .await;
}

fn replayed_backup_failure(backup: &open_compute_storage::kv::KvBackupRecord) -> PlatformError {
    let code = backup
        .error_code
        .as_deref()
        .map_or(ErrorCode::Internal, kv_error_code);
    PlatformError::new(code, "KV backup operation previously failed")
}

fn kv_error_code(value: &str) -> ErrorCode {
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
        ErrorCode::KvStorageFull,
        ErrorCode::KvUnavailable,
        ErrorCode::KvCorrupt,
        ErrorCode::KvBusy,
        ErrorCode::Internal,
    ]
    .into_iter()
    .find(|code| code.as_str() == value)
    .unwrap_or(ErrorCode::Internal)
}

pub(super) fn hash_file(path: &Path) -> Result<([u8; 32], u64), PlatformError> {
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

#[cfg(test)]
#[path = "kv_backup_tests.rs"]
mod tests;
