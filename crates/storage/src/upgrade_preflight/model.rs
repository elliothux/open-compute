//! Structured, sanitized diagnostics for upgrade preflight and startup protection.

use open_compute_core::{
    ErrorCode, ObjectStorageKind, PlatformError, SnapshotImmutableReferenceV1,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::time::Duration;

/// Schema version for JSON-encoded [`UpgradePreflightReport`].
pub const PREFLIGHT_REPORT_SCHEMA_VERSION: u32 = 1;
/// Default maximum single SQLite database size snapshotted during preflight (12 GiB, covering 10 GiB D1 quota + WAL headroom).
pub const DEFAULT_MAX_PREFLIGHT_SQLITE_BYTES: u64 = 12 * 1024 * 1024 * 1024;
/// Default maximum aggregate SQLite bytes snapshotted during preflight (64 GiB).
pub const DEFAULT_MAX_PREFLIGHT_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Default per-database preflight wall deadline.
pub const DEFAULT_MAX_DATABASE_DURATION: Duration = Duration::from_secs(30);
/// Default overall instance preflight wall deadline.
pub const DEFAULT_MAX_TOTAL_DURATION: Duration = Duration::from_secs(120);
/// Maximum affected Worker samples included in one finding.
pub const MAX_SAMPLE_WORKERS: usize = 32;
/// Maximum offending schema object names included in one finding.
pub(super) const MAX_OFFENDING_OBJECTS: usize = 32;

/// Resource and time bounds enforced while inspecting one instance.
#[derive(Clone, Debug)]
pub struct PreflightLimits {
    /// Maximum single SQLite file size copied for preflight.
    pub max_sqlite_bytes: u64,
    /// Maximum total SQLite bytes copied across all databases in one instance.
    pub max_total_bytes: u64,
    /// Wall-clock limit per database check.
    pub max_database_duration: Duration,
    /// Wall-clock limit across the entire instance preflight.
    pub max_total_duration: Duration,
    /// Minimum required free filesystem bytes before snapshotting.
    pub min_free_bytes: u64,
    /// When true, an empty root is rejected as missing an initialized control DB.
    pub require_initialized: bool,
    /// Optional workerd version string expected by the target binary for DO checks.
    pub expected_workerd_version: Option<String>,
    /// System object prefix used to derive immutable object references.
    pub system_object_prefix: Option<String>,
}

impl Default for PreflightLimits {
    fn default() -> Self {
        Self {
            max_sqlite_bytes: DEFAULT_MAX_PREFLIGHT_SQLITE_BYTES,
            max_total_bytes: DEFAULT_MAX_PREFLIGHT_TOTAL_BYTES,
            max_database_duration: DEFAULT_MAX_DATABASE_DURATION,
            max_total_duration: DEFAULT_MAX_TOTAL_DURATION,
            min_free_bytes: 0,
            require_initialized: true,
            expected_workerd_version: None,
            system_object_prefix: None,
        }
    }
}

/// Authoritative storage subsystem checked by upgrade preflight.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightDatabaseKind {
    /// Instance control database (`control.sqlite`).
    Control,
    /// Legacy standalone scheduler database (`scheduler.sqlite`).
    Scheduler,
    /// Workers Logs database (`observability.sqlite`).
    Observability,
    /// KV namespace SQLite file.
    Kv,
    /// D1 database SQLite file.
    D1,
    /// Vectorize index SQLite file.
    Vectorize,
    /// AI Search instance SQLite file.
    AiSearch,
    /// Native Durable Object local storage boundary (`do/`).
    DurableObjects,
    /// Cloudflare Artifacts bare Git repositories (`artifacts/git/`).
    Artifacts,
    /// Local or S3 object-byte authority.
    ObjectStorage,
    /// Master key material.
    MasterKey,
}

impl PreflightDatabaseKind {
    /// Stable lowercase token for text diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Scheduler => "scheduler",
            Self::Observability => "observability",
            Self::Kv => "kv",
            Self::D1 => "d1",
            Self::Vectorize => "vectorize",
            Self::AiSearch => "ai_search",
            Self::DurableObjects => "durable_objects",
            Self::Artifacts => "artifacts",
            Self::ObjectStorage => "object_storage",
            Self::MasterKey => "master_key",
        }
    }
}

/// Overall compatibility verdict for one instance data root.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightStatus {
    /// Data root has no existing platform state; first-run initialization is safe.
    FreshEmpty,
    /// Existing data root passed all snapshot migration and invariant checks in place.
    CompatibleInPlace,
    /// Existing data root is valid historical state that cannot migrate in place; use copy-based migration.
    MigrationRequired,
    /// Existing data root is blocked by missing files, keys, newer schema, history mismatch, or limits.
    Blocked,
    /// Existing data root failed integrity checks (SQLite corruption or malformed authority files).
    Corrupt,
}

