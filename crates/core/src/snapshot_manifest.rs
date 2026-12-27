//! Authenticated P1 platform snapshot manifest contract.

use crate::{
    ErrorCode, InstanceId, ObjectStorageKind, PlatformError, PlatformReleaseIdentityV1, ResourceId,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::str::FromStr as _;

/// Role of one local-authority file stored in a full platform snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFileRole {
    /// `control.sqlite` online backup.
    ControlSqlite,
    /// Legacy `scheduler.sqlite` backup, imported into control at startup.
    SchedulerSqlite,
    /// One Workers KV namespace database.
    KvSqlite,
    /// One Workers D1 database.
    D1Sqlite,
    /// One Vectorize index database.
    VectorizeSqlite,
    /// One AI Search instance database.
    AiSearchSqlite,
    /// One opaque regular file from the stopped workerd Durable Object tree.
    DurableObjectFile,
    /// One regular file from an authoritative bare Artifacts Git repository.
    ArtifactGitFile,
}

/// One immutable backend object referenced, but not duplicated, by a snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotImmutableReferenceV1 {
    /// Stable reference role.
    pub role: String,
    /// SHA-256 of the referenced bytes.
    pub sha256: String,
    /// Canonical system-prefix object key.
    pub object_key: String,
    /// Exact object size.
    pub size: u64,
}

/// One local file copied into a snapshot-owned object.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFileV1 {
    /// Local authority role.
    pub role: SnapshotFileRole,
    /// Stable control/resource identity used for cross-checks.
    pub logical_id: String,
    /// Canonical data-dir-relative installation path.
    pub restore_path: String,
    /// Canonical snapshot-owned object key.
    pub object_key: String,
    /// Exact byte count.
    pub size: u64,
    /// Lowercase SHA-256 of the object bytes.
    pub sha256: String,
    /// Restrictive owner permission bits.
    pub mode: u32,
}

/// Aggregate manifest counts used for bounded preflight.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotTotalsV1 {
    /// Number of snapshot-owned file objects.
    pub files: u32,
    /// Sum of snapshot-owned file bytes.
    pub bytes: u64,
}

/// Committed full-platform snapshot identity and object inventory.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformSnapshotManifestV1 {
    /// Manifest schema version.
    pub schema_version: u32,
    /// Canonical `UUIDv7` snapshot identity.
    pub snapshot_id: String,
    /// Stable platform identity.
    pub instance_id: String,
    /// Bounded operator label that never participates in object keys.
    pub label: String,
    /// Audit timestamp in Unix milliseconds.
    pub created_at_ms: i64,
    /// Exact source executable and public-format identity.
    pub source_release: PlatformReleaseIdentityV1,
    /// Non-secret fingerprint of the required master key.
    pub master_key_fingerprint: String,
    /// Selected object backend kind.
    pub object_backend_kind: ObjectStorageKind,
    /// SHA-256 fingerprint of the selected object authority descriptor.
    pub object_authority_fingerprint: String,
    /// SHA-256 fingerprint of the configured R2 prefix policy.
    pub r2_prefix_fingerprint: String,
    /// SHA-256 of the redacted storage/product/hardening policy required for restore.
    pub config_policy_sha256: String,
    /// Explicit local performance or in-flight state excluded from this authority snapshot.
    pub excluded_local_state: Vec<String>,
    /// External immutable objects that must remain pinned.
    pub immutable_references: Vec<SnapshotImmutableReferenceV1>,
    /// Local authority objects owned by this snapshot.
    pub files: Vec<SnapshotFileV1>,
    /// Checked aggregate counts.
    pub totals: SnapshotTotalsV1,
    /// Lowercase HMAC-SHA-256 of the canonical unsigned JSON.
    pub manifest_mac: String,
}

#[derive(Serialize)]
struct UnsignedManifest<'a> {
    schema_version: u32,
    snapshot_id: &'a str,
    instance_id: &'a str,
    label: &'a str,
    created_at_ms: i64,
    source_release: &'a PlatformReleaseIdentityV1,
    master_key_fingerprint: &'a str,
    object_backend_kind: ObjectStorageKind,
    object_authority_fingerprint: &'a str,
    r2_prefix_fingerprint: &'a str,
    config_policy_sha256: &'a str,
    excluded_local_state: &'a [String],
    immutable_references: &'a [SnapshotImmutableReferenceV1],
    files: &'a [SnapshotFileV1],
    totals: SnapshotTotalsV1,
}

