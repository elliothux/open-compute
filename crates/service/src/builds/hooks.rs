//! P29.2 Deploy Hooks: SHA-256 token digests, per-hook rate limiting,
//! queued/initializing deduplication, rotation, and revocation.

use open_compute_core::{ErrorCode, InstanceId, PlatformError, WorkerId, wall_time_ms};
use open_compute_storage::control_db::ControlDb;
use open_compute_storage::deploy_builds::{
    BuildJobRecord, DeployHookRecord, DeployHookRepository, NewDeployHook, sha256_hex,
};
use rand::TryRngCore as _;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const HOOK_TOKEN_PREFIX: &str = "dhk_v1_";
const RATE_WINDOW_MS: i64 = 60_000;

/// Per-hook sliding-window rate limiter keyed by hook ID (never by plaintext token!).
#[derive(Debug, Default)]
pub struct DeployHookRateLimiter {
    windows: Mutex<HashMap<String, VecDeque<i64>>>,
}

impl DeployHookRateLimiter {
    /// Admit a request if fewer than `limit_per_min` calls occurred in the trailing 60s.
    pub fn check_and_record(
        &self,
        hook_id: &str,
        limit_per_min: i64,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let max_calls = usize::try_from(limit_per_min.max(1)).unwrap_or(1);
        let mut map = self
            .windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = map.entry(hook_id.to_owned()).or_default();
        let cutoff = now_ms.saturating_sub(RATE_WINDOW_MS);
        while window.front().is_some_and(|&ts| ts <= cutoff) {
            window.pop_front();
        }
        if window.len() >= max_calls {
            return Err(PlatformError::new(
                ErrorCode::AdmissionBusy,
                "deploy hook rate limit exceeded",
            ));
        }
        window.push_back(now_ms);
        Ok(())
    }
}

/// Newly created or rotated Deploy Hook containing the one-time plaintext token.
#[derive(Debug)]
pub struct IssuedDeployHook {
    pub record: DeployHookRecord,
    pub plaintext_token: String,
    pub trigger_url: String,
}

/// Outcome of triggering a Deploy Hook.
#[derive(Debug)]
pub struct TriggerDeployHookOutcome {
    pub hook: DeployHookRecord,
    pub job: BuildJobRecord,
    pub deduplicated: bool,
}

/// Generate a fresh high-entropy Deploy Hook token (`dhk_v1_<48-hex>`).
pub fn generate_hook_token() -> Result<String, PlatformError> {
    let mut bytes = [0_u8; 24];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| PlatformError::new(ErrorCode::PlatformUnavailable, "CSPRNG unavailable"))?;
    Ok(format!("{HOOK_TOKEN_PREFIX}{}", hex::encode(bytes)))
}

/// Create a Deploy Hook, validating its build connection and storing ONLY its SHA-256 digest in SQLite.
pub fn create_deploy_hook(
    db: &ControlDb,
    instance_id: InstanceId,
    worker_id: WorkerId,
    name: &str,
    branch: &str,
    rate_limit_per_min: i64,
    connection_id: Option<&str>,
) -> Result<IssuedDeployHook, PlatformError> {
    let repo = DeployHookRepository::new(db);
    let _ = repo.validate_hook_connection(instance_id, worker_id, branch, connection_id)?;
    let plaintext = generate_hook_token()?;
    let digest = sha256_hex(plaintext.as_bytes());
    let hook_id = format!("dh_{}", uuid::Uuid::now_v7());
    let record = repo.create(NewDeployHook {
        id: &hook_id,
        instance_id,
        worker_id,
        name,
        branch,
        token_sha256: &digest,
        rate_limit_per_min: rate_limit_per_min.clamp(1, 600),
        now_ms: wall_time_ms(),
    })?;
    let trigger_url = format!("/client/v4/deploy-hooks/{plaintext}");
    Ok(IssuedDeployHook {
        record,
        plaintext_token: plaintext,
        trigger_url,
    })
}

/// Rotate an existing Deploy Hook token, immediately invalidating the previous token.
pub fn rotate_deploy_hook(
    db: &ControlDb,
    instance_id: InstanceId,
    hook_id: &str,
) -> Result<IssuedDeployHook, PlatformError> {
    let plaintext = generate_hook_token()?;
    let digest = sha256_hex(plaintext.as_bytes());
    let record =
        DeployHookRepository::new(db).rotate_token_sha256(instance_id, hook_id, &digest)?;
    let trigger_url = format!("/client/v4/deploy-hooks/{plaintext}");
    Ok(IssuedDeployHook {
        record,
        plaintext_token: plaintext,
        trigger_url,
    })
}

/// Revoke an active Deploy Hook so all future trigger attempts fail.
pub fn revoke_deploy_hook(
    db: &ControlDb,
    instance_id: InstanceId,
    hook_id: &str,
) -> Result<DeployHookRecord, PlatformError> {
    DeployHookRepository::new(db).revoke(instance_id, hook_id, wall_time_ms())
}

/// Trigger a Deploy Hook by plaintext token:
/// 1. Hash token with SHA-256 and look up active (non-revoked) hook.
/// 2. Enforce per-hook sliding-window rate limit.
/// 3. Dedupe against any existing `queued` or `initializing` build job for the same worker/branch,
///    returning the existing `build_uuid` when present, or enqueueing a new build job otherwise.
pub fn trigger_deploy_hook(
    db: &ControlDb,
    limiter: &DeployHookRateLimiter,
    instance_id: InstanceId,
    plaintext_token: &str,
    connection_id: Option<&str>,
    commit_oid: Option<&str>,
) -> Result<TriggerDeployHookOutcome, PlatformError> {
    if !plaintext_token.starts_with(HOOK_TOKEN_PREFIX) || plaintext_token.len() > 128 {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotFound,
            "deploy hook not found or revoked",
        ));
    }
    let digest = sha256_hex(plaintext_token.as_bytes());
    let repo = DeployHookRepository::new(db);
    let Some(hook) = repo.lookup_active_by_token_sha256(instance_id, &digest)? else {
        return Err(PlatformError::new(
            ErrorCode::ResourceNotFound,
            "deploy hook not found or revoked",
        ));
    };
    let now = wall_time_ms();
    limiter.check_and_record(&hook.id, hook.rate_limit_per_min, now)?;

    let new_build_uuid = format!("bld_{}", uuid::Uuid::now_v7());
    let triggered = repo.trigger_or_dedupe_build(
        instance_id,
        &digest,
        &new_build_uuid,
        connection_id,
        commit_oid,
        now,
    )?;
    Ok(TriggerDeployHookOutcome {
        hook,
        job: triggered.job,
        deduplicated: triggered.deduplicated,
    })
}

/// Scrub any `/deploy-hooks/<token>` path segment before writing access/diagnostic logs.
#[must_use]
pub fn scrub_deploy_hook_path(path: &str) -> String {
    if let Some(prefix_idx) = path.find("/deploy-hooks/") {
        let prefix = &path[..prefix_idx + "/deploy-hooks/".len()];
        return format!("{prefix}[REDACTED]");
    }
    path.to_owned()
}
