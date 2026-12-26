//! Durable D1 SQL export/import and Time Travel workflows routed through `WorkerdTransport`.

use super::{D1Coordinator, checked_wall_now_ms, ensure_d1_storage_headroom, protocol_error};
use crate::runtime_bridge::d1_admin_database_name;
use md5::Md5;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use open_compute_storage::PlatformStorage;
use open_compute_storage::d1::{
    D1_MAX_TRANSFER_SQL_BYTES, D1DatabaseRecord, D1Engine, D1ExportOptions, D1Paths,
    D1SnapshotRecord, D1SnapshotRepository, D1TransferAction, D1TransferKind, D1TransferRecord,
    D1TransferState, NewD1Transfer,
};
use sha2::{Digest as _, Sha256};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

const D1_COMPLETED_HISTORY_POINTS: u32 = 8;
const D1_TRANSFER_FILES: u32 = 8;
const D1_TRANSFER_TOKEN_TTL_MS: i64 = 60 * 60 * 1000;
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const EMPTY_SQL_SNAPSHOT: &[u8] = b"-- empty database\n";

/// Official D1 time-travel source selector after transport validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum D1TimeTravelTarget {
    /// Opaque same-database completed-history bookmark.
    Bookmark(String),
    /// Nearest completed snapshot at or before this Unix millisecond.
    TimestampMs(i64),
}

/// One durable transfer session plus its reconstructable short-lived URL capability.
#[derive(Clone, Debug, PartialEq)]
pub struct D1TransferGrant {
    /// Durable transfer lifecycle record.
    pub transfer: D1TransferRecord,
    /// Opaque capability presented only on the upload/download URL.
    pub token: String,
}

