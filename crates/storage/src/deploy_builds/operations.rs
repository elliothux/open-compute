//! P29.1 durable deploy operations for idempotent retry and provable-only cleanup.

use super::model::{
    CreatedResourceRecord, DeployOperationRecord, DeployOperationState, NewDeployOperation,
};
use super::{
    collect_rows, db_error, invalid_state, normalize_limit, not_found, validate_non_empty,
    validate_non_negative_ms, validate_oid, validate_subdir,
};
use crate::control_db::ControlDb;
use crate::worker_repository::{require_instance, validate_worker_name};
use open_compute_core::{ErrorCode, InstanceId, PlatformError, VersionId};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

/// SQLite repository for durable P29.1 deploy operations.
#[derive(Clone, Copy, Debug)]
pub struct DeployOperationRepository<'a> {
    db: &'a ControlDb,
}

impl<'a> DeployOperationRepository<'a> {
    /// Sentinel `error_code` held while `state = 'running'` fences active cleanup against retries.
    pub const CLEANUP_IN_PROGRESS_ERROR_CODE: &'static str = "CLEANUP_IN_PROGRESS";

    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Idempotently create or resume a deploy operation for `(operation_id, source_url, commit_oid, subdir, script_name)`.
    pub fn begin_or_resume(
        &self,
        input: NewDeployOperation<'_>,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(input.operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_empty(input.source_url, 2048, "Deploy source URL is invalid")?;
        validate_oid(input.commit_oid)?;
        validate_subdir(input.subdir)?;
        validate_worker_name(input.script_name)?;
        validate_non_negative_ms(input.now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            if let Some(existing) = read_operation(tx, input.operation_id)? {
                if existing.instance_id != input.instance_id
                    || existing.source_url != input.source_url
                    || existing.commit_oid != input.commit_oid
                    || existing.subdir != input.subdir
                    || existing.script_name != input.script_name
                {
                    return Err(PlatformError::new(
                        ErrorCode::IdempotencyConflict,
                        "Deploy operation ID was reused with different inputs",
                    ));
                }
                return Ok(existing);
            }
            tx.execute(
                "INSERT INTO deploy_operations
                 (operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                  state, created_resources_json, version_id, error_code, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'planned', '[]', NULL, NULL, ?7, ?7)",
                params![
                    input.operation_id,
                    input.instance_id,
                    input.source_url,
                    input.commit_oid,
                    input.subdir,
                    input.script_name,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            read_operation(tx, input.operation_id)?
                .ok_or_else(|| not_found("Deploy operation was not found"))
        })
    }

    /// Fetch one deploy operation scoped to `instance_id`.
    pub fn get(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
    ) -> Result<Option<DeployOperationRecord>, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let record = read_operation(conn, operation_id)?;
            Ok(record.filter(|item| item.instance_id == instance_id))
        })
    }

    /// List recent deploy operations for an instance ordered newest first.
    pub fn list(
        &self,
        instance_id: InstanceId,
        limit: usize,
    ) -> Result<Vec<DeployOperationRecord>, PlatformError> {
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                            state, created_resources_json, version_id, error_code,
                            created_at_ms, updated_at_ms
                     FROM deploy_operations
                     WHERE instance_id = ?1
                     ORDER BY created_at_ms DESC, operation_id DESC
                     LIMIT ?2",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, limit], map_operation)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// List recent deploy operations for one Worker script name ordered newest first.
    pub fn list_for_script(
        &self,
        instance_id: InstanceId,
        script_name: &str,
        limit: usize,
    ) -> Result<Vec<DeployOperationRecord>, PlatformError> {
        validate_worker_name(script_name)?;
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                            state, created_resources_json, version_id, error_code,
                            created_at_ms, updated_at_ms
                     FROM deploy_operations
                     WHERE instance_id = ?1 AND script_name = ?2
                     ORDER BY created_at_ms DESC, operation_id DESC
                     LIMIT ?3",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, script_name, limit], map_operation)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// List all deploy operations currently stranded in `running` for exclusive startup reconciliation.
    pub fn list_running(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<DeployOperationRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                            state, created_resources_json, version_id, error_code,
                            created_at_ms, updated_at_ms
                     FROM deploy_operations
                     WHERE instance_id = ?1 AND state = 'running'
                     ORDER BY updated_at_ms ASC, operation_id ASC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id], map_operation)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// List eligible stale failed deploy operations with created resources before applying `LIMIT`.
    pub fn list_stale_failed_cleanup_candidates(
        &self,
        instance_id: InstanceId,
        cutoff_ms: i64,
        limit: usize,
    ) -> Result<Vec<DeployOperationRecord>, PlatformError> {
        validate_non_negative_ms(cutoff_ms)?;
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                            state, created_resources_json, version_id, error_code,
                            created_at_ms, updated_at_ms
                     FROM deploy_operations
                     WHERE instance_id = ?1
                       AND state = 'failed'
                       AND version_id IS NULL
                       AND created_resources_json != '[]'
                       AND updated_at_ms <= ?2
                     ORDER BY updated_at_ms ASC, operation_id ASC
                     LIMIT ?3",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, cutoff_ms, limit], map_operation)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Record a created resource on an active deploy operation idempotently by `(kind, resource_id)`.
    pub fn record_created_resource(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        resource: &CreatedResourceRecord,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_empty(&resource.kind, 64, "Created resource kind is invalid")?;
        validate_non_empty(&resource.resource_id, 128, "Created resource ID is invalid")?;
        validate_non_empty(&resource.name, 128, "Created resource name is invalid")?;
        validate_non_negative_ms(now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let mut record = require_operation(tx, instance_id, operation_id)?;
            if !matches!(
                record.state,
                DeployOperationState::Planned | DeployOperationState::Running
            ) {
                return Err(invalid_state(
                    "Deploy operation cannot record new resources in its current state",
                ));
            }
            if !record.created_resources.iter().any(|existing| {
                existing.kind == resource.kind && existing.resource_id == resource.resource_id
            }) {
                record.created_resources.push(resource.clone());
            }
            let encoded =
                serde_json::to_string(&record.created_resources).map_err(|_| db_error())?;
            tx.execute(
                "UPDATE deploy_operations
                 SET created_resources_json = ?3, updated_at_ms = ?4
                 WHERE operation_id = ?1 AND instance_id = ?2",
                params![operation_id, instance_id, encoded, now_ms],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Atomically claim a `planned` or retried `failed` deploy operation into `running`.
    ///
    /// Rejects operations that are already `running` so concurrent retries cannot execute
    /// the same operation twice.
    pub fn mark_running(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            match record.state {
                DeployOperationState::Planned | DeployOperationState::Failed => {}
                DeployOperationState::Running => {
                    return Err(PlatformError::new(
                        ErrorCode::IdempotencyConflict,
                        "Deploy operation is already running",
                    ));
                }
                DeployOperationState::Succeeded | DeployOperationState::CleanedUp => {
                    return Err(invalid_state(
                        "Deploy operation cannot transition to running from its current state",
                    ));
                }
            }
            let updated = tx
                .execute(
                    "UPDATE deploy_operations
                     SET state = 'running', error_code = NULL, updated_at_ms = ?3
                     WHERE operation_id = ?1 AND instance_id = ?2
                       AND state IN ('planned', 'failed')",
                    params![operation_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deploy operation is already running",
                ));
            }
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Durably persist the created Worker `version_id` on an active `running` operation
    /// before production promotion so retries reconcile the pointer instead of re-creating versions.
    pub fn record_version_id(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        version_id: VersionId,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if record.version_id == Some(version_id) {
                return Ok(record);
            }
            if record.version_id.is_some() {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deploy operation already recorded a different version ID",
                ));
            }
            if record.state != DeployOperationState::Running {
                return Err(invalid_state(
                    "Deploy operation must be running to record its version ID",
                ));
            }
            tx.execute(
                "UPDATE deploy_operations
                 SET version_id = ?3, updated_at_ms = ?4
                 WHERE operation_id = ?1 AND instance_id = ?2 AND state = 'running' AND version_id IS NULL",
                params![operation_id, instance_id, version_id, now_ms],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Transition a `planned` or `running` deploy operation to `succeeded` with its published version ID.
    pub fn mark_succeeded(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        version_id: VersionId,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if record.state == DeployOperationState::Succeeded
                && record.version_id == Some(version_id)
            {
                return Ok(record);
            }
            if !matches!(
                record.state,
                DeployOperationState::Planned | DeployOperationState::Running
            ) {
                return Err(invalid_state(
                    "Deploy operation cannot succeed from its current state",
                ));
            }
            tx.execute(
                "UPDATE deploy_operations
                 SET state = 'succeeded', version_id = ?3, error_code = NULL, updated_at_ms = ?4
                 WHERE operation_id = ?1 AND instance_id = ?2",
                params![operation_id, instance_id, version_id, now_ms],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Transition an active deploy operation to `failed` with a stable error code.
    pub fn mark_failed(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        error_code: &str,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_empty(error_code, 128, "Deploy error code is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if !matches!(
                record.state,
                DeployOperationState::Planned
                    | DeployOperationState::Running
                    | DeployOperationState::Failed
            ) {
                return Err(invalid_state(
                    "Deploy operation cannot fail from its current state",
                ));
            }
            tx.execute(
                "UPDATE deploy_operations
                 SET state = 'failed', error_code = ?3, updated_at_ms = ?4
                 WHERE operation_id = ?1 AND instance_id = ?2",
                params![operation_id, instance_id, error_code, now_ms],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Atomically fence a `failed` deploy operation for cleanup so concurrent retries and
    /// duplicate cleanup requests cannot run simultaneously.
    ///
    /// Returns the operation record along with its prior `error_code` (so [`Self::abort_cleanup`]
    /// can restore it if resource deletion does not complete). Already `cleaned_up` operations
    /// return `Ok((record, None))` without modifying state.
    pub fn begin_cleanup(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        now_ms: i64,
    ) -> Result<(DeployOperationRecord, Option<String>), PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if record.state == DeployOperationState::CleanedUp {
                return Ok((record, None));
            }
            if record.state == DeployOperationState::Running
                && record.error_code.as_deref() == Some(Self::CLEANUP_IN_PROGRESS_ERROR_CODE)
            {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deploy operation cleanup is already in progress",
                ));
            }
            if record.state != DeployOperationState::Failed {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "only failed deploy operations can be cleaned up",
                ));
            }
            let prior_error_code = record.error_code;
            let updated = tx
                .execute(
                    "UPDATE deploy_operations
                     SET state = 'running', error_code = ?3, updated_at_ms = ?4
                     WHERE operation_id = ?1 AND instance_id = ?2 AND state = 'failed'",
                    params![
                        operation_id,
                        instance_id,
                        Self::CLEANUP_IN_PROGRESS_ERROR_CODE,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deploy operation cleanup is already in progress",
                ));
            }
            let fenced = require_operation(tx, instance_id, operation_id)?;
            Ok((fenced, prior_error_code))
        })
    }

    /// Release an active cleanup fence back to `failed`, restoring `restore_error_code`.
    pub fn abort_cleanup(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        restore_error_code: &str,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_empty(restore_error_code, 128, "Deploy error code is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if record.state != DeployOperationState::Running
                || record.error_code.as_deref() != Some(Self::CLEANUP_IN_PROGRESS_ERROR_CODE)
            {
                return Err(invalid_state(
                    "Deploy operation does not hold an active cleanup fence",
                ));
            }
            tx.execute(
                "UPDATE deploy_operations
                 SET state = 'failed', error_code = ?3, updated_at_ms = ?4
                 WHERE operation_id = ?1 AND instance_id = ?2
                   AND state = 'running' AND error_code = ?5",
                params![
                    operation_id,
                    instance_id,
                    restore_error_code,
                    now_ms,
                    Self::CLEANUP_IN_PROGRESS_ERROR_CODE,
                ],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }

    /// Mark a failed or cleanup-fenced deploy operation as `cleaned_up` after provably created
    /// resources were removed.
    pub fn mark_cleaned_up(
        &self,
        instance_id: InstanceId,
        operation_id: &str,
        now_ms: i64,
    ) -> Result<DeployOperationRecord, PlatformError> {
        validate_non_empty(operation_id, 128, "Deploy operation ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let record = require_operation(tx, instance_id, operation_id)?;
            if record.state == DeployOperationState::CleanedUp {
                return Ok(record);
            }
            let holds_cleanup_fence = record.state == DeployOperationState::Running
                && record.error_code.as_deref() == Some(Self::CLEANUP_IN_PROGRESS_ERROR_CODE);
            if record.state != DeployOperationState::Failed && !holds_cleanup_fence {
                return Err(invalid_state(
                    "Only failed deploy operations can be marked cleaned up",
                ));
            }
            tx.execute(
                "UPDATE deploy_operations
                 SET state = 'cleaned_up',
                     error_code = CASE WHEN error_code = ?4 THEN NULL ELSE error_code END,
                     updated_at_ms = ?3
                 WHERE operation_id = ?1 AND instance_id = ?2",
                params![
                    operation_id,
                    instance_id,
                    now_ms,
                    Self::CLEANUP_IN_PROGRESS_ERROR_CODE,
                ],
            )
            .map_err(|_| db_error())?;
            require_operation(tx, instance_id, operation_id)
        })
    }
}

fn require_operation(
    conn: &Connection,
    instance_id: InstanceId,
    operation_id: &str,
) -> Result<DeployOperationRecord, PlatformError> {
    read_operation(conn, operation_id)?
        .filter(|record| record.instance_id == instance_id)
        .ok_or_else(|| not_found("Deploy operation was not found"))
}

fn read_operation(
    conn: &Connection,
    operation_id: &str,
) -> Result<Option<DeployOperationRecord>, PlatformError> {
    conn.query_row(
        "SELECT operation_id, instance_id, source_url, commit_oid, subdir, script_name,
                state, created_resources_json, version_id, error_code,
                created_at_ms, updated_at_ms
         FROM deploy_operations
         WHERE operation_id = ?1",
        [operation_id],
        map_operation,
    )
    .optional()
    .map_err(|_| db_error())
}

fn map_operation(row: &Row<'_>) -> rusqlite::Result<DeployOperationRecord> {
    let state_raw: String = row.get(6)?;
    let state = DeployOperationState::parse(&state_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let resources_raw: String = row.get(7)?;
    let created_resources: Vec<CreatedResourceRecord> = serde_json::from_str(&resources_raw)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(DeployOperationRecord {
        operation_id: row.get(0)?,
        instance_id: row.get(1)?,
        source_url: row.get(2)?,
        commit_oid: row.get(3)?,
        subdir: row.get(4)?,
        script_name: row.get(5)?,
        state,
        created_resources,
        version_id: row.get(8)?,
        error_code: row.get(9)?,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}
