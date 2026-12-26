//! P29.2 Deploy Hooks repository with SHA-256 token digests and queued/initializing build deduplication.

use super::builds::{map_build_job, require_build_job};
use super::model::{DeployHookRecord, HookTriggerResult, NewDeployHook};
use super::{
    collect_rows, db_error, invalid_state, not_found, validate_branch_or_ref, validate_non_empty,
    validate_non_negative_ms, validate_oid, validate_sha256_hex,
};
use crate::control_db::ControlDb;
use crate::worker_repository::require_instance;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, WorkerId};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

/// SQLite repository for Deploy Hooks (storing only SHA-256 token digests).
#[derive(Clone, Copy, Debug)]
pub struct DeployHookRepository<'a> {
    db: &'a ControlDb,
}

impl<'a> DeployHookRepository<'a> {
    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Create a Deploy Hook storing only the pre-hashed SHA-256 hex token digest.
    pub fn create(&self, input: NewDeployHook<'_>) -> Result<DeployHookRecord, PlatformError> {
        validate_non_empty(input.id, 128, "Deploy hook ID is invalid")?;
        validate_non_empty(input.name, 128, "Deploy hook name is invalid")?;
        validate_branch_or_ref(input.branch)?;
        validate_sha256_hex(input.token_sha256)?;
        validate_non_negative_ms(input.now_ms)?;
        if !(1..=10_000).contains(&input.rate_limit_per_min) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Deploy hook rate_limit_per_min must be between 1 and 10000",
            ));
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            tx.execute(
                "INSERT INTO deploy_hooks
                 (id, instance_id, worker_id, name, branch, token_sha256,
                  rate_limit_per_min, created_at_ms, revoked_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
                params![
                    input.id,
                    input.instance_id,
                    input.worker_id,
                    input.name,
                    input.branch,
                    input.token_sha256,
                    input.rate_limit_per_min,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            require_hook(tx, input.instance_id, input.id)
        })
    }

    /// Fetch one Deploy Hook by ID scoped to `instance_id`.
    pub fn get(
        &self,
        instance_id: InstanceId,
        hook_id: &str,
    ) -> Result<Option<DeployHookRecord>, PlatformError> {
        validate_non_empty(hook_id, 128, "Deploy hook ID is invalid")?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            read_hook(conn, instance_id, hook_id)
        })
    }

    /// List all Deploy Hooks in an instance ordered newest first.
    pub fn list(&self, instance_id: InstanceId) -> Result<Vec<DeployHookRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, name, branch, token_sha256,
                            rate_limit_per_min, created_at_ms, revoked_at_ms
                     FROM deploy_hooks
                     WHERE instance_id = ?1
                     ORDER BY created_at_ms DESC, id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([instance_id], map_hook)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// List Deploy Hooks for one Worker ordered newest first.
    pub fn list_for_worker(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<DeployHookRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, name, branch, token_sha256,
                            rate_limit_per_min, created_at_ms, revoked_at_ms
                     FROM deploy_hooks
                     WHERE instance_id = ?1 AND worker_id = ?2
                     ORDER BY created_at_ms DESC, id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, worker_id], map_hook)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Resolve an active (non-revoked) Deploy Hook by SHA-256 hex digest of its secret token.
    pub fn lookup_active_by_token_sha256(
        &self,
        instance_id: InstanceId,
        token_sha256: &str,
    ) -> Result<Option<DeployHookRecord>, PlatformError> {
        validate_sha256_hex(token_sha256)?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            lookup_active_hook_conn(conn, instance_id, token_sha256)
        })
    }

    /// Rotate an active Deploy Hook's token digest. Fails if the hook is missing or revoked.
    pub fn rotate_token_sha256(
        &self,
        instance_id: InstanceId,
        hook_id: &str,
        new_token_sha256: &str,
    ) -> Result<DeployHookRecord, PlatformError> {
        validate_non_empty(hook_id, 128, "Deploy hook ID is invalid")?;
        validate_sha256_hex(new_token_sha256)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let existing = require_hook(tx, instance_id, hook_id)?;
            if existing.revoked_at_ms.is_some() {
                return Err(invalid_state("Revoked deploy hook cannot be rotated"));
            }
            tx.execute(
                "UPDATE deploy_hooks
                 SET token_sha256 = ?3
                 WHERE id = ?1 AND instance_id = ?2 AND revoked_at_ms IS NULL",
                params![hook_id, instance_id, new_token_sha256],
            )
            .map_err(|_| db_error())?;
            require_hook(tx, instance_id, hook_id)
        })
    }

    /// Revoke a Deploy Hook idempotently.
    pub fn revoke(
        &self,
        instance_id: InstanceId,
        hook_id: &str,
        now_ms: i64,
    ) -> Result<DeployHookRecord, PlatformError> {
        validate_non_empty(hook_id, 128, "Deploy hook ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let existing = require_hook(tx, instance_id, hook_id)?;
            if existing.revoked_at_ms.is_none() {
                tx.execute(
                    "UPDATE deploy_hooks
                     SET revoked_at_ms = ?3
                     WHERE id = ?1 AND instance_id = ?2 AND revoked_at_ms IS NULL",
                    params![hook_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            }
            require_hook(tx, instance_id, hook_id)
        })
    }

    /// Atomically trigger a Deploy Hook build or return the existing `queued`/`initializing` build UUID.
    ///
    /// Once the previous job advances to `running`, `succeeded`, `failed`, or `canceled`,
    /// a subsequent trigger enqueues a new `queued` build job.
    pub fn trigger_or_dedupe_build(
        &self,
        instance_id: InstanceId,
        token_sha256: &str,
        new_build_uuid: &str,
        connection_id: Option<&str>,
        commit_oid: Option<&str>,
        now_ms: i64,
    ) -> Result<HookTriggerResult, PlatformError> {
        validate_sha256_hex(token_sha256)?;
        validate_non_empty(new_build_uuid, 128, "Build UUID is invalid")?;
        if let Some(connection_id) = connection_id {
            validate_non_empty(connection_id, 128, "Build connection ID is invalid")?;
        }
        if let Some(commit_oid) = commit_oid {
            validate_oid(commit_oid)?;
        }
        validate_non_negative_ms(now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let hook = lookup_active_hook_conn(tx, instance_id, token_sha256)?
                .ok_or_else(|| not_found("Active deploy hook was not found"))?;
            let existing = tx
                .query_row(
                    "SELECT build_uuid, instance_id, connection_id, hook_id, worker_id,
                            trigger_kind, commit_oid, branch, status, lease_owner,
                            lease_expires_at_ms, version_id, preview_route_id,
                            log_artifact_sha256, error_code, created_at_ms, updated_at_ms
                     FROM build_jobs
                     WHERE instance_id = ?1 AND hook_id = ?2
                       AND status IN ('queued', 'initializing')
                     ORDER BY created_at_ms ASC, build_uuid ASC
                     LIMIT 1",
                    params![instance_id, hook.id],
                    map_build_job,
                )
                .optional()
                .map_err(|_| db_error())?;
            if let Some(job) = existing {
                return Ok(HookTriggerResult {
                    job,
                    deduplicated: true,
                });
            }
            tx.execute(
                "INSERT INTO build_jobs
                 (build_uuid, instance_id, connection_id, hook_id, worker_id, trigger_kind,
                  commit_oid, branch, status, lease_owner, lease_expires_at_ms, version_id,
                  preview_route_id, log_artifact_sha256, error_code, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'hook', ?6, ?7, 'queued', NULL, NULL, NULL,
                         NULL, NULL, NULL, ?8, ?8)",
                params![
                    new_build_uuid,
                    instance_id,
                    connection_id,
                    hook.id,
                    hook.worker_id,
                    commit_oid,
                    hook.branch,
                    now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            let job = require_build_job(tx, instance_id, new_build_uuid)?;
            Ok(HookTriggerResult {
                job,
                deduplicated: false,
            })
        })
    }
}

fn require_hook(
    conn: &Connection,
    instance_id: InstanceId,
    hook_id: &str,
) -> Result<DeployHookRecord, PlatformError> {
    read_hook(conn, instance_id, hook_id)?.ok_or_else(|| not_found("Deploy hook was not found"))
}

fn read_hook(
    conn: &Connection,
    instance_id: InstanceId,
    hook_id: &str,
) -> Result<Option<DeployHookRecord>, PlatformError> {
    conn.query_row(
        "SELECT id, instance_id, worker_id, name, branch, token_sha256,
                rate_limit_per_min, created_at_ms, revoked_at_ms
         FROM deploy_hooks
         WHERE id = ?1 AND instance_id = ?2",
        params![hook_id, instance_id],
        map_hook,
    )
    .optional()
    .map_err(|_| db_error())
}

fn lookup_active_hook_conn(
    conn: &Connection,
    instance_id: InstanceId,
    token_sha256: &str,
) -> Result<Option<DeployHookRecord>, PlatformError> {
    conn.query_row(
        "SELECT id, instance_id, worker_id, name, branch, token_sha256,
                rate_limit_per_min, created_at_ms, revoked_at_ms
         FROM deploy_hooks
         WHERE instance_id = ?1 AND token_sha256 = ?2 AND revoked_at_ms IS NULL",
        params![instance_id, token_sha256],
        map_hook,
    )
    .optional()
    .map_err(|_| db_error())
}

fn map_hook(row: &Row<'_>) -> rusqlite::Result<DeployHookRecord> {
    Ok(DeployHookRecord {
        id: row.get(0)?,
        instance_id: row.get(1)?,
        worker_id: row.get(2)?,
        name: row.get(3)?,
        branch: row.get(4)?,
        token_sha256: row.get(5)?,
        rate_limit_per_min: row.get(6)?,
        created_at_ms: row.get(7)?,
        revoked_at_ms: row.get(8)?,
    })
}