impl PlatformSnapshotManifestV1 {
    /// Canonical JSON bytes authenticated by `manifest_mac`.
    pub fn canonical_unsigned_bytes(&self) -> Result<Vec<u8>, PlatformError> {
        serde_json::to_vec(&UnsignedManifest {
            schema_version: self.schema_version,
            snapshot_id: &self.snapshot_id,
            instance_id: &self.instance_id,
            label: &self.label,
            created_at_ms: self.created_at_ms,
            source_release: &self.source_release,
            master_key_fingerprint: &self.master_key_fingerprint,
            object_backend_kind: self.object_backend_kind,
            object_authority_fingerprint: &self.object_authority_fingerprint,
            r2_prefix_fingerprint: &self.r2_prefix_fingerprint,
            config_policy_sha256: &self.config_policy_sha256,
            excluded_local_state: &self.excluded_local_state,
            immutable_references: &self.immutable_references,
            files: &self.files,
            totals: self.totals,
        })
        .map_err(|_| snapshot_invalid())
    }

    /// Validate format, canonical paths, hashes, uniqueness, and configured hard caps.
    pub fn validate(
        &self,
        max_files: u32,
        max_file_bytes: u64,
        max_total_bytes: u64,
    ) -> Result<(), PlatformError> {
        if self.schema_version != 1
            || !canonical_uuid_v7(&self.snapshot_id)
            || InstanceId::from_str(&self.instance_id).is_err()
            || self.label.is_empty()
            || self.label.len() > 128
            || self.label.bytes().any(|byte| byte.is_ascii_control())
            || self.created_at_ms <= 0
            || !self.source_release.validate()
            || !is_sha256(&self.master_key_fingerprint)
            || !is_sha256(&self.object_authority_fingerprint)
            || !is_sha256(&self.r2_prefix_fingerprint)
            || !is_sha256(&self.config_policy_sha256)
            || self.excluded_local_state
                != [
                    "ann_cache",
                    "images_sessions",
                    "objects",
                    "response_cache",
                    "runtime_cache",
                    "vector_search_cache",
                ]
            || !is_sha256(&self.manifest_mac)
            || self.files.is_empty()
            || self.files.len() > max_files as usize
            || self.immutable_references.len() > max_files as usize
        {
            return Err(snapshot_invalid());
        }
        let mut paths = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut control_files = 0_u8;
        let mut scheduler_files = 0_u8;
        let mut total = 0_u64;
        for file in &self.files {
            if file.logical_id.is_empty()
                || file.logical_id.len() > 128
                || !valid_restore_path(&file.restore_path)
                || !valid_object_key(&file.object_key)
                || !is_sha256(&file.sha256)
                || file.size > max_file_bytes
                || !matches!(file.mode, 0o600 | 0o700)
                || !valid_file_role(file, &self.instance_id)
                || !paths.insert(&file.restore_path)
                || !keys.insert(&file.object_key)
            {
                return Err(snapshot_invalid());
            }
            match file.role {
                SnapshotFileRole::ControlSqlite => control_files = control_files.saturating_add(1),
                SnapshotFileRole::SchedulerSqlite => {
                    scheduler_files = scheduler_files.saturating_add(1);
                }
                SnapshotFileRole::KvSqlite
                | SnapshotFileRole::D1Sqlite
                | SnapshotFileRole::VectorizeSqlite
                | SnapshotFileRole::AiSearchSqlite
                | SnapshotFileRole::DurableObjectFile
                | SnapshotFileRole::ArtifactGitFile => {}
            }
            total = total.checked_add(file.size).ok_or_else(snapshot_invalid)?;
            if total > max_total_bytes {
                return Err(snapshot_invalid());
            }
        }
        if control_files != 1
            || scheduler_files > 1
            || self.totals.files != self.files.len() as u32
            || self.totals.bytes != total
        {
            return Err(snapshot_invalid());
        }
        let mut reference_keys = BTreeSet::new();
        for reference in &self.immutable_references {
            if reference.role.is_empty()
                || !matches!(
                    reference.role.as_str(),
                    "version_artifact"
                        | "kv_backup"
                        | "d1_backup"
                        | "r2_bucket_marker"
                        | "ai_search_object"
                )
                || !valid_object_key(&reference.object_key)
                || !is_sha256(&reference.sha256)
                || reference.size > max_file_bytes
                || !reference_keys.insert(&reference.object_key)
            {
                return Err(snapshot_invalid());
            }
        }
        Ok(())
    }
}

