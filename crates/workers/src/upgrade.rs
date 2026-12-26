//! Offline verification and one-shot conversion planning for retained Worker versions.
//!
//! Used by upgrade preflight and same-host takeover to authenticate legacy pre-R6
//! versions against their original format (`loader_schema_version` 1, 2, or 3),
//! preserve original digests, compute decoupled `WorkerCodeDescriptor` digests, and
//! verify offline rebuildability of Python prepared snapshots before any switchover.

use crate::bundle::BundleLimits;
use crate::descriptor::{LegacyDescriptorSource, LegacyLoaderFormat, WorkerCodeDescriptor};
use crate::python_artifact::{
    PreparedPythonIdentity, PythonPreparedStatus, PythonRuntimePin, assess_python_prepared,
    restore_prepared_python,
};
use crate::runtime_source::{
    is_loader_schema_compatible, resolution, validate_compatibility_catalog,
};
use open_compute_artifacts::ArtifactStore;
use open_compute_core::{
    ErrorCode, InstanceId, PlatformError, RuntimeCompatibilityV1, VersionId, WorkerId,
};
use open_compute_storage::cloudflare_artifacts::{
    CloudflareArtifactsRepository, VersionArtifactBindingRecord,
};
use open_compute_storage::containers::{ContainerAuthority, VersionContainerDeclaration};
use open_compute_storage::control_db::ControlDb;
use open_compute_storage::cron::{CronRepository, CronVersionConfig};
use open_compute_storage::crypto::SecretCrypto;
use open_compute_storage::worker_repository::{
    LOADER_SCHEMA_VERSION, VersionContentKind, VersionSnapshot, VersionState, WorkerRepository,
};
use std::fmt;

/// Sanitized failure classification returned by offline version verification and conversion.
#[derive(Clone, Debug)]
pub enum LegacyConversionError {
    /// Stored bundle or Python prepared artifact bytes are missing or failed integrity verification.
    ArtifactCorrupt(PlatformError),
    /// Stored static-asset manifest or routing metadata failed canonical integrity verification.
    AssetCorrupt(PlatformError),
    /// Stored version metadata, bindings, or current-schema descriptor failed integrity verification.
    MetadataCorrupt(PlatformError),
    /// Stored secret ciphertext could not be decrypted with the supplied instance master key.
    SecretKeyMismatch(PlatformError),
    /// No supplied legacy source manifest authenticated the stored legacy `worker_code_sha256`.
    LegacyDescriptorMismatch {
        /// Stored `worker_versions.loader_schema_version`.
        loader_schema_version: u32,
    },
    /// Stored `loader_schema_version` is neither current nor a recognized legacy format.
    UnsupportedLoaderSchema {
        /// Stored `worker_versions.loader_schema_version`.
        loader_schema_version: u32,
    },
    /// Version bundle format or compatibility date/flags cannot run on the target runtime.
    RuntimeIncompatible(PlatformError),
    /// Stored Python prepared artifact metadata violates version or bundle invariants.
    PythonArtifactCorrupt {
        /// Stable, secret-free diagnostic reason.
        reason: &'static str,
    },
}

impl LegacyConversionError {
    /// Stable platform error code for structured operator diagnostics.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::ArtifactCorrupt(error)
            | Self::AssetCorrupt(error)
            | Self::MetadataCorrupt(error)
            | Self::SecretKeyMismatch(error)
            | Self::RuntimeIncompatible(error) => error.code(),
            Self::LegacyDescriptorMismatch { .. } | Self::PythonArtifactCorrupt { .. } => {
                ErrorCode::VersionInvariantViolation
            }
            Self::UnsupportedLoaderSchema { .. } => ErrorCode::CompatibilityUnsupported,
        }
    }
}