impl D1Coordinator {
    /// Generate and persist a restart-safe SQL export anchored to completed history.
    pub async fn begin_export(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        options: D1ExportOptions,
    ) -> Result<D1TransferGrant, PlatformError> {
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let snapshot = self
            .checkpoint_completed_history_preserving(&catalog, None)
            .await?;
        let session_id = uuid::Uuid::now_v7().hyphenated().to_string();
        let filename = format!("export-{resource_id}-{session_id}.sql");
        let token = transfer_token(
            &self.storage,
            instance_id,
            resource_id,
            &session_id,
            D1TransferAction::Download,
        );
        let token_fingerprint = transfer_token_fingerprint(&self.storage, &token);
        let storage = self.storage.clone();
        let catalog_for_reserve = catalog.clone();
        let session_for_reserve = session_id.clone();
        let filename_for_reserve = filename.clone();
        let transfer = tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog_for_reserve)?;
            let now_ms = checked_wall_now_ms();
            let repository = D1SnapshotRepository::new(storage.db());
            repository.ensure_transfer_file_capacity(
                instance_id,
                resource_id,
                D1_TRANSFER_FILES,
                now_ms,
            )?;
            let expires_at_ms = now_ms
                .checked_add(D1_TRANSFER_TOKEN_TTL_MS)
                .ok_or_else(history_invariant)?;
            repository.create_transfer(&NewD1Transfer {
                id: &session_for_reserve,
                instance_id,
                resource_id,
                kind: D1TransferKind::Export,
                at_session_version: snapshot.session_version,
                filename: &filename_for_reserve,
                etag_md5: None,
                token_fingerprint: &token_fingerprint,
                token_action: D1TransferAction::Download,
                token_expires_at_ms: expires_at_ms,
                now_ms,
            })
        })
        .await
        .map_err(|_| protocol_error())??;

        let db_name = d1_admin_database_name(instance_id, resource_id);
        let export_result = async {
            let exported = self.transport.d1_export(&db_name, &options).await?;
            if exported.sql.len() > D1_MAX_TRANSFER_SQL_BYTES {
                return Err(limit_error());
            }
            let bytes = normalize_sql_bytes(exported.sql);
            let sha256: [u8; 32] = Sha256::digest(&bytes).into();
            let size = u64::try_from(bytes.len()).map_err(|_| history_invariant())?;
            let storage = self.storage.clone();
            let session = session_id.clone();
            let name = filename.clone();
            tokio::task::spawn_blocking(move || {
                let paths = D1Paths::open(storage.data_dir().root())?;
                let key =
                    paths.write_transfer(instance_id, resource_id, &session, &name, &bytes)?;
                D1SnapshotRepository::new(storage.db()).complete_export(
                    instance_id,
                    &session,
                    &key,
                    &sha256,
                    size,
                    checked_wall_now_ms(),
                )
            })
            .await
            .map_err(|_| protocol_error())?
        }
        .await;

        match export_result {
            Ok(completed) => Ok(D1TransferGrant {
                transfer: completed,
                token,
            }),
            Err(error) => {
                let storage = self.storage.clone();
                let transfer_id = transfer.id.clone();
                let code = error.code();
                let _ = tokio::task::spawn_blocking(move || {
                    D1SnapshotRepository::new(storage.db()).fail_transfer(
                        instance_id,
                        &transfer_id,
                        code,
                        checked_wall_now_ms(),
                    )
                })
                .await;
                Err(error)
            }
        }
    }

    /// Reserve or replay one SQL import upload session for a stable database/ETag input.
    pub async fn begin_import(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        etag_md5: [u8; 16],
    ) -> Result<D1TransferGrant, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let snapshot = self
            .checkpoint_completed_history_preserving(&catalog, None)
            .await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            let repository = D1SnapshotRepository::new(storage.db());
            let filename = format!("import-{resource_id}-{}.sql", hex::encode(etag_md5));
            if let Some(existing) = repository.transfer_by_filename(
                instance_id,
                resource_id,
                D1TransferKind::Import,
                &filename,
            )? {
                if existing.etag_md5 != Some(etag_md5)
                    || matches!(
                        existing.state,
                        D1TransferState::Failed | D1TransferState::Expired
                    )
                {
                    return Err(idempotency_conflict());
                }
                let token = transfer_token(
                    &storage,
                    instance_id,
                    resource_id,
                    &existing.id,
                    D1TransferAction::Upload,
                );
                return Ok(D1TransferGrant {
                    transfer: existing,
                    token,
                });
            }
            let now_ms = checked_wall_now_ms();
            let expires_at_ms = now_ms
                .checked_add(D1_TRANSFER_TOKEN_TTL_MS)
                .ok_or_else(history_invariant)?;
            let session_id = uuid::Uuid::now_v7().hyphenated().to_string();
            let token = transfer_token(
                &storage,
                instance_id,
                resource_id,
                &session_id,
                D1TransferAction::Upload,
            );
            let token_fingerprint = transfer_token_fingerprint(&storage, &token);
            let transfer = repository.create_transfer(&NewD1Transfer {
                id: &session_id,
                instance_id,
                resource_id,
                kind: D1TransferKind::Import,
                at_session_version: snapshot.session_version,
                filename: &filename,
                etag_md5: Some(&etag_md5),
                token_fingerprint: &token_fingerprint,
                token_action: D1TransferAction::Upload,
                token_expires_at_ms: expires_at_ms,
                now_ms,
            })?;
            Ok(D1TransferGrant { transfer, token })
        })
        .await
        .map_err(|_| protocol_error())?
    }

    /// Authenticate one import upload capability before reading its request body.
    pub async fn authorize_import_upload(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
        token: String,
    ) -> Result<D1TransferRecord, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            let fingerprint = transfer_token_fingerprint(&storage, &token);
            D1SnapshotRepository::new(storage.db()).authorize_transfer_token(
                instance_id,
                resource_id,
                &session_id,
                D1TransferAction::Upload,
                &fingerprint,
                checked_wall_now_ms(),
            )
        })
        .await
        .map_err(|_| protocol_error())?
    }

    /// Verify and durably publish one import upload, including quoted-ETag replay evidence.
    pub async fn upload_import(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
        token: String,
        bytes: Vec<u8>,
    ) -> Result<D1TransferRecord, PlatformError> {
        if bytes.is_empty() || bytes.len() > D1_MAX_TRANSFER_SQL_BYTES {
            return Err(limit_error());
        }
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            let repository = D1SnapshotRepository::new(storage.db());
            let token_fingerprint = transfer_token_fingerprint(&storage, &token);
            let transfer = repository.authorize_transfer_token(
                instance_id,
                resource_id,
                &session_id,
                D1TransferAction::Upload,
                &token_fingerprint,
                checked_wall_now_ms(),
            )?;
            let actual_etag: [u8; 16] = Md5::digest(&bytes).into();
            let expected_etag = transfer.etag_md5.ok_or_else(history_invariant)?;
            if actual_etag != expected_etag {
                return Err(transfer_integrity_error());
            }
            let sha256: [u8; 32] = Sha256::digest(&bytes).into();
            let size = u64::try_from(bytes.len()).map_err(|_| limit_error())?;
            let key =
                D1Paths::transfer_key(instance_id, resource_id, &session_id, &transfer.filename);
            if transfer.state == D1TransferState::Uploading {
                repository.ensure_transfer_file_capacity(
                    instance_id,
                    resource_id,
                    D1_TRANSFER_FILES,
                    checked_wall_now_ms(),
                )?;
                let published = paths.write_transfer(
                    instance_id,
                    resource_id,
                    &session_id,
                    &transfer.filename,
                    &bytes,
                )?;
                if published != key {
                    return Err(history_invariant());
                }
            } else {
                let existing = paths.read_transfer(
                    transfer.file_key.as_deref().ok_or_else(history_invariant)?,
                    instance_id,
                    resource_id,
                    &session_id,
                    &transfer.filename,
                )?;
                if existing != bytes {
                    return Err(transfer_integrity_error());
                }
            }
            repository.complete_upload(
                instance_id,
                &session_id,
                &key,
                &expected_etag,
                &sha256,
                size,
                checked_wall_now_ms(),
            )
        })
        .await
        .map_err(|_| protocol_error())?
    }

    /// Apply one verified uploaded SQL import through `WorkerdTransport`.
    pub async fn ingest_import(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
    ) -> Result<D1TransferRecord, PlatformError> {
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;

        let storage = self.storage.clone();
        let session_for_read = session_id.clone();
        let catalog_for_read = catalog.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog_for_read)?;
            let repository = D1SnapshotRepository::new(storage.db());
            let transfer = repository.transfer(instance_id, &session_for_read)?;
            if transfer.resource_id != resource_id {
                return Err(history_invariant());
            }
            if transfer.state == D1TransferState::Complete {
                return Ok((transfer, None));
            }
            if !matches!(
                transfer.state,
                D1TransferState::Uploaded | D1TransferState::Ingesting
            ) {
                return Err(history_invariant());
            }
            repository.ensure_completed_snapshot_capacity(
                instance_id,
                resource_id,
                D1_COMPLETED_HISTORY_POINTS,
                [None, None],
            )?;
            ensure_d1_storage_headroom(&storage)?;
            let bytes = paths.read_transfer(
                transfer.file_key.as_deref().ok_or_else(history_invariant)?,
                instance_id,
                resource_id,
                &session_for_read,
                &transfer.filename,
            )?;
            verify_import_bytes(&transfer, &bytes)?;
            let _ = std::str::from_utf8(&bytes).map_err(|_| transfer_integrity_error())?;
            Ok((transfer, Some(bytes)))
        })
        .await
        .map_err(|_| protocol_error())??;

        let (transfer, Some(sql_bytes)) = prepared else {
            return Ok(prepared.0);
        };

        let result_version = transfer
            .at_session_version
            .checked_add(1)
            .ok_or_else(history_invariant)?;
        let db_name = d1_admin_database_name(instance_id, resource_id);
        let outcome: Result<D1TransferRecord, PlatformError> = async {
            let imported = self.transport.d1_import(&db_name, sql_bytes).await?;
            let storage = self.storage.clone();
            let session = session_id.clone();
            let num_queries = imported.num_queries;
            let duration_ms = imported.duration_ms;
            let rows_read = imported.rows_read;
            let rows_written = imported.rows_written;
            let size_after = imported.size_after;
            tokio::task::spawn_blocking(move || {
                D1SnapshotRepository::new(storage.db()).begin_ingest(
                    instance_id,
                    &session,
                    num_queries,
                    duration_ms,
                    rows_read,
                    rows_written,
                    size_after,
                    checked_wall_now_ms(),
                )
            })
            .await
            .map_err(|_| protocol_error())??;

            let exported = self
                .transport
                .d1_export(&db_name, &D1ExportOptions::default())
                .await
                .map_err(|_| result_unknown_error())?;
            let snapshot_bytes = normalize_sql_bytes(exported.sql);
            let storage = self.storage.clone();
            let session = session_id.clone();
            let catalog_for_complete = catalog.clone();
            tokio::task::spawn_blocking(move || {
                let paths = D1Paths::open(storage.data_dir().root())?;
                persist_sql_snapshot(
                    &storage,
                    &paths,
                    &catalog_for_complete,
                    result_version,
                    &snapshot_bytes,
                )?;
                let completed = D1SnapshotRepository::new(storage.db()).complete_import(
                    instance_id,
                    &session,
                    result_version,
                    num_queries,
                    checked_wall_now_ms(),
                )?;
                prune_snapshot_history(&storage, &paths, &catalog_for_complete, [None, None])?;
                Ok(completed)
            })
            .await
            .map_err(|_| result_unknown_error())?
        }
        .await;

        if let Err(error) = &outcome
            && error.code() != ErrorCode::D1ResultUnknown
        {
            let storage = self.storage.clone();
            let session = session_id.clone();
            let code = error.code();
            let _ = tokio::task::spawn_blocking(move || {
                D1SnapshotRepository::new(storage.db()).fail_transfer(
                    instance_id,
                    &session,
                    code,
                    checked_wall_now_ms(),
                )
            })
            .await;
        }
        outcome
    }

    /// Poll one transfer session through the database lane.
    pub async fn transfer(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
    ) -> Result<D1TransferRecord, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            D1SnapshotRepository::new(storage.db()).transfer(instance_id, &session_id)
        })
        .await
        .map_err(|_| protocol_error())?
    }

    /// Read one export session and reconstruct only its scoped download capability.
    pub async fn export_transfer(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
    ) -> Result<D1TransferGrant, PlatformError> {
        let transfer = self
            .transfer(instance_id, resource_id, session_id.clone())
            .await?;
        if transfer.kind != D1TransferKind::Export {
            return Err(history_invariant());
        }
        Ok(D1TransferGrant {
            transfer,
            token: transfer_token(
                &self.storage,
                instance_id,
                resource_id,
                &session_id,
                D1TransferAction::Download,
            ),
        })
    }

    /// Authorize and read one completed SQL export body for the download endpoint.
    pub async fn download_export(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        session_id: String,
        token: String,
    ) -> Result<Vec<u8>, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            let repository = D1SnapshotRepository::new(storage.db());
            let token_fingerprint = transfer_token_fingerprint(&storage, &token);
            let transfer = repository.authorize_transfer_token(
                instance_id,
                resource_id,
                &session_id,
                D1TransferAction::Download,
                &token_fingerprint,
                checked_wall_now_ms(),
            )?;
            let bytes = paths.read_transfer(
                transfer.file_key.as_deref().ok_or_else(history_invariant)?,
                instance_id,
                resource_id,
                &session_id,
                &transfer.filename,
            )?;
            verify_export_bytes(&transfer, &bytes)?;
            Ok(bytes)
        })
        .await
        .map_err(|_| protocol_error())?
    }

    /// Resolve one completed history point to an opaque same-database bookmark.
    pub async fn time_travel_bookmark(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        timestamp_ms: Option<i64>,
    ) -> Result<String, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let snapshot = match timestamp_ms {
            Some(timestamp) => {
                let storage = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let paths = D1Paths::open(storage.data_dir().root())?;
                    prune_expired_transfer_history(&storage, &paths, &catalog)?;
                    D1SnapshotRepository::new(storage.db())
                        .snapshot_at_or_before(instance_id, resource_id, timestamp)?
                        .ok_or_else(|| {
                            PlatformError::new(
                                ErrorCode::ResourceNotFound,
                                "D1 completed history point was not found",
                            )
                        })
                })
                .await
                .map_err(|_| protocol_error())??
            }
            None => {
                self.checkpoint_completed_history_preserving(&catalog, None)
                    .await?
            }
        };
        self.storage
            .crypto()
            .seal_d1_bookmark(instance_id, resource_id, snapshot.session_version)
    }

    /// Seal a bookmark for one exact completed history version.
    pub async fn bookmark_at_version(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        version: u64,
    ) -> Result<String, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            D1SnapshotRepository::new(storage.db())
                .snapshot(instance_id, resource_id, version)
                .map(|_| ())
        })
        .await
        .map_err(|_| protocol_error())??;
        self.storage
            .crypto()
            .seal_d1_bookmark(instance_id, resource_id, version)
    }

    /// Restore this database identity to a completed bookmark or timestamp snapshot.
    ///
    /// Supports both new Hybrid UTF-8 SQL snapshots and pre-existing legacy binary SQLite
    /// snapshots in `d1_snapshots` (converted offline to SQL before replaying via `WorkerdTransport`).
    pub async fn time_travel_restore(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        target: D1TimeTravelTarget,
    ) -> Result<String, PlatformError> {
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;

        let storage = self.storage.clone();
        let catalog_for_lookup = catalog.clone();
        let source = tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog_for_lookup)?;
            let repository = D1SnapshotRepository::new(storage.db());
            match target {
                D1TimeTravelTarget::Bookmark(bookmark) => {
                    let version =
                        storage
                            .crypto()
                            .open_d1_bookmark(instance_id, resource_id, &bookmark)?;
                    repository.snapshot(instance_id, resource_id, version)
                }
                D1TimeTravelTarget::TimestampMs(timestamp) => repository
                    .snapshot_at_or_before(instance_id, resource_id, timestamp)?
                    .ok_or_else(|| {
                        PlatformError::new(
                            ErrorCode::ResourceNotFound,
                            "D1 completed history point was not found",
                        )
                    }),
            }
        })
        .await
        .map_err(|_| protocol_error())??;

        let latest = self
            .checkpoint_completed_history_preserving(&catalog, Some(source.session_version))
            .await?;

        let storage = self.storage.clone();
        let source_for_prepare = source.clone();
        let latest_version = latest.session_version;
        let (intent, restore_sql) = tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            let repository = D1SnapshotRepository::new(storage.db());
            repository.ensure_completed_snapshot_capacity(
                instance_id,
                resource_id,
                D1_COMPLETED_HISTORY_POINTS,
                [
                    Some(source_for_prepare.session_version),
                    Some(latest_version),
                ],
            )?;
            ensure_d1_storage_headroom(&storage)?;
            if source_for_prepare.session_version > latest_version {
                return Err(history_invariant());
            }
            let restore_sql = read_snapshot_as_sql(&paths, instance_id, &source_for_prepare)?;
            let canonical = format!(
                "d1-time-travel-restore\0{instance_id}\0{resource_id}\0{}\0{}",
                source_for_prepare.session_version, latest_version
            );
            let fingerprint = storage.crypto().fingerprint_request(canonical.as_bytes());
            let intent_id = uuid::Uuid::now_v7().hyphenated().to_string();
            let intent = repository.prepare_restore(
                instance_id,
                resource_id,
                &intent_id,
                source_for_prepare.session_version,
                latest_version,
                &fingerprint,
                checked_wall_now_ms(),
            )?;
            Ok::<_, PlatformError>((intent, restore_sql))
        })
        .await
        .map_err(|_| protocol_error())??;

        let db_name = d1_admin_database_name(instance_id, resource_id);
        self.transport
            .d1_restore(&db_name, restore_sql)
            .await
            .map_err(|_| result_unknown_error())?;

        let exported = self
            .transport
            .d1_export(&db_name, &D1ExportOptions::default())
            .await
            .map_err(|_| result_unknown_error())?;
        let post_restore_sql = normalize_sql_bytes(exported.sql);
        let result_version = intent.result_session_version;
        let previous_version = intent.previous_session_version;
        let intent_id = intent.id.clone();
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            persist_sql_snapshot(
                &storage,
                &paths,
                &catalog,
                result_version,
                &post_restore_sql,
            )
            .map_err(|_| result_unknown_error())?;
            D1SnapshotRepository::new(storage.db())
                .complete_restore(instance_id, resource_id, &intent_id)
                .map_err(|_| result_unknown_error())?;
            prune_snapshot_history(&storage, &paths, &catalog, [Some(previous_version), None])
                .map_err(|_| result_unknown_error())
        })
        .await
        .map_err(|_| result_unknown_error())??;

        self.storage
            .crypto()
            .seal_d1_bookmark(instance_id, resource_id, result_version)
    }

    async fn checkpoint_completed_history_preserving(
        &self,
        catalog: &D1DatabaseRecord,
        protected_session_version: Option<u64>,
    ) -> Result<D1SnapshotRecord, PlatformError> {
        let instance_id = catalog.resource.instance_id;
        let resource_id = catalog.resource.id;
        let db_name = d1_admin_database_name(instance_id, resource_id);
        let exported = self
            .transport
            .d1_export(&db_name, &D1ExportOptions::default())
            .await?;
        let sql_bytes = normalize_sql_bytes(exported.sql);
        let sha256: [u8; 32] = Sha256::digest(&sql_bytes).into();
        let size = u64::try_from(sql_bytes.len()).map_err(|_| history_invariant())?;

        let storage = self.storage.clone();
        let catalog = catalog.clone();
        tokio::task::spawn_blocking(move || {
            let paths = D1Paths::open(storage.data_dir().root())?;
            prune_expired_transfer_history(&storage, &paths, &catalog)?;
            let repository = D1SnapshotRepository::new(storage.db());
            let latest = repository.latest_snapshot(instance_id, resource_id)?;
            if let Some(ref existing) = latest
                && existing.sha256 == sha256
                && existing.size_bytes == size
                && verify_snapshot_file_hash(&paths, instance_id, existing).is_ok()
            {
                prune_snapshot_history(
                    &storage,
                    &paths,
                    &catalog,
                    [protected_session_version, None],
                )?;
                return Ok(existing.clone());
            }
            let next_version = latest
                .as_ref()
                .map_or(1, |record| record.session_version.saturating_add(1));
            repository.ensure_completed_snapshot_capacity(
                instance_id,
                resource_id,
                D1_COMPLETED_HISTORY_POINTS,
                [protected_session_version, None],
            )?;
            ensure_d1_storage_headroom(&storage)?;
            let record =
                persist_sql_snapshot(&storage, &paths, &catalog, next_version, &sql_bytes)?;
            prune_snapshot_history(
                &storage,
                &paths,
                &catalog,
                [protected_session_version, None],
            )?;
            Ok(record)
        })
        .await
        .map_err(|_| protocol_error())?
    }
}

