//! Immutable version asset metadata and object-reference authority.

use crate::control_db::ControlDb;
use open_compute_core::{ErrorCode, PlatformError, VersionId};
use rusqlite::{OptionalExtension, Transaction, params};

mod wrangler_uploads;
pub use wrangler_uploads::{
    AssetUploadEntry, AssetUploadRepository, AssetUploadSession, NewAssetUploadEntry,
};

/// One version's canonical static-asset authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionAssetsRecord {
    /// Owning immutable version.
    pub version_id: VersionId,
    /// Canonical manifest digest.
    pub manifest_sha256: [u8; 32],
    /// Canonical manifest byte length.
    pub manifest_size: u64,
    /// Canonical manifest schema.
    pub manifest_schema_version: u32,
    /// Canonical manifest JSON bytes.
    pub manifest_json: Vec<u8>,
    /// Canonical routing JSON bytes.
    pub routing_config_json: Vec<u8>,
    /// Optional tenant environment binding name.
    pub binding_name: Option<String>,
    /// Logical manifest entry count.
    pub logical_file_count: u32,
    /// Logical bytes before physical deduplication.
    pub logical_total_bytes: u64,
    /// Authority creation timestamp.
    pub created_at_ms: i64,
}

/// New static-asset metadata committed with a staging version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewVersionAssets {
    /// Canonical manifest digest.
    pub manifest_sha256: [u8; 32],
    /// Canonical manifest bytes.
    pub manifest_json: Vec<u8>,
    /// Canonical route configuration.
    pub routing_config_json: Vec<u8>,
    /// Optional tenant environment binding.
    pub binding_name: Option<String>,
    /// Logical manifest entry count.
    pub logical_file_count: u32,
    /// Logical bytes before deduplication.
    pub logical_total_bytes: u64,
}

/// Type of an immutable content-addressed version object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VersionObjectKind {
    /// Canonical Worker bundle.
    Bundle,
    /// Canonical static-asset manifest.
    AssetManifest,
    /// Original static file bytes.
    AssetBlob,
}

impl VersionObjectKind {
    /// Stable current-schema token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bundle => "bundle",
            Self::AssetManifest => "asset_manifest",
            Self::AssetBlob => "asset_blob",
        }
    }
}

/// One object reference inserted atomically with its version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewVersionObjectRef {
    /// Semantic object kind.
    pub kind: VersionObjectKind,
    /// Raw SHA-256 digest.
    pub sha256: [u8; 32],
    /// Exact object length.
    pub size: u64,
}

/// Read-only repository for version asset authority.
#[derive(Clone, Copy, Debug)]
pub struct VersionAssetsRepository<'a> {
    db: &'a ControlDb,
}

impl<'a> VersionAssetsRepository<'a> {
    /// Bind the repository to the current control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Read one version's asset metadata, if it declares assets.
    pub fn get(&self, version_id: VersionId) -> Result<Option<VersionAssetsRecord>, PlatformError> {
        self.db.with_read(|conn| read_assets_conn(conn, version_id))
    }

    /// List immutable asset blob digests retained by one version.
    pub fn list_asset_blobs(
        &self,
        version_id: VersionId,
    ) -> Result<Vec<([u8; 32], u64)>, PlatformError> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT sha256, size FROM version_object_refs
                     WHERE version_id = ?1 AND object_kind = 'asset_blob'
                     ORDER BY sha256",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([version_id], |row| {
                    let digest: Vec<u8> = row.get(0)?;
                    let size: i64 = row.get(1)?;
                    Ok((digest, size))
                })
                .map_err(|_| db_error())?;
            let mut out = Vec::new();
            for row in rows {
                let (digest, size) = row.map_err(|_| db_error())?;
                out.push((
                    digest.try_into().map_err(|_| invariant())?,
                    u64::try_from(size).map_err(|_| db_error())?,
                ));
            }
            Ok(out)
        })
    }
}