impl fmt::Display for LegacyConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArtifactCorrupt(error) => write!(f, "artifact integrity failed: {error}"),
            Self::AssetCorrupt(error) => write!(f, "asset metadata integrity failed: {error}"),
            Self::MetadataCorrupt(error) => write!(f, "version metadata integrity failed: {error}"),
            Self::SecretKeyMismatch(error) => {
                write!(f, "secret decryption verification failed: {error}")
            }
            Self::LegacyDescriptorMismatch {
                loader_schema_version,
            } => write!(
                f,
                "legacy loader schema v{loader_schema_version} descriptor did not match any supplied source manifest"
            ),
            Self::UnsupportedLoaderSchema {
                loader_schema_version,
            } => write!(
                f,
                "loader schema v{loader_schema_version} is not supported by this release"
            ),
            Self::RuntimeIncompatible(error) => write!(f, "runtime incompatible: {error}"),
            Self::PythonArtifactCorrupt { reason } => {
                write!(f, "Python prepared artifact integrity failed: {reason}")
            }
        }
    }
}

impl std::error::Error for LegacyConversionError {}

/// Inputs for verifying one retained Version snapshot offline without requiring `PlatformStorage`.
pub struct VersionConversionInput<'a> {
    /// Immutable version snapshot loaded from a read-only source copy.
    pub snapshot: &'a VersionSnapshot,
    /// Immutable Cloudflare Artifacts bindings for this version (empty for pre-V18 schemas).
    pub artifact_bindings: &'a [VersionArtifactBindingRecord],
    /// Immutable Container declarations for this version (empty for pre-V16 schemas).
    pub container_declarations: &'a [VersionContainerDeclaration],
    /// Optional immutable Cron config to cross-check against Workflow binding schedules.
    pub cron_config: Option<&'a CronVersionConfig>,
    /// Content-addressed artifact store holding immutable Worker bundles and Python snapshots.
    pub artifacts: &'a ArtifactStore,
    /// Optional instance secret authority used to verify secret and Python ciphertext decryption.
    pub crypto: Option<&'a SecretCrypto>,
    /// Structural bundle limits enforced during canonical parsing.
    pub limits: BundleLimits,
    /// Target host Python runtime pin used to check snapshot validity or offline rebuildability.
    pub python_runtime_pin: &'a PythonRuntimePin,
    /// Optional embedded workerd compatibility catalog used to verify date/flag execution support.
    pub compatibility: Option<&'a RuntimeCompatibilityV1>,
    /// Candidate source-release manifests used to authenticate legacy `loader_schema_version` 1..=3 records.
    pub legacy_sources: &'a [LegacyDescriptorSource],
}

/// Verified offline conversion result preserving both original and target decoupled digests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedVersionConversion {
    /// Owning instance identity.
    pub instance_id: InstanceId,
    /// Owning Worker identity.
    pub worker_id: WorkerId,
    /// Immutable Version identity preserved across upgrade.
    pub version_id: VersionId,
    /// Persisted lifecycle state on the source snapshot.
    pub state: VersionState,
    /// Original `worker_versions.loader_schema_version` verified against the source record.
    pub original_loader_schema_version: u32,
    /// Original `worker_versions.worker_code_sha256` authenticated before conversion.
    pub original_worker_code_sha256: [u8; 32],
    /// Target `LOADER_SCHEMA_VERSION` for the current release.
    pub target_loader_schema_version: u32,
    /// Decoupled `WorkerCodeDescriptor` SHA-256 covering only immutable deployment content & config.
    pub target_worker_code_sha256: [u8; 32],
    /// True when the source record used a legacy loader schema and requires one-shot metadata conversion.
    pub needs_metadata_conversion: bool,
    /// Compatibility and offline-rebuildability status of any Python prepared snapshot.
    pub python_prepared: PythonPreparedStatus,
}