impl PreflightStatus {
    /// Stable lowercase token for text diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FreshEmpty => "fresh_empty",
            Self::CompatibleInPlace => "compatible_in_place",
            Self::MigrationRequired => "migration_required",
            Self::Blocked => "blocked",
            Self::Corrupt => "corrupt",
        }
    }
}

/// Structured root cause category for one preflight finding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightFindingCategory {
    /// SQLite `quick_check` failure or unreadable/corrupt database file.
    Corruption,
    /// On-disk schema version is newer than this binary.
    SchemaTooNew,
    /// Published Refinery history or schema DDL does not match this binary.
    SchemaHistoryMismatch,
    /// A published control migration (such as V14 or V15) rejects retained non-deleted versions.
    MigrationRejectedRetainedVersions,
    /// Retained Worker versions use an older or unsupported Loader schema version.
    LoaderSchemaMismatch,
    /// Healthy D1 database contains views or triggers exceeding `workerd`'s `SQLITE_LIMIT_COMPOUND_SELECT = 5`.
    D1CompoundSelectLimitExceeded,
    /// An expected existing database file is missing and must not be recreated empty.
    MissingDatabase,
    /// Configured master key file or env value is absent or unreadable.
    MasterKeyMissing,
    /// Configured master key fingerprint does not match the stored instance identity.
    MasterKeyMismatch,
    /// Product database internal `instance_id` or `resource_id` does not match control catalog.
    ProductIdentityMismatch,
    /// Durable Object storage format marker is missing, corrupt, or incompatible.
    DurableObjectFormatMismatch,
    /// Cataloged Cloudflare Artifacts repository directory is missing.
    ArtifactRepositoryMissing,
    /// Cataloged Cloudflare Artifacts repository is missing required Git metadata.
    ArtifactRepositoryCorrupt,
    /// Configured object-storage backend does not match stored platform identity.
    ObjectAuthorityMismatch,
    /// One or more referenced immutable objects are missing or corrupt in object storage.
    MissingObjectReference,
    /// Ready Python Worker version is missing its prepared artifact row.
    PythonPreparedArtifactMissing,
    /// Control database post-migration invariant failed.
    InvariantViolation,
    /// Filesystem free space or preflight byte budget was exceeded.
    DiskSpaceInsufficient,
    /// Preflight exceeded its bounded wall-clock timeout.
    PreflightTimeout,
    /// Instance configuration failed validation.
    ConfigInvalid,
}

impl PreflightFindingCategory {
    /// Stable token for text diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Corruption => "corruption",
            Self::SchemaTooNew => "schema_too_new",
            Self::SchemaHistoryMismatch => "schema_history_mismatch",
            Self::MigrationRejectedRetainedVersions => "migration_rejected_retained_versions",
            Self::LoaderSchemaMismatch => "loader_schema_mismatch",
            Self::D1CompoundSelectLimitExceeded => "d1_compound_select_limit_exceeded",
            Self::MissingDatabase => "missing_database",
            Self::MasterKeyMissing => "master_key_missing",
            Self::MasterKeyMismatch => "master_key_mismatch",
            Self::ProductIdentityMismatch => "product_identity_mismatch",
            Self::DurableObjectFormatMismatch => "durable_object_format_mismatch",
            Self::ArtifactRepositoryMissing => "artifact_repository_missing",
            Self::ArtifactRepositoryCorrupt => "artifact_repository_corrupt",
            Self::ObjectAuthorityMismatch => "object_authority_mismatch",
            Self::MissingObjectReference => "missing_object_reference",
            Self::PythonPreparedArtifactMissing => "python_prepared_artifact_missing",
            Self::InvariantViolation => "invariant_violation",
            Self::DiskSpaceInsufficient => "disk_space_insufficient",
            Self::PreflightTimeout => "preflight_timeout",
            Self::ConfigInvalid => "config_invalid",
        }
    }
}

/// Per-database summary recorded during preflight.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightDatabaseSummary {
    /// Subsystem kind.
    pub kind: PreflightDatabaseKind,
    /// Logical owner identifier (`control`, `scheduler`, `observability`, or resource ID).
    pub logical_id: String,
    /// Applied Refinery version observed on disk before simulated migration, if readable.
    pub current_version: Option<i64>,
    /// Target embedded Refinery version in this binary, if applicable.
    pub target_version: Option<i64>,
    /// Short outcome token (`ok`, `pending_migration`, `rejected`, `blocked`, `missing`, `corrupt`).
    pub status: String,
}

