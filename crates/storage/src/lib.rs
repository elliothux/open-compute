//! Secure data-directory ownership, control database, identity, and secret crypto.

pub mod ai_search;
pub mod assets;
pub mod bindings;
pub mod browser;
pub mod cache;
pub mod catalog_page;
pub mod cloudflare_artifacts;
pub mod containers;
pub mod control_db;
pub mod cron;
pub mod crypto;
pub mod d1;
pub mod data_dir;
pub mod deploy_builds;
pub mod disk_admission;
pub mod durable_objects;
pub mod fs;
pub mod identity;
pub mod inspect;
pub mod kv;
pub mod lock;
pub mod master_key;
pub mod migrations;
pub mod observability;
#[cfg(test)]
#[path = "observability_tests.rs"]
mod observability_tests;
pub mod platform_restore;
pub mod platform_snapshot;
mod promotion;
pub mod public_gateway;
pub mod queue_consumers;
pub mod queues;
pub mod r2;
pub mod r2_multipart;
pub mod r2_objects;
pub mod r2_staging;
pub mod resources;
pub mod restore_cleanup;
pub mod runtime_features;
pub mod scheduler;
mod scheduler_import;
pub mod schema_inspection;
mod schema_migrations;
pub mod services;
pub mod snapshot_staging;
pub mod upgrade_migrate;
pub mod upgrade_preflight;
pub mod vectorize;
pub mod worker_repository;
pub mod workflows;
use crate::control_db::ControlDb;
use crate::crypto::SecretCrypto;
use crate::data_dir::DataDir;
use crate::disk_admission::DiskAdmission;
use crate::identity::StableIdentity;
#[cfg(any(test, feature = "test-support"))]
use crate::migrations::MigrationFault;
use crate::upgrade_preflight::{PreflightLimits, UpgradePreflightReport};
use open_compute_core::clock::Clock;
use open_compute_core::config::DataConfig;
use open_compute_core::{
    AdmissionReservation, AdmissionSnapshotV1, HardeningConfig, PlatformError,
};

/// Fully bootstrapped P0.1 storage owner.
#[derive(Debug)]
pub struct PlatformStorage {
    data_dir: DataDir,
    db: ControlDb,
    crypto: SecretCrypto,
    identity: StableIdentity,
    free_space_hard_bytes: u64,
    hardening: HardeningConfig,
    admission: DiskAdmission,
    sqlite_busy_timeout_ms: u64,
}

impl PlatformStorage {
    /// Verify an existing data layout and run pending migrations on consistent read-only snapshots.
    pub fn preflight_upgrade(config: &DataConfig, _clock: &dyn Clock) -> Result<(), PlatformError> {
        let report = Self::preflight_upgrade_report(config, PreflightLimits::default())?;
        if let Some(error) = report.to_platform_error() {
            return Err(error);
        }
        Ok(())
    }

    /// Produce a structured, sanitized compatibility report for an existing data root.
    pub fn preflight_upgrade_report(
        config: &DataConfig,
        limits: PreflightLimits,
    ) -> Result<UpgradePreflightReport, PlatformError> {
        upgrade_preflight::preflight_data_root(config, limits)
    }

    /// Produce a compatibility report using an explicit secret lookup overlay.
    pub fn preflight_upgrade_report_with_env(
        config: &DataConfig,
        limits: PreflightLimits,
        env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
    ) -> Result<UpgradePreflightReport, PlatformError> {
        upgrade_preflight::preflight_data_root_with_env(config, limits, env_lookup)
    }

    /// Acquire the data-dir lock, resolve the master key, then open/migrate the DB and identity.
    pub fn bootstrap(config: &DataConfig, clock: &dyn Clock) -> Result<Self, PlatformError> {
        let mut hardening = HardeningConfig::default();
        hardening.emergency_reserve_bytes = hardening
            .emergency_reserve_bytes
            .min(config.free_space_hard_bytes.saturating_sub(1));
        Self::bootstrap_with_hardening(config, &hardening, clock)
    }

    /// Bootstrap with the P1 platform-wide hardening policy.
    pub fn bootstrap_with_hardening(
        config: &DataConfig,
        hardening: &HardeningConfig,
        clock: &dyn Clock,
    ) -> Result<Self, PlatformError> {
        Self::bootstrap_with_hardening_and_workerd(config, hardening, clock, None)
    }

    /// Bootstrap with hardening and an optional expected workerd version for DO preflight.
    pub fn bootstrap_with_hardening_and_workerd(
        config: &DataConfig,
        hardening: &HardeningConfig,
        clock: &dyn Clock,
        expected_workerd_version: Option<String>,
    ) -> Result<Self, PlatformError> {
        Self::bootstrap_with_hardening_and_workerd_with_env(
            config,
            hardening,
            clock,
            expected_workerd_version,
            |name| {
                std::env::var(name)
                    .ok()
                    .map(open_compute_core::SecretString::new)
            },
        )
    }