/// Verify a source Version snapshot offline and compute its decoupled target descriptor digest.
///
/// Never skips source descriptor verification or overwrites unverified digests. Works on any
/// historical control-database schema (including V13/v0.2.2) because callers supply the loaded
/// `VersionSnapshot` directly without bootstrapping `PlatformStorage`.
pub async fn verify_and_plan_snapshot_conversion(
    input: VersionConversionInput<'_>,
) -> Result<VerifiedVersionConversion, LegacyConversionError> {
    let snapshot = input.snapshot;
    let assets =
        resolution::resolve_assets(snapshot).map_err(LegacyConversionError::AssetCorrupt)?;
    let bundle = resolution::verify_bundle_from_store(
        input.artifacts,
        None,
        snapshot,
        &assets,
        input.limits,
    )
    .await
    .map_err(|error| {
        if error.code() == ErrorCode::CompatibilityUnsupported {
            LegacyConversionError::RuntimeIncompatible(error)
        } else {
            LegacyConversionError::ArtifactCorrupt(error)
        }
    })?;
    let environment = resolution::resolve_environment(snapshot)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let identity = resolution::ResolutionIdentity {
        instance_id: snapshot.instance_id,
        worker_id: snapshot.worker.id,
        version_id: snapshot.version.id,
        route_generation: snapshot.worker.route_generation,
        created_at_ms: snapshot.version.created_at_ms,
    };
    if let Some(crypto) = input.crypto {
        resolution::decrypt_secrets_with_crypto(crypto, snapshot, identity, &environment.vars)
            .map_err(|error| {
                if error.code() == ErrorCode::VersionInvariantViolation {
                    LegacyConversionError::MetadataCorrupt(error)
                } else {
                    LegacyConversionError::SecretKeyMismatch(error)
                }
            })?;
    }
    let resource_descriptors = resolution::verify_resource_binding_descriptors(
        &snapshot.bindings,
        input.artifact_bindings,
    )
    .map_err(LegacyConversionError::MetadataCorrupt)?
    .into_iter()
    .map(|(descriptor, _)| descriptor)
    .collect();
    let queue_bindings = resolution::resolve_queue_bindings(snapshot)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let workflow_bindings = resolution::resolve_workflow_bindings(snapshot)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    if snapshot.version.content_kind == VersionContentKind::Worker
        && let Some(cron) = input.cron_config
    {
        resolution::verify_scheduled_targets(cron, &workflow_bindings.runtime)
            .map_err(LegacyConversionError::MetadataCorrupt)?;
    }
    let services =
        resolution::resolve_services(snapshot).map_err(LegacyConversionError::MetadataCorrupt)?;
    let cache_policy = resolution::resolve_cache_policy(snapshot)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let builtins = resolution::resolve_builtin_bindings(snapshot, bundle.as_ref(), identity)
        .map_err(LegacyConversionError::MetadataCorrupt)?;

    let descriptor = WorkerCodeDescriptor::new_with_validated_assets(
        snapshot.instance_id,
        snapshot.worker.id,
        snapshot.version.id,
        snapshot.version.created_at_ms,
        snapshot.version.compatibility_date.clone(),
        snapshot.version.compatibility_flags.clone(),
        snapshot.version.resource_limits,
        bundle
            .as_ref()
            .map(|bundle| (bundle.sha256(), bundle.manifest())),
        assets
            .as_ref()
            .map(|(manifest, routing)| (manifest, routing)),
        environment.vars,
        environment.secret_descriptors,
        resource_descriptors,
        queue_bindings.descriptors,
        workflow_bindings.descriptors,
        services.descriptors,
        cache_policy,
        builtins.descriptors,
    )
    .and_then(|descriptor| descriptor.with_containers(input.container_declarations.to_vec()))
    .map_err(LegacyConversionError::MetadataCorrupt)?;

    let target_worker_code_sha256 = descriptor
        .sha256()
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let original_loader_schema_version = snapshot.version.loader_schema_version;
    let original_worker_code_sha256 = snapshot.version.worker_code_sha256;
    let needs_metadata_conversion = if is_loader_schema_compatible(original_loader_schema_version) {
        if target_worker_code_sha256 != original_worker_code_sha256 {
            return Err(LegacyConversionError::MetadataCorrupt(PlatformError::new(
                ErrorCode::VersionInvariantViolation,
                "stored WorkerCode descriptor digest does not match verified version metadata",
            )));
        }
        false
    } else if let Some(legacy_format) =
        LegacyLoaderFormat::from_schema_version(original_loader_schema_version)
    {
        let mut matched = false;
        for source in input
            .legacy_sources
            .iter()
            .filter(|source| source.format == legacy_format)
        {
            if let Ok(legacy_digest) = descriptor.legacy_sha256(source)
                && legacy_digest == original_worker_code_sha256
            {
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(LegacyConversionError::LegacyDescriptorMismatch {
                loader_schema_version: original_loader_schema_version,
            });
        }
        true
    } else {
        return Err(LegacyConversionError::UnsupportedLoaderSchema {
            loader_schema_version: original_loader_schema_version,
        });
    };

    if let Some(catalog) = input.compatibility {
        validate_compatibility_catalog(
            &snapshot.version.compatibility_date,
            &snapshot.version.compatibility_flags,
            catalog,
        )
        .map_err(LegacyConversionError::RuntimeIncompatible)?;
    }

    let modules = resolution::runtime_modules(bundle.as_ref())
        .map_err(LegacyConversionError::ArtifactCorrupt)?;
    let python_prepared = assess_python_prepared(
        snapshot,
        &modules,
        input.python_runtime_pin,
        &target_worker_code_sha256,
    )
    .map_err(LegacyConversionError::MetadataCorrupt)?;
    match &python_prepared {
        PythonPreparedStatus::Corrupt { reason } => {
            return Err(LegacyConversionError::PythonArtifactCorrupt { reason });
        }
        PythonPreparedStatus::Current { .. } => {
            if let (Some(crypto), Some(record), Some(main_module)) = (
                input.crypto,
                snapshot.python_prepared.as_ref(),
                snapshot.version.main_module.as_deref(),
            ) {
                let expected = PreparedPythonIdentity::from_verified_parts(
                    snapshot.instance_id,
                    snapshot.worker.id,
                    snapshot.version.id,
                    target_worker_code_sha256,
                    main_module,
                    input.python_runtime_pin.clone(),
                    &modules,
                )
                .map_err(LegacyConversionError::MetadataCorrupt)?;
                restore_prepared_python(record, &expected, input.artifacts, crypto)
                    .await
                    .map_err(LegacyConversionError::ArtifactCorrupt)?;
            }
        }
        PythonPreparedStatus::NotPython | PythonPreparedStatus::NeedsOfflineRebuild { .. } => {}
    }

    let target_loader_schema_version = u32::try_from(LOADER_SCHEMA_VERSION).map_err(|_| {
        LegacyConversionError::MetadataCorrupt(PlatformError::new(
            ErrorCode::VersionInvariantViolation,
            "target loader schema version exceeds u32 range",
        ))
    })?;
    Ok(VerifiedVersionConversion {
        instance_id: snapshot.instance_id,
        worker_id: snapshot.worker.id,
        version_id: snapshot.version.id,
        state: snapshot.version.state,
        original_loader_schema_version,
        original_worker_code_sha256,
        target_loader_schema_version,
        target_worker_code_sha256,
        needs_metadata_conversion,
        python_prepared,
    })
}

/// Convenience wrapper loading a retained Version from a read-only `&ControlDb` snapshot
/// (for V18+/V27+/V28+ schemas) without requiring `PlatformStorage`.
#[allow(clippy::too_many_arguments)]
pub async fn verify_and_plan_db_version_conversion(
    db: &ControlDb,
    artifacts: &ArtifactStore,
    crypto: Option<&SecretCrypto>,
    limits: BundleLimits,
    python_runtime_pin: &PythonRuntimePin,
    compatibility: Option<&RuntimeCompatibilityV1>,
    instance_id: InstanceId,
    worker_id: WorkerId,
    version_id: VersionId,
    legacy_sources: &[LegacyDescriptorSource],
) -> Result<VerifiedVersionConversion, LegacyConversionError> {
    let snapshot = WorkerRepository::new(db)
        .version_snapshot(instance_id, worker_id, version_id, true)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let artifact_bindings = CloudflareArtifactsRepository::new(db)
        .version_bindings(version_id)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let container_declarations = ContainerAuthority::new(db)
        .version_declarations(instance_id, version_id)
        .map_err(LegacyConversionError::MetadataCorrupt)?;
    let cron_config = if snapshot.version.content_kind == VersionContentKind::Worker {
        Some(
            CronRepository::new(db)
                .version_config(version_id)
                .map_err(LegacyConversionError::MetadataCorrupt)?,
        )
    } else {
        None
    };
    verify_and_plan_snapshot_conversion(VersionConversionInput {
        snapshot: &snapshot,
        artifact_bindings: &artifact_bindings,
        container_declarations: &container_declarations,
        cron_config: cron_config.as_ref(),
        artifacts,
        crypto,
        limits,
        python_runtime_pin,
        compatibility,
        legacy_sources,
    })
    .await
}