fn normalize_sql_bytes(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.is_empty() {
        EMPTY_SQL_SNAPSHOT.to_vec()
    } else {
        bytes
    }
}

fn persist_sql_snapshot(
    storage: &PlatformStorage,
    paths: &D1Paths,
    catalog: &D1DatabaseRecord,
    version: u64,
    sql_bytes: &[u8],
) -> Result<D1SnapshotRecord, PlatformError> {
    let instance_id = catalog.resource.instance_id;
    let resource_id = catalog.resource.id;
    let key = D1Paths::snapshot_key(instance_id, resource_id, version);
    let destination = paths.resolve_snapshot_key(&key, instance_id, resource_id, version)?;
    if !destination.exists() {
        let staging = paths.snapshot_staging_path(instance_id, resource_id, version)?;
        let write_result: Result<(), PlatformError> = (|| {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&staging)
                .map_err(|_| history_invariant())?;
            file.write_all(sql_bytes).map_err(|_| history_invariant())?;
            file.sync_all().map_err(|_| history_invariant())?;
            drop(file);
            paths.publish_snapshot(&staging, instance_id, resource_id, version)?;
            Ok(())
        })();
        if write_result.is_err() && staging.exists() {
            let _ = std::fs::remove_file(&staging);
        }
        write_result?;
    }
    let (sha256, size) = file_digest_and_size(&destination)?;
    let repository = D1SnapshotRepository::new(storage.db());
    let min_time = repository
        .latest_snapshot(instance_id, resource_id)?
        .map_or(0, |latest| latest.created_at_ms);
    let now_ms = checked_wall_now_ms().max(min_time);
    repository.record_completed_snapshot(
        instance_id,
        resource_id,
        version,
        &key,
        &sha256,
        size,
        now_ms,
    )
}