    /// Bootstrap with hardening, optional expected workerd version, and an explicit secret lookup.
    pub fn bootstrap_with_hardening_and_workerd_with_env(
        config: &DataConfig,
        hardening: &HardeningConfig,
        clock: &dyn Clock,
        expected_workerd_version: Option<String>,
        env_lookup: impl Fn(&str) -> Option<open_compute_core::SecretString>,
    ) -> Result<Self, PlatformError> {
        // Direct-start protection: validate an existing data root on read-only snapshots
        // before mutating control or product databases. Empty roots keep the fresh init path.
        let preflight = upgrade_preflight::preflight_data_root_with_env(
            config,
            PreflightLimits {
                require_initialized: false,
                min_free_bytes: 0,
                expected_workerd_version,
                ..PreflightLimits::default()
            },
            &env_lookup,
        )?;
        if let Some(error) = preflight.to_platform_error() {
            return Err(error);
        }
        let data_dir = DataDir::acquire(config)?;
        let key = master_key::resolve_with_env(config, &env_lookup)?;
        let db_path = data_dir.ensure_control_db()?;
        let db = ControlDb::open(&db_path, config.sqlite_busy_timeout_ms)?;
        db.migrate(clock)?;
        let identity = identity::bootstrap(&db, clock, key.fingerprint())?;
        scheduler_import::import(
            &db,
            data_dir.root(),
            config.sqlite_busy_timeout_ms,
            identity.instance_id,
        )?;
        data_dir.record_instance_id(&identity.instance_id.to_string())?;
        let crypto = SecretCrypto::new(key.bytes(), key.fingerprint())?;
        Ok(Self {
            data_dir,
            db,
            crypto,
            identity,
            free_space_hard_bytes: config.free_space_hard_bytes,
            hardening: hardening.clone(),
            admission: DiskAdmission::new(config, hardening),
            sqlite_busy_timeout_ms: config.sqlite_busy_timeout_ms,
        })
    }

    /// Bootstrap with optional test-only migration fault injection.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bootstrap_with_fault(
        config: &DataConfig,
        clock: &dyn Clock,
        fault: Option<MigrationFault>,
    ) -> Result<Self, PlatformError> {
        let data_dir = DataDir::acquire(config)?;
        let key = master_key::resolve(config)?;
        let db_path = data_dir.ensure_control_db()?;
        let db = ControlDb::open(&db_path, config.sqlite_busy_timeout_ms)?;
        db.migrate_with_fault(clock, fault)?;
        let identity = identity::bootstrap(&db, clock, key.fingerprint())?;
        scheduler_import::import(
            &db,
            data_dir.root(),
            config.sqlite_busy_timeout_ms,
            identity.instance_id,
        )?;
        data_dir.record_instance_id(&identity.instance_id.to_string())?;
        let crypto = SecretCrypto::new(key.bytes(), key.fingerprint())?;
        let mut hardening = HardeningConfig::default();
        hardening.emergency_reserve_bytes = hardening
            .emergency_reserve_bytes
            .min(config.free_space_hard_bytes.saturating_sub(1));
        Ok(Self {
            data_dir,
            db,
            crypto,
            identity,
            free_space_hard_bytes: config.free_space_hard_bytes,
            hardening: hardening.clone(),
            admission: DiskAdmission::new(config, &hardening),
            sqlite_busy_timeout_ms: config.sqlite_busy_timeout_ms,
        })
    }

    /// Data directory owner (holds the exclusive lock).
    #[must_use]
    pub fn data_dir(&self) -> &DataDir {
        &self.data_dir
    }

    /// Control database.
    #[must_use]
    pub fn db(&self) -> &ControlDb {
        &self.db
    }

    /// Secret crypto bound to the resolved master key.
    #[must_use]
    pub fn crypto(&self) -> &SecretCrypto {
        &self.crypto
    }

    /// Stable identity.
    #[must_use]
    pub fn identity(&self) -> &StableIdentity {
        &self.identity
    }

    /// Establish or validate the immutable object-authority binding in SQLite.
    pub fn bind_object_authority(
        &self,
        kind: open_compute_core::ObjectStorageKind,
        authority_sha256: &[u8; 32],
    ) -> Result<(), PlatformError> {
        let now_ms = open_compute_core::wall_time_ms();
        identity::bind_object_authority(&self.db, kind, authority_sha256, now_ms)
    }

    /// Filesystem safety floor below which new durable bytes are refused.
    #[must_use]
    pub const fn free_space_hard_bytes(&self) -> u64 {
        self.free_space_hard_bytes
    }

    /// P1 resource-count, snapshot, and emergency-reserve policy.
    #[must_use]
    pub const fn hardening(&self) -> &HardeningConfig {
        &self.hardening
    }

    /// SQLite busy timeout shared by product databases.
    #[must_use]
    pub const fn sqlite_busy_timeout_ms(&self) -> u64 {
        self.sqlite_busy_timeout_ms
    }

    /// Capture the current immutable admission decision input.
    pub fn admission_snapshot(&self) -> Result<AdmissionSnapshotV1, PlatformError> {
        self.admission.snapshot(&self.data_dir)
    }

    /// Reserve conservative local bytes for one storage-growing operation.
    pub fn reserve_mutation(&self, bytes: u64) -> Result<AdmissionReservation, PlatformError> {
        self.admission.reserve(&self.data_dir, bytes)
    }

    /// Enter terminal draining mode and reject new storage-growing work.
    pub fn begin_draining(&self) {
        self.admission.begin_draining();
    }

    /// Available and total bytes on the filesystem containing the data directory.
    pub fn filesystem_space(&self) -> Result<(u64, u64), PlatformError> {
        disk_admission::filesystem_space(self.data_dir.root()).map_err(|_| {
            PlatformError::new(
                open_compute_core::ErrorCode::DoStorageUnavailable,
                "Durable Object filesystem capacity is unavailable",
            )
        })
    }
}

#[cfg(test)]
mod catalog_page_tests;
#[cfg(test)]
mod tests;