fn valid_file_role(file: &SnapshotFileV1, instance_id: &str) -> bool {
    let segments = file.restore_path.split('/').collect::<Vec<_>>();
    match file.role {
        SnapshotFileRole::ControlSqlite => {
            file.logical_id == "control" && segments == ["control.sqlite"]
        }
        SnapshotFileRole::SchedulerSqlite => {
            file.logical_id == "scheduler" && segments == ["scheduler.sqlite"]
        }
        SnapshotFileRole::KvSqlite
        | SnapshotFileRole::D1Sqlite
        | SnapshotFileRole::VectorizeSqlite
        | SnapshotFileRole::AiSearchSqlite => {
            let product = match file.role {
                SnapshotFileRole::KvSqlite => "kv",
                SnapshotFileRole::D1Sqlite => "d1",
                SnapshotFileRole::VectorizeSqlite => "vectorize",
                SnapshotFileRole::AiSearchSqlite => "ai-search",
                _ => return false,
            };
            segments.len() == 4
                && segments[0] == product
                && InstanceId::from_str(segments[1]).is_ok()
                && ResourceId::from_str(segments[2]).is_ok()
                && segments[2] == file.logical_id
                && segments[3] == "data.sqlite"
        }
        SnapshotFileRole::DurableObjectFile => {
            if segments.len() >= 2 && segments[0] == "do" {
                file.logical_id == instance_id
            } else if segments.len() == 4
                && segments[0] == "kv"
                && segments[1] == "workerd-do"
                && segments[2] == "open-compute-kv-v1"
            {
                if segments[3] == "metadata.sqlite" {
                    file.logical_id == instance_id
                } else {
                    segments[3].strip_suffix(".sqlite").is_some_and(is_sha256)
                        && ResourceId::from_str(&file.logical_id).is_ok()
                }
            } else if segments.len() == 5
                && segments[0] == "kv"
                && segments[1] == "workerd-blobs"
                && is_sha256(segments[2])
                && segments[3] == "b"
                && is_sha256(segments[4])
            {
                ResourceId::from_str(&file.logical_id).is_ok()
            } else if segments.len() == 4
                && segments[0] == "d1"
                && segments[1] == "workerd-do"
                && segments[2] == "open-compute-d1-v1"
            {
                if segments[3] == "metadata.sqlite" {
                    file.logical_id == instance_id
                } else {
                    segments[3].strip_suffix(".sqlite").is_some_and(is_sha256)
                        && ResourceId::from_str(&file.logical_id).is_ok()
                }
            } else if segments.len() == 5
                && segments[0] == "d1"
                && InstanceId::from_str(segments[1]).is_ok()
                && ResourceId::from_str(segments[2]).is_ok()
                && segments[2] == file.logical_id
                && segments[3] == "history"
            {
                segments[4].strip_suffix(".sqlite").is_some_and(|v| {
                    !v.is_empty() && !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())
                })
            } else {
                false
            }
        }
        SnapshotFileRole::ArtifactGitFile => {
            segments.len() >= 4
                && segments[0] == "artifacts"
                && segments[1] == "git"
                && segments[2] == format!("{}.git", file.logical_id)
                && crate::ArtifactRepoId::from_str(&file.logical_id).is_ok()
        }
    }
}

fn valid_object_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && !value.starts_with('/')
        && !value.bytes().any(|byte| byte.is_ascii_control())
        && !value
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
}

/// Validate a data-dir-relative allowlisted restore path without filesystem access.
#[must_use]
pub fn valid_restore_path(value: &str) -> bool {
    if value.is_empty()
        || value.contains('\0')
        || value.contains('\\')
        || value
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
    {
        return false;
    }
    let path = Path::new(value);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return false;
    }
    matches!(
        path.components().next(),
        Some(Component::Normal(root))
            if root == "control.sqlite"
                || root == "scheduler.sqlite"
                || root == "kv"
                || root == "d1"
                || root == "vectorize"
                || root == "ai-search"
                || root == "artifacts"
                || root == "do"
    )
}

fn canonical_uuid_v7(value: &str) -> bool {
    uuid::Uuid::parse_str(value)
        .ok()
        .is_some_and(|id| id.get_version_num() == 7 && id.hyphenated().to_string() == value)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn snapshot_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::SnapshotInvalid,
        "platform snapshot manifest is invalid",
    )
}

#[cfg(test)]
#[path = "snapshot_manifest_tests.rs"]
mod tests;