fn read_snapshot_as_sql(
    paths: &D1Paths,
    instance_id: InstanceId,
    record: &D1SnapshotRecord,
) -> Result<Vec<u8>, PlatformError> {
    let path = verify_snapshot_file_hash(paths, instance_id, record)?;
    let bytes = std::fs::read(&path).map_err(|_| history_invariant())?;
    if bytes.starts_with(SQLITE_HEADER_MAGIC) {
        return D1Engine::export_sqlite_to_sql(
            &path,
            &D1ExportOptions::default(),
            D1_MAX_TRANSFER_SQL_BYTES,
        );
    }
    let _ = std::str::from_utf8(&bytes).map_err(|_| history_invariant())?;
    Ok(bytes)
}

fn verify_snapshot_file_hash(
    paths: &D1Paths,
    instance_id: InstanceId,
    record: &D1SnapshotRecord,
) -> Result<std::path::PathBuf, PlatformError> {
    let path = paths.resolve_snapshot_key(
        &record.snapshot_key,
        instance_id,
        record.resource_id,
        record.session_version,
    )?;
    let (sha256, size) = file_digest_and_size(&path)?;
    if sha256 != record.sha256 || size != record.size_bytes {
        return Err(history_invariant());
    }
    Ok(path)
}

fn file_digest_and_size(path: &Path) -> Result<([u8; 32], u64), PlatformError> {
    if !path.is_file() {
        return Err(history_invariant());
    }
    let mut file = std::fs::File::open(path).map_err(|_| history_invariant())?;
    let size = file.metadata().map_err(|_| history_invariant())?.len();
    if size == 0 {
        return Err(history_invariant());
    }
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|_| history_invariant())?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok((digest.finalize().into(), size))
}