pub(crate) fn insert_version_assets(
    tx: &Transaction<'_>,
    version_id: VersionId,
    assets: &NewVersionAssets,
    object_refs: &[NewVersionObjectRef],
    now_ms: i64,
) -> Result<(), PlatformError> {
    let manifest_size = i64::try_from(assets.manifest_json.len()).map_err(|_| invariant())?;
    tx.execute(
        "INSERT INTO version_assets
         (version_id, manifest_sha256, manifest_size, manifest_schema_version,
          manifest_json, routing_config_json, binding_name, logical_file_count,
          logical_total_bytes, created_at_ms)
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            version_id,
            assets.manifest_sha256.as_slice(),
            manifest_size,
            assets.manifest_json,
            assets.routing_config_json,
            assets.binding_name,
            i64::from(assets.logical_file_count),
            i64::try_from(assets.logical_total_bytes).map_err(|_| invariant())?,
            now_ms,
        ],
    )
    .map_err(|_| db_error())?;
    for object in object_refs {
        tx.execute(
            "INSERT INTO version_object_refs
             (version_id, object_kind, sha256, size, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                version_id,
                object.kind.as_str(),
                object.sha256.as_slice(),
                i64::try_from(object.size).map_err(|_| invariant())?,
                now_ms,
            ],
        )
        .map_err(|_| db_error())?;
    }
    Ok(())
}

pub(crate) fn insert_bundle_object_ref(
    tx: &Transaction<'_>,
    version_id: VersionId,
    sha256: &[u8; 32],
    size: u64,
    now_ms: i64,
) -> Result<(), PlatformError> {
    tx.execute(
        "INSERT INTO version_object_refs
         (version_id, object_kind, sha256, size, created_at_ms)
         VALUES (?1, 'bundle', ?2, ?3, ?4)",
        params![
            version_id,
            sha256.as_slice(),
            i64::try_from(size).map_err(|_| invariant())?,
            now_ms,
        ],
    )
    .map_err(|_| db_error())?;
    Ok(())
}

pub(crate) fn delete_version_assets(
    tx: &Transaction<'_>,
    version_id: VersionId,
) -> Result<(), PlatformError> {
    tx.execute(
        "DELETE FROM version_object_refs WHERE version_id = ?1",
        [version_id],
    )
    .map_err(|_| db_error())?;
    tx.execute(
        "DELETE FROM version_assets WHERE version_id = ?1",
        [version_id],
    )
    .map_err(|_| db_error())?;
    Ok(())
}

pub(crate) fn read_assets_conn(
    conn: &rusqlite::Connection,
    version_id: VersionId,
) -> Result<Option<VersionAssetsRecord>, PlatformError> {
    conn.query_row(
        "SELECT version_id, manifest_sha256, manifest_size, manifest_schema_version,
                manifest_json, routing_config_json, binding_name, logical_file_count,
                logical_total_bytes, created_at_ms
         FROM version_assets WHERE version_id = ?1",
        [version_id],
        |row| {
            let digest: Vec<u8> = row.get(1)?;
            let manifest_size: i64 = row.get(2)?;
            let schema: i64 = row.get(3)?;
            let file_count: i64 = row.get(7)?;
            let total_bytes: i64 = row.get(8)?;
            Ok(VersionAssetsRecord {
                version_id: row.get(0)?,
                manifest_sha256: digest
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                manifest_size: manifest_size
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                manifest_schema_version: schema
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                manifest_json: row.get(4)?,
                routing_config_json: row.get(5)?,
                binding_name: row.get(6)?,
                logical_file_count: file_count
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                logical_total_bytes: total_bytes
                    .try_into()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                created_at_ms: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(|_| db_error())
}

fn invariant() -> PlatformError {
    PlatformError::new(
        ErrorCode::VersionInvariantViolation,
        "version asset authority is inconsistent",
    )
}

fn db_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::Internal,
        "version asset database operation failed",
    )
}