/// Bounded, secret-free summary of one Worker version affected by a Loader mismatch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightAffectedWorker {
    /// Worker display slug.
    pub worker_name: String,
    /// Immutable Version identifier.
    pub version_id: String,
    /// Persisted version lifecycle state.
    pub state: String,
    /// Whether this version is currently referenced by the Worker's active deployment.
    pub active: bool,
    /// Stored Loader schema version on the version row.
    pub loader_schema_version: i64,
}

/// One sanitized, actionable finding emitted by upgrade preflight.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightFinding {
    /// Root cause classification.
    pub category: PreflightFindingCategory,
    /// Affected storage subsystem.
    pub database_kind: PreflightDatabaseKind,
    /// Logical resource or database identifier, when scoped to one item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical_id: Option<String>,
    /// Preflight stage where this finding was detected.
    pub stage: String,
    /// On-disk schema version observed, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<i64>,
    /// Target embedded schema version, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_version: Option<i64>,
    /// Earliest migration version that rejected the snapshot, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejecting_migration: Option<i64>,
    /// Distinct stored Loader schema versions that mismatched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found_loader_versions: Vec<i64>,
    /// Required Loader schema version for this binary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_loader_version: Option<i64>,
    /// Count of affected system-owned versions (e.g., legacy system Dashboard).
    #[serde(default)]
    pub affected_system_versions: u64,
    /// Count of affected tenant-owned versions.
    #[serde(default)]
    pub affected_tenant_versions: u64,
    /// Count of affected active versions.
    #[serde(default)]
    pub affected_active_versions: u64,
    /// Count of affected inactive/retained versions.
    #[serde(default)]
    pub affected_inactive_versions: u64,
    /// Count of affected distinct Workers.
    #[serde(default)]
    pub affected_workers: u64,
    /// Count of affected catalog resources or objects.
    #[serde(default)]
    pub affected_resources: u64,
    /// Bounded sample of affected Worker versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_workers: Vec<PreflightAffectedWorker>,
    /// Bounded, sanitized list of offending schema object identifiers (e.g. `view:summary`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offending_objects: Vec<String>,
    /// Sanitized human-readable summary (never contains raw SQL, config, or secrets).
    pub summary: String,
    /// Sanitized actionable next step for the operator.
    pub next_step: String,
}

/// Non-secret inventory extracted from the control snapshot for planning and object verification.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightObjectInventory {
    /// Bound object backend kind stored in `platform_meta`, if bound.
    pub object_backend_kind: Option<ObjectStorageKind>,
    /// Bound object authority SHA-256 hex stored in `platform_meta`, if bound.
    pub object_authority_sha256: Option<String>,
    /// Immutable object references required by live versions, backups, and AI Search.
    #[serde(default)]
    pub immutable_references: Vec<SnapshotImmutableReferenceV1>,
    /// Live Worker count.
    pub workers: u64,
    /// Retained (non-tombstoned) Worker version count.
    pub versions: u64,
    /// Live KV namespace count.
    pub kv_namespaces: u64,
    /// Live D1 database count.
    pub d1_databases: u64,
    /// Live R2 bucket count.
    pub r2_buckets: u64,
    /// Live Durable Object namespace count.
    pub do_namespaces: u64,
    /// Live Vectorize index count.
    pub vectorize_indexes: u64,
    /// Live AI Search instance count.
    pub ai_search_instances: u64,
    /// Live Cloudflare Artifacts repository count.
    pub artifact_repositories: u64,
    /// Live Queue count.
    pub queues: u64,
    /// Live Workflow definition count.
    pub workflows: u64,
}

/// Complete read-only preflight verdict for one instance data root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradePreflightReport {
    /// Report schema version (1).
    pub schema_version: u32,
    /// Target binary version producing this report.
    pub binary_version: String,
    /// Persisted instance identity, if readable.
    pub instance_id: Option<String>,
    /// Last release version recorded in `platform_meta`, if readable.
    pub source_last_started_version: Option<String>,
    /// Overall verdict.
    pub status: PreflightStatus,
    /// Per-database inspection summary.
    pub databases: Vec<PreflightDatabaseSummary>,
    /// Blocking or migration-requiring findings.
    pub findings: Vec<PreflightFinding>,
    /// Non-secret resource and object inventory, when control snapshot was readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<PreflightObjectInventory>,
    /// Stable SHA-256 fingerprint of instance identity, DB versions, and catalog state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_fingerprint: Option<String>,
    /// True when online object-storage verification could not run (e.g. `DataDirInUse`)
    /// and MUST complete under quiescence before promoting an upgrade.
    #[serde(default)]
    pub deferred_object_verification: bool,
}

