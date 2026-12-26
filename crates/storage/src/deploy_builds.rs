//! P29 deploy operations, Git push intents/outbox, Deploy Hooks, Workers Builds, previews, and provenance.

mod builds;
mod deploy_hooks;
mod model;
mod operations;
mod push_intents;

pub use builds::BuildsRepository;
pub use deploy_hooks::DeployHookRepository;
pub use model::{
    ArtifactOutboxEventRecord, ArtifactPushIntentRecord, BranchTeardownResult,
    BuildConnectionRecord, BuildJobRecord, BuildJobStatus, BuildTriggerKind, CreatedResourceRecord,
    DeployHookRecord, DeployOperationRecord, DeployOperationState, HookTriggerResult,
    NewBuildConnection, NewBuildJob, NewDeployHook, NewDeployOperation, NewOutboxEvent,
    NewPushIntent, NewVersionProvenance, OutboxEventState, OutboxTargetKind, OwnedOutboxEvent,
    PendingIntentResolution, PushIntentReconcileSummary, PushIntentState, RepoSourceKind,
    UpsertPreviewRoute, VersionProvenanceRecord, WebhookProvider, WorkerPreviewRouteRecord,
};
pub use operations::DeployOperationRepository;
pub use push_intents::ArtifactPushRepository;

use open_compute_core::{ErrorCode, PlatformError};
use sha2::{Digest as _, Sha256};

const MAX_LIST_LIMIT: usize = 500;

/// Compute a canonical 64-character lowercase hexadecimal SHA-256 digest.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn normalize_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIST_LIMIT)
}

pub(crate) fn validate_non_empty(
    value: &str,
    max_len: usize,
    message: &'static str,
) -> Result<(), PlatformError> {
    if value.is_empty() || value.len() > max_len || value.bytes().any(|b| b == 0) {
        return Err(PlatformError::new(ErrorCode::ConfigInvalid, message));
    }
    Ok(())
}

pub(crate) fn validate_oid(value: &str) -> Result<(), PlatformError> {
    if value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Git commit OID must be 40 lowercase hexadecimal characters",
        ))
    }
}

pub(crate) fn validate_sha256_hex(value: &str) -> Result<(), PlatformError> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "SHA-256 digest must be 64 lowercase hexadecimal characters",
        ))
    }
}

pub(crate) fn validate_subdir(value: &str) -> Result<(), PlatformError> {
    if value.len() > 1024
        || value.starts_with('/')
        || value.contains('\\')
        || value.bytes().any(|b| b == 0)
        || value.split('/').any(|part| part == "..")
    {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "Repository subdirectory path is invalid",
        ));
    }
    Ok(())
}

pub(crate) fn validate_branch_or_ref(value: &str) -> Result<(), PlatformError> {
    if value.is_empty()
        || value.len() > 255
        || value.contains("..")
        || value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Git branch or ref name is invalid",
        ));
    }
    Ok(())
}

pub(crate) fn validate_hostname(value: &str) -> Result<(), PlatformError> {
    if value.is_empty()
        || value.len() > 253
        || value.starts_with('.')
        || value.ends_with('.')
        || value.contains("..")
        || value
            .bytes()
            .any(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.')))
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Preview route hostname must be a lowercase ASCII hostname",
        ));
    }
    Ok(())
}

pub(crate) fn validate_non_negative_ms(value: i64) -> Result<(), PlatformError> {
    if value < 0 {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Timestamp must be non-negative",
        ));
    }
    Ok(())
}

pub(crate) fn db_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::ResourceUnavailable,
        "Control database deploy/build metadata operation failed",
    )
}

pub(crate) fn invalid_state(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ResourceNotReady, message)
}

pub(crate) fn not_found(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ResourceNotFound, message)
}

pub(crate) fn collect_rows<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>>,
) -> Result<Vec<T>, PlatformError> {
    rows.collect::<Result<Vec<_>, _>>().map_err(|_| db_error())
}

#[cfg(test)]
mod tests;