fn prune_snapshot_history(
    storage: &PlatformStorage,
    paths: &D1Paths,
    catalog: &D1DatabaseRecord,
    protected_session_versions: [Option<u64>; 2],
) -> Result<(), PlatformError> {
    let instance_id = catalog.resource.instance_id;
    let resource = catalog.resource.id;
    let removed = D1SnapshotRepository::new(storage.db()).prune_completed_snapshots(
        instance_id,
        resource,
        D1_COMPLETED_HISTORY_POINTS,
        protected_session_versions,
    )?;
    for snapshot in removed {
        let _ = paths.remove_pruned_snapshot(
            &snapshot.snapshot_key,
            instance_id,
            resource,
            snapshot.session_version,
        );
    }
    Ok(())
}

fn prune_expired_transfer_history(
    storage: &PlatformStorage,
    paths: &D1Paths,
    catalog: &D1DatabaseRecord,
) -> Result<(), PlatformError> {
    let instance_id = catalog.resource.instance_id;
    let resource = catalog.resource.id;
    let now_ms = checked_wall_now_ms();
    let repository = D1SnapshotRepository::new(storage.db());
    if let Some(active) = repository.active_transfer(instance_id, resource)?
        && active.state != D1TransferState::Ingesting
        && active.token_expires_at_ms <= now_ms
    {
        repository.expire_transfer(instance_id, &active.id, now_ms)?;
    }
    let removed = repository.prune_expired_terminal_transfers(instance_id, resource, now_ms)?;
    for transfer in removed {
        if let Some(key) = transfer.file_key {
            let _ = paths.remove_pruned_transfer(
                &key,
                instance_id,
                resource,
                &transfer.id,
                &transfer.filename,
            );
        }
    }
    Ok(())
}