impl UpgradePreflightReport {
    /// True when direct in-place startup or binary replacement is safe.
    #[must_use]
    pub const fn is_in_place_compatible(&self) -> bool {
        matches!(
            self.status,
            PreflightStatus::FreshEmpty | PreflightStatus::CompatibleInPlace
        )
    }

    /// Recompute [`Self::status`] from the recorded findings (preserving `FreshEmpty`).
    pub fn recompute_status(&mut self) {
        if self.status == PreflightStatus::FreshEmpty && self.findings.is_empty() {
            return;
        }
        if self.findings.is_empty() {
            self.status = PreflightStatus::CompatibleInPlace;
            return;
        }
        if self
            .findings
            .iter()
            .any(|finding| finding_severity(finding.category) == PreflightStatus::Corrupt)
        {
            self.status = PreflightStatus::Corrupt;
            return;
        }
        let all_migratable = self.findings.iter().all(|finding| {
            finding_severity(finding.category) == PreflightStatus::MigrationRequired
        });
        self.status = if all_migratable {
            PreflightStatus::MigrationRequired
        } else {
            PreflightStatus::Blocked
        };
    }

    /// Convert a non-compatible report into one sanitized [`PlatformError`].
    #[must_use]
    pub fn to_platform_error(&self) -> Option<PlatformError> {
        if self.is_in_place_compatible() {
            return None;
        }
        let primary = self
            .findings
            .iter()
            .find(|f| finding_severity(f.category) == PreflightStatus::Corrupt)
            .or_else(|| {
                self.findings
                    .iter()
                    .find(|f| finding_severity(f.category) == PreflightStatus::Blocked)
            })
            .or_else(|| self.findings.first())?;
        let (code, message) = match primary.category {
            PreflightFindingCategory::SchemaTooNew => (
                ErrorCode::SchemaTooNew,
                "SQLite migration history is newer than this binary",
            ),
            PreflightFindingCategory::MasterKeyMismatch => (
                ErrorCode::MasterKeyMismatch,
                "master key fingerprint does not match stored identity",
            ),
            PreflightFindingCategory::MasterKeyMissing => (
                ErrorCode::ConfigInvalid,
                "configured master key is missing or unreadable for this instance",
            ),
            PreflightFindingCategory::ConfigInvalid => (
                ErrorCode::ConfigInvalid,
                "instance configuration failed upgrade preflight validation",
            ),
            PreflightFindingCategory::DurableObjectFormatMismatch => (
                ErrorCode::DoStorageUnavailable,
                "Durable Object local storage format marker is invalid or incompatible",
            ),
            PreflightFindingCategory::ObjectAuthorityMismatch => (
                ErrorCode::ObjectStorageAuthorityMismatch,
                "object storage authority does not match stored platform identity",
            ),
            PreflightFindingCategory::MissingObjectReference => (
                ErrorCode::ObjectStorageIntegrityError,
                "referenced immutable object is missing or corrupt in object storage",
            ),
            PreflightFindingCategory::DiskSpaceInsufficient => (
                ErrorCode::DiskHardLimit,
                "available disk space or preflight copy budget is insufficient",
            ),
            PreflightFindingCategory::PreflightTimeout => (
                ErrorCode::PlatformUnavailable,
                "upgrade preflight exceeded its bounded deadline",
            ),
            PreflightFindingCategory::ProductIdentityMismatch => (
                ErrorCode::SchemaUnsupported,
                "product database identity does not match the control catalog",
            ),
            PreflightFindingCategory::SchemaHistoryMismatch
                if !matches!(primary.database_kind, PreflightDatabaseKind::Control) =>
            {
                (
                    ErrorCode::SchemaUnsupported,
                    "product database migration history or schema does not match this binary",
                )
            }
            PreflightFindingCategory::SchemaHistoryMismatch => (
                ErrorCode::MigrationFailed,
                "control database migration history or schema does not match this binary",
            ),
            PreflightFindingCategory::MigrationRejectedRetainedVersions => (
                ErrorCode::MigrationFailed,
                "control migration rejects retained Worker versions; use copy-based upgrade migration",
            ),
            PreflightFindingCategory::LoaderSchemaMismatch => (
                ErrorCode::MigrationFailed,
                "stored Worker loader schema is not supported by this release",
            ),
            PreflightFindingCategory::D1CompoundSelectLimitExceeded => (
                ErrorCode::SchemaUnsupported,
                "D1 database contains views or triggers exceeding SQLITE_LIMIT_COMPOUND_SELECT = 5",
            ),
            PreflightFindingCategory::MissingDatabase => (
                ErrorCode::MigrationFailed,
                "expected existing database file is missing and cannot be initialized as fresh",
            ),
            PreflightFindingCategory::Corruption => (
                ErrorCode::MigrationFailed,
                "database integrity check failed; file is corrupt or unreadable",
            ),
            PreflightFindingCategory::ArtifactRepositoryMissing => (
                ErrorCode::MigrationFailed,
                "cataloged Cloudflare Artifacts repository directory is missing",
            ),
            PreflightFindingCategory::ArtifactRepositoryCorrupt => (
                ErrorCode::MigrationFailed,
                "cataloged Cloudflare Artifacts repository metadata is incomplete or corrupt",
            ),
            PreflightFindingCategory::PythonPreparedArtifactMissing => (
                ErrorCode::MigrationFailed,
                "ready Python Worker versions are missing prepared artifacts",
            ),
            PreflightFindingCategory::InvariantViolation => (
                ErrorCode::MigrationFailed,
                "control database migration history or schema is invalid",
            ),
        };
        Some(PlatformError::new(code, message))
    }

