//! Immutable prepared-snapshot authority and retained object references.

use super::*;

/// Immutable ciphertext object published only after successful Python preparation.
#[derive(Clone, Eq, PartialEq)]
pub struct PythonPreparedArtifactRecord {
    /// Version whose module/env inputs were prepared.
    pub version_id: VersionId,
    /// Domain-separated identity digest derived by the Workers owner.
    pub prepared_identity_sha256: [u8; 32],
    /// Canonical identity metadata; contains digests and IDs, never snapshot bytes.
    pub identity_json: Vec<u8>,
    /// Verified ciphertext object digest from the immutable artifact store.
    pub artifact_sha256: [u8; 32],
    /// Exact ciphertext object size, including its bounded envelope.
    pub artifact_size: u64,
    /// Time the object reference was committed.
    pub created_at_ms: i64,
}

impl std::fmt::Debug for PythonPreparedArtifactRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PythonPreparedArtifactRecord")
            .field("version_id", &self.version_id)
            .field("artifact_sha256", &hex::encode(self.artifact_sha256))
            .field("artifact_size", &self.artifact_size)
            .finish_non_exhaustive()
    }
}

/// Immutable legacy digest retained when converting a pre-decoupled version to schema 4.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyVersionDigestRecord {
    /// Converted Version identifier.
    pub version_id: VersionId,
    /// Original Loader schema version (`1`, `2`, or `3`).
    pub source_loader_schema_version: u32,
    /// Original `worker_code_sha256` verified under the source format.
    pub source_worker_code_sha256: [u8; 32],
    /// Unix millisecond timestamp when conversion was recorded.
    pub converted_at_ms: i64,
}

impl WorkerRepository<'_> {
    /// Commit an already verified encrypted snapshot for a validating Python Version.
    ///
    /// The caller holds its `ArtifactStore` upload/GC reservation across this transaction.
    /// Existing records must be reused by recovery; this operation never overwrites one.
    pub fn publish_python_prepared(
        &self,
        instance: InstanceId,
        worker: WorkerId,
        artifact: &PythonPreparedArtifactRecord,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_live_worker(tx, instance, worker)?;
            let owned: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_versions
                     WHERE id=?1 AND worker_id=?2 AND state='validating'
                       AND content_kind='worker' AND substr(main_module,-3)='.py')",
                    params![artifact.version_id, worker],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if !owned {
                return Err(invariant());
            }
            tx.execute(
                "INSERT INTO version_python_prepared
                 (version_id, prepared_identity_sha256, identity_json,
                  artifact_sha256, artifact_size, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    artifact.version_id,
                    artifact.prepared_identity_sha256.as_slice(),
                    artifact.identity_json,
                    artifact.artifact_sha256.as_slice(),
                    i64::try_from(artifact.artifact_size).map_err(|_| invariant())?,
                    artifact.created_at_ms,
                ],
            )
            .map_err(|_| invariant())?;
            Ok(())
        })
    }

    /// Replace a stale Python prepared artifact during an offline runtime-pin rebuild.
    ///
    /// Enforced by SQLite trigger to require a new `prepared_identity_sha256` while
    /// keeping `version_id`, `instanceId`, `workerId`, and `workerCodeSha256` unchanged.
    pub fn replace_python_prepared(
        &self,
        instance: InstanceId,
        worker: WorkerId,
        artifact: &PythonPreparedArtifactRecord,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_live_worker(tx, instance, worker)?;
            let updated = tx
                .execute(
                    "UPDATE version_python_prepared
                     SET prepared_identity_sha256=?2,
                         identity_json=?3,
                         artifact_sha256=?4,
                         artifact_size=?5,
                         created_at_ms=?6
                     WHERE version_id=?1",
                    params![
                        artifact.version_id,
                        artifact.prepared_identity_sha256.as_slice(),
                        artifact.identity_json,
                        artifact.artifact_sha256.as_slice(),
                        i64::try_from(artifact.artifact_size).map_err(|_| invariant())?,
                        artifact.created_at_ms,
                    ],
                )
                .map_err(|_| invariant())?;
            if updated != 1 {
                return Err(invariant());
            }
            Ok(())
        })
    }

    /// Persist the verified original legacy digest for a converted version.
    pub fn record_legacy_digest(
        &self,
        record: &LegacyVersionDigestRecord,
    ) -> Result<(), PlatformError> {
        if !(1..=3).contains(&record.source_loader_schema_version) || record.converted_at_ms < 0 {
            return Err(invariant());
        }
        self.db.with_immediate(|tx| {
            tx.execute(
                "INSERT INTO version_legacy_digests
                 (version_id, source_loader_schema_version, source_worker_code_sha256, converted_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    record.version_id,
                    i64::from(record.source_loader_schema_version),
                    record.source_worker_code_sha256.as_slice(),
                    record.converted_at_ms,
                ],
            )
            .map_err(|_| invariant())?;
            Ok(())
        })
    }

    /// Read the preserved legacy digest for a converted version, if present.
    pub fn legacy_digest(
        &self,
        version: VersionId,
    ) -> Result<Option<LegacyVersionDigestRecord>, PlatformError> {
        self.db.with_read(|connection| {
            connection
                .query_row(
                    "SELECT source_loader_schema_version, source_worker_code_sha256, converted_at_ms
                     FROM version_legacy_digests WHERE version_id=?1",
                    [version],
                    |row| {
                        let schema: i64 = row.get(0)?;
                        let digest: Vec<u8> = row.get(1)?;
                        let converted_at_ms: i64 = row.get(2)?;
                        Ok(LegacyVersionDigestRecord {
                            version_id: version,
                            source_loader_schema_version: u32::try_from(schema)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                            source_worker_code_sha256: digest
                                .try_into()
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                            converted_at_ms,
                        })
                    },
                )
                .optional()
                .map_err(|_| invariant())
        })
    }
}

pub(super) fn read_python_prepared_conn(
    connection: &rusqlite::Connection,
    version: VersionId,
) -> Result<Option<PythonPreparedArtifactRecord>, PlatformError> {
    connection
        .query_row(
            "SELECT prepared_identity_sha256, identity_json, artifact_sha256,
                    artifact_size, created_at_ms
             FROM version_python_prepared WHERE version_id=?1",
            [version],
            |row| {
                let identity: Vec<u8> = row.get(0)?;
                let digest: Vec<u8> = row.get(2)?;
                let size: i64 = row.get(3)?;
                Ok(PythonPreparedArtifactRecord {
                    version_id: version,
                    prepared_identity_sha256: identity
                        .try_into()
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    identity_json: row.get(1)?,
                    artifact_sha256: digest
                        .try_into()
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    artifact_size: u64::try_from(size)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    created_at_ms: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|_| invariant())
}