fn transfer_token(
    storage: &PlatformStorage,
    instance_id: InstanceId,
    resource_id: ResourceId,
    session_id: &str,
    action: D1TransferAction,
) -> String {
    let canonical = format!(
        "d1-transfer-capability-v1\0{instance_id}\0{resource_id}\0{session_id}\0{}",
        action.as_str()
    );
    hex::encode(storage.crypto().fingerprint_request(canonical.as_bytes()))
}

fn transfer_token_fingerprint(storage: &PlatformStorage, token: &str) -> [u8; 32] {
    let mut canonical = b"d1-transfer-presented-token-v1\0".to_vec();
    canonical.extend_from_slice(token.as_bytes());
    storage.crypto().fingerprint_request(&canonical)
}

fn verify_import_bytes(transfer: &D1TransferRecord, bytes: &[u8]) -> Result<(), PlatformError> {
    let md5: [u8; 16] = Md5::digest(bytes).into();
    verify_export_bytes(transfer, bytes)?;
    if transfer.etag_md5 != Some(md5) {
        return Err(transfer_integrity_error());
    }
    Ok(())
}

fn verify_export_bytes(transfer: &D1TransferRecord, bytes: &[u8]) -> Result<(), PlatformError> {
    let size = u64::try_from(bytes.len()).map_err(|_| transfer_integrity_error())?;
    let sha256: [u8; 32] = Sha256::digest(bytes).into();
    if transfer.size_bytes != Some(size) || transfer.sha256 != Some(sha256) {
        return Err(transfer_integrity_error());
    }
    Ok(())
}

fn history_invariant() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceInvariantViolation,
        "D1 completed history does not match the live database",
    )
}

fn result_unknown_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1ResultUnknown,
        "D1 restore publication result is unknown",
    )
}

fn limit_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1LimitError,
        "D1 transfer body exceeded its fixed limit",
    )
}

fn transfer_integrity_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::ArtifactIntegrityError,
        "D1 transfer body failed integrity verification",
    )
}

fn idempotency_conflict() -> PlatformError {
    PlatformError::new(
        ErrorCode::IdempotencyConflict,
        "D1 transfer replay conflicts with terminal authority",
    )
}