    /// Write a concise, secret-free diagnostic summary for operators.
    pub fn write_text(&self, out: &mut impl Write) -> Result<(), PlatformError> {
        let io_err =
            |_| PlatformError::new(ErrorCode::Internal, "failed to write preflight output");
        writeln!(
            out,
            "PREFLIGHT_INSTANCE instance={} status={} binary={} source_version={} databases={} findings={}",
            self.instance_id.as_deref().unwrap_or("unknown"),
            self.status.as_str(),
            self.binary_version,
            self.source_last_started_version
                .as_deref()
                .unwrap_or("unknown"),
            self.databases.len(),
            self.findings.len(),
        )
        .map_err(io_err)?;
        for finding in &self.findings {
            writeln!(
                out,
                "PREFLIGHT_FINDING category={} db={} stage={} current={} target={} rejecting_migration={} loader_found={:?} loader_required={} system_versions={} tenant_versions={} active_versions={} inactive_versions={} workers={} resources={} summary=\"{}\" next_step=\"{}\"",
                finding.category.as_str(),
                finding.database_kind.as_str(),
                finding.stage,
                finding
                    .current_version
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                finding
                    .target_version
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                finding
                    .rejecting_migration
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                finding.found_loader_versions,
                finding
                    .required_loader_version
                    .map_or_else(|| "none".to_owned(), |v| v.to_string()),
                finding.affected_system_versions,
                finding.affected_tenant_versions,
                finding.affected_active_versions,
                finding.affected_inactive_versions,
                finding.affected_workers,
                finding.affected_resources,
                finding.summary,
                finding.next_step,
            )
            .map_err(io_err)?;
        }
        Ok(())
    }
}

impl PreflightFinding {
    /// Build a base finding with zeroed counts ready for category-specific fields.
    #[must_use]
    pub fn new(
        category: PreflightFindingCategory,
        database_kind: PreflightDatabaseKind,
        stage: impl Into<String>,
        summary: impl Into<String>,
        next_step: impl Into<String>,
    ) -> Self {
        Self {
            category,
            database_kind,
            logical_id: None,
            stage: stage.into(),
            current_version: None,
            target_version: None,
            rejecting_migration: None,
            found_loader_versions: Vec::new(),
            required_loader_version: None,
            affected_system_versions: 0,
            affected_tenant_versions: 0,
            affected_active_versions: 0,
            affected_inactive_versions: 0,
            affected_workers: 0,
            affected_resources: 0,
            sample_workers: Vec::new(),
            offending_objects: Vec::new(),
            summary: summary.into(),
            next_step: next_step.into(),
        }
    }
}

fn finding_severity(category: PreflightFindingCategory) -> PreflightStatus {
    match category {
        PreflightFindingCategory::Corruption
        | PreflightFindingCategory::ArtifactRepositoryCorrupt => PreflightStatus::Corrupt,
        PreflightFindingCategory::MigrationRejectedRetainedVersions
        | PreflightFindingCategory::LoaderSchemaMismatch
        | PreflightFindingCategory::PythonPreparedArtifactMissing => {
            PreflightStatus::MigrationRequired
        }
        _ => PreflightStatus::Blocked,
    }
}
