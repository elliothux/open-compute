//! Persistent upgrade operation state and recovery points for same-host cutover.

use crate::instance_registry::ServiceScope;
use open_compute_core::{ErrorCode, PlatformError};
use open_compute_storage::upgrade_migrate::CopyMigrationVerification;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Schema version for persisted upgrade operation state records.
pub const UPGRADE_OPERATION_SCHEMA_VERSION: u32 = 1;
const OPERATIONS_DIR: &str = "upgrade-operations";

/// Durable phase of one same-host copy-based upgrade operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeOperationPhase {
    /// All instances are staged and verified in isolation; live roots are untouched.
    Prepared,
    /// Running daemon is being stopped and source roots are being re-checked under lock.
    Quiescing,
    /// Live data directories are being swapped with staged target directories.
    Switching,
    /// Swapped target directories are being verified before opening writes and schedules.
    VerifyingTarget,
    /// Target has been started and may have accepted new writes; silent rollback is forbidden.
    OpenedWrites,
    /// Cutover succeeded; old roots remain retained on disk until operator confirms removal.
    Completed,
    /// Recovery is restoring source roots and/or binary/receipt backups.
    RollingBack,
    /// Pre-write rollback completed cleanly; original source roots are restored.
    RolledBack,
    /// Operation failed before or during cutover; inspect and run `ocd upgrade recover`.
    Failed,
}

impl UpgradeOperationPhase {
    /// Stable lowercase token for text diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Quiescing => "quiescing",
            Self::Switching => "switching",
            Self::VerifyingTarget => "verifying_target",
            Self::OpenedWrites => "opened_writes",
            Self::Completed => "completed",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

/// Exact per-instance identity, staging path, and recovery point for one operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeInstanceOperation {
    /// Persisted instance identity.
    pub instance_id: String,
    /// Canonical instance configuration path.
    pub config_path: PathBuf,
    /// Original live instance data root.
    pub source_data_dir: PathBuf,
    /// Isolated staging root prepared for cutover.
    pub staged_data_dir: PathBuf,
    /// Sibling path where the original root is retained during and after cutover.
    pub retained_old_data_dir: PathBuf,
    /// Source manifest fingerprint recorded when staging completed.
    pub source_manifest_fingerprint: String,
    /// Target manifest fingerprint verified on the staged root.
    pub target_manifest_fingerprint: String,
    /// Original autostart flag from `ocd.toml`.
    pub was_autostart: bool,
    /// Whether this instance's live root was swapped to the staged target.
    pub switched: bool,
    /// Parity verification summary produced during preparation.
    pub verification: CopyMigrationVerification,
}

/// Persistent non-secret upgrade operation state record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeOperationRecord {
    /// Schema version (1).
    pub schema_version: u32,
    /// Unique `UUIDv7` operation identifier required by `switch` and `recover`.
    pub operation_id: String,
    /// OCD scope (`user` or `system`).
    pub scope: ServiceScope,
    /// Source OCD version string observed at prepare time.
    pub source_version: String,
    /// Target OCD version string executing this workflow.
    pub target_version: String,
    /// Current durable cutover/recovery phase.
    pub phase: UpgradeOperationPhase,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: u64,
    /// Last state transition timestamp in Unix milliseconds.
    pub updated_at_ms: u64,
    /// Whether the scoped daemon was active prior to cutover.
    pub daemon_was_active: bool,
    /// Isolated staging root directory owned by this operation.
    pub staging_root: PathBuf,
    /// Optional binary backup path created by `UpgradeBackups`.
    pub binary_backup_path: Option<PathBuf>,
    /// Optional receipt backup path created by `UpgradeBackups`.
    pub receipt_backup_path: Option<PathBuf>,
    /// Every instance bound into this operation (all prepared before switching any).
    pub instances: Vec<UpgradeInstanceOperation>,
}

/// Validate an operator-supplied `operation_id` (canonical UUID only; rejects paths/junk).
pub fn validate_operation_id(raw: &str) -> Result<String, PlatformError> {
    let parsed = Uuid::parse_str(raw).map_err(|_| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "upgrade operation_id must be a valid UUID",
        )
    })?;
    let canonical = parsed.hyphenated().to_string();
    if canonical != raw {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "upgrade operation_id must be canonical lowercase hyphenated UUID",
        ));
    }
    Ok(canonical)
}

/// Path to one operation state record under `ocd_root`.
pub fn operation_record_path(
    ocd_root: &Path,
    operation_id: &str,
) -> Result<PathBuf, PlatformError> {
    let id = validate_operation_id(operation_id)?;
    let dir = ocd_root.join(OPERATIONS_DIR);
    Ok(dir.join(format!("{id}.json")))
}

/// Atomically persist an operation state record with owner-only (`0o600`) permissions.
pub fn write_operation_record(
    ocd_root: &Path,
    record: &UpgradeOperationRecord,
) -> Result<PathBuf, PlatformError> {
    let _ = validate_operation_id(&record.operation_id)?;
    std::fs::create_dir_all(ocd_root).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to create OCD state root for upgrade operation record",
        )
    })?;
    let dir = ocd_root.join(OPERATIONS_DIR);
    open_compute_storage::fs::ensure_dir_secure(&dir)?;
    let path = operation_record_path(ocd_root, &record.operation_id)?;
    let bytes = serde_json::to_vec_pretty(record).map_err(|_| {
        PlatformError::new(
            ErrorCode::Internal,
            "failed to serialize upgrade operation record",
        )
    })?;
    open_compute_storage::fs::atomic_write(&path, &bytes)?;
    Ok(path)
}

/// Load and validate an exact persistent operation state record by `operation_id`.
pub fn read_operation_record(
    ocd_root: &Path,
    operation_id: &str,
) -> Result<UpgradeOperationRecord, PlatformError> {
    let id = validate_operation_id(operation_id)?;
    let path = operation_record_path(ocd_root, &id)?;
    if !path.is_file() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "upgrade operation record was not found for the requested operation_id",
        ));
    }
    open_compute_storage::fs::validate_owned_file(&path)?;
    let bytes = std::fs::read(&path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to read upgrade operation record",
        )
    })?;
    let record: UpgradeOperationRecord = serde_json::from_slice(&bytes).map_err(|_| {
        PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "upgrade operation record is corrupt or malformed",
        )
    })?;
    if record.schema_version != UPGRADE_OPERATION_SCHEMA_VERSION || record.operation_id != id {
        return Err(PlatformError::new(
            ErrorCode::ArtifactIntegrityError,
            "upgrade operation record identity or schema version is invalid",
        ));
    }
    Ok(record)
}

/// Check whether any active/unfinished upgrade operation exists in `ocd_root`.
pub fn has_unfinished_operation(ocd_root: &Path) -> Result<Option<String>, PlatformError> {
    let dir = ocd_root.join(OPERATIONS_DIR);
    if !dir.is_dir() {
        return Ok(None);
    }
    let entries = std::fs::read_dir(&dir).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to inspect upgrade operation directory",
        )
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(record) = serde_json::from_slice::<UpgradeOperationRecord>(&bytes)
            && matches!(
                record.phase,
                UpgradeOperationPhase::Quiescing
                    | UpgradeOperationPhase::Switching
                    | UpgradeOperationPhase::VerifyingTarget
                    | UpgradeOperationPhase::RollingBack
            )
        {
            return Ok(Some(record.operation_id));
        }
    }
    Ok(None)
}
