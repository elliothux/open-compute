//! P29.2 durable Artifacts push intents, transactional outbox events, and startup reconciliation.

use super::model::{
    ArtifactOutboxEventRecord, ArtifactPushIntentRecord, NewBuildJob, NewOutboxEvent,
    NewPushIntent, OutboxEventState, OutboxTargetKind, PendingIntentResolution,
    PushIntentReconcileSummary, PushIntentState,
};
use super::{
    collect_rows, db_error, invalid_state, normalize_limit, not_found, validate_branch_or_ref,
    validate_non_empty, validate_non_negative_ms, validate_oid,
};
use crate::control_db::ControlDb;
use crate::worker_repository::require_instance;
use open_compute_core::{ArtifactRepoId, ErrorCode, InstanceId, PlatformError};
use rusqlite::{Connection, OptionalExtension as _, Row, Transaction, params};

/// SQLite repository for durable Artifacts push intents and transactional outbox events.
#[derive(Clone, Copy, Debug)]
pub struct ArtifactPushRepository<'a> {
    db: &'a ControlDb,
}

impl<'a> ArtifactPushRepository<'a> {
    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Persist a `pending` push intent BEFORE updating the bare Git repository.
    ///
    /// Rejects new pushes on `(repo_id, ref_name)` while that ref has a `paused` intent.
    pub fn record_pending_intent(
        &self,
        input: NewPushIntent<'_>,
    ) -> Result<ArtifactPushIntentRecord, PlatformError> {
        validate_non_empty(input.id, 128, "Push intent ID is invalid")?;
        validate_branch_or_ref(input.ref_name)?;
        validate_oid(input.old_oid)?;
        validate_oid(input.new_oid)?;
        validate_non_negative_ms(input.now_ms)?;
        if input.repo_generation < 1 {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Repository generation must be positive",
            ));
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            if ref_has_paused_intent(tx, input.instance_id, input.repo_id, input.ref_name)? {
                return Err(invalid_state(
                    "Artifact repository ref is paused pending reconciliation",
                ));
            }
            tx.execute(
                "INSERT INTO artifact_push_intents
                 (id, instance_id, repo_id, repo_generation, ref_name, old_oid, new_oid,
                  state, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)",
                params![
                    input.id,
                    input.instance_id,
                    input.repo_id,
                    input.repo_generation,
                    input.ref_name,
                    input.old_oid,
                    input.new_oid,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            require_intent(tx, input.instance_id, input.id)
        })
    }

    /// Atomically commit a `pending` push intent and enqueue outbox events in one SQLite transaction.
    pub fn commit_intent_with_outbox(
        &self,
        instance_id: InstanceId,
        intent_id: &str,
        events: &[NewOutboxEvent<'_>],
        now_ms: i64,
    ) -> Result<(ArtifactPushIntentRecord, Vec<ArtifactOutboxEventRecord>), PlatformError> {
        validate_non_empty(intent_id, 128, "Push intent ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        for event in events {
            validate_non_empty(event.event_id, 128, "Outbox event ID is invalid")?;
            validate_non_empty(event.target_ref, 256, "Outbox target reference is invalid")?;
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            commit_intent_tx(tx, instance_id, intent_id, events, now_ms)
        })
    }

    /// Mark a `pending` push intent as `paused` when the bare-repo update outcome cannot be proven.
    pub fn pause_intent(
        &self,
        instance_id: InstanceId,
        intent_id: &str,
        now_ms: i64,
    ) -> Result<ArtifactPushIntentRecord, PlatformError> {
        validate_non_empty(intent_id, 128, "Push intent ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            pause_intent_tx(tx, instance_id, intent_id, now_ms)
        })
    }

    /// List all `pending` push intents for an instance in oldest-first order.
    pub fn list_pending_intents(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<ArtifactPushIntentRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, repo_id, repo_generation, ref_name,
                            old_oid, new_oid, state, created_at_ms, updated_at_ms
                     FROM artifact_push_intents
                     WHERE instance_id = ?1 AND state = 'pending'
                     ORDER BY created_at_ms ASC, id ASC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([instance_id], map_intent)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Return whether `(repo_id, ref_name)` currently has any `paused` intent blocking new deploys.
    pub fn is_ref_paused(
        &self,
        instance_id: InstanceId,
        repo_id: ArtifactRepoId,
        ref_name: &str,
    ) -> Result<bool, PlatformError> {
        validate_branch_or_ref(ref_name)?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            ref_has_paused_intent(conn, instance_id, repo_id, ref_name)
        })
    }

    /// Clear `paused` intents on `(repo_id, ref_name)` after operator verification, returning cleared count.
    pub fn resume_paused_ref(
        &self,
        instance_id: InstanceId,
        repo_id: ArtifactRepoId,
        ref_name: &str,
        now_ms: i64,
    ) -> Result<usize, PlatformError> {
        validate_branch_or_ref(ref_name)?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            tx.execute(
                "DELETE FROM artifact_push_intents
                 WHERE instance_id = ?1 AND repo_id = ?2 AND ref_name = ?3 AND state = 'paused'",
                params![instance_id, repo_id, ref_name],
            )
            .map_err(|_| db_error())
        })
    }

    /// Reconcile all `pending` push intents on startup using a caller-supplied bare-repo probe.
    ///
    /// Probes run outside the SQLite write transaction so bare-repo inspection never blocks DB writers.
    pub fn reconcile_pending_intents<F>(
        &self,
        instance_id: InstanceId,
        now_ms: i64,
        mut resolver: F,
    ) -> Result<PushIntentReconcileSummary, PlatformError>
    where
        F: FnMut(&ArtifactPushIntentRecord) -> PendingIntentResolution,
    {
        validate_non_negative_ms(now_ms)?;
        let pending = self.list_pending_intents(instance_id)?;
        let mut summary = PushIntentReconcileSummary::default();
        for intent in pending {
            let decision = resolver(&intent);
            match decision {
                PendingIntentResolution::CommitWithOutbox(owned_events) => {
                    let borrowed: Vec<NewOutboxEvent<'_>> = owned_events
                        .iter()
                        .map(|event| NewOutboxEvent {
                            event_id: &event.event_id,
                            target_kind: event.target_kind,
                            target_ref: &event.target_ref,
                            payload_json: &event.payload_json,
                        })
                        .collect();
                    let (committed, _) =
                        self.commit_intent_with_outbox(instance_id, &intent.id, &borrowed, now_ms)?;
                    summary.committed_intents.push(committed);
                }
                PendingIntentResolution::Pause => {
                    let paused = self.pause_intent(instance_id, &intent.id, now_ms)?;
                    summary.paused_intents.push(paused);
                }
            }
        }
        Ok(summary)
    }

    /// List due `pending` outbox events ready for delivery at `now_ms`.
    pub fn list_due_outbox_events(
        &self,
        instance_id: InstanceId,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<ArtifactOutboxEventRecord>, PlatformError> {
        validate_non_negative_ms(now_ms)?;
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT event_id, instance_id, push_intent_id, target_kind, target_ref,
                            payload_json, state, attempts, next_retry_at_ms,
                            created_at_ms, updated_at_ms
                     FROM artifact_outbox_events
                     WHERE instance_id = ?1 AND state = 'pending' AND next_retry_at_ms <= ?2
                     ORDER BY next_retry_at_ms ASC, created_at_ms ASC, event_id ASC
                     LIMIT ?3",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, now_ms, limit], map_outbox_event)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Atomically verify that a `build` outbox event is still `pending`, mark it `delivered`,
    /// and enqueue the corresponding build job inside one immediate SQLite transaction.
    ///
    /// Returns `Ok(true)` if the event transitioned from `pending` to `delivered`, or `Ok(false)`
    /// if the event was already delivered or dead-lettered (inserting zero job rows).
    pub fn enqueue_build_job_from_outbox_event(
        &self,
        instance_id: InstanceId,
        event_id: &str,
        job: NewBuildJob<'_>,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        validate_non_empty(event_id, 128, "Outbox event ID is invalid")?;
        validate_non_empty(job.build_uuid, 128, "Build UUID is invalid")?;
        if let Some(connection_id) = job.connection_id {
            validate_non_empty(connection_id, 128, "Build connection ID is invalid")?;
        }
        if let Some(hook_id) = job.hook_id {
            validate_non_empty(hook_id, 128, "Deploy hook ID is invalid")?;
        }
        if let Some(commit_oid) = job.commit_oid {
            validate_oid(commit_oid)?;
        }
        validate_branch_or_ref(job.branch)?;
        validate_non_negative_ms(now_ms)?;
        validate_non_negative_ms(job.now_ms)?;
        if job.instance_id != instance_id {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Build job instance does not match outbox event instance",
            ));
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE artifact_outbox_events
                     SET state = 'delivered', updated_at_ms = ?3
                     WHERE event_id = ?1 AND instance_id = ?2
                       AND target_kind = 'build' AND state = 'pending'",
                    params![event_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Ok(false);
            }
            tx.execute(
                "INSERT OR IGNORE INTO build_jobs
                 (build_uuid, instance_id, connection_id, hook_id, worker_id, trigger_kind,
                  commit_oid, branch, status, lease_owner, lease_expires_at_ms, version_id,
                  preview_route_id, log_artifact_sha256, error_code, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', NULL, NULL, NULL,
                         NULL, NULL, NULL, ?9, ?9)",
                params![
                    job.build_uuid,
                    job.instance_id,
                    job.connection_id,
                    job.hook_id,
                    job.worker_id,
                    job.trigger_kind.as_str(),
                    job.commit_oid,
                    job.branch,
                    job.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            Ok(true)
        })
    }

    /// Mark an outbox event as `delivered` idempotently. Returns `true` if newly transitioned.
    pub fn mark_outbox_delivered(
        &self,
        instance_id: InstanceId,
        event_id: &str,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        validate_non_empty(event_id, 128, "Outbox event ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE artifact_outbox_events
                     SET state = 'delivered', updated_at_ms = ?3
                     WHERE event_id = ?1 AND instance_id = ?2 AND state = 'pending'",
                    params![event_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            Ok(updated > 0)
        })
    }

    /// Supersede pending `build` outbox events from push intents older than `delete_intent_id`
    /// on `(repo_id, ref_name)` so a branch deletion prevents stale queued pushes from recreating previews.
    pub fn cancel_pending_build_outbox_for_ref(
        &self,
        instance_id: InstanceId,
        repo_id: ArtifactRepoId,
        ref_name: &str,
        delete_intent_id: &str,
        delete_created_at_ms: i64,
        now_ms: i64,
    ) -> Result<usize, PlatformError> {
        validate_branch_or_ref(ref_name)?;
        validate_non_empty(delete_intent_id, 128, "Push intent ID is invalid")?;
        validate_non_negative_ms(delete_created_at_ms)?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            tx.execute(
                "UPDATE artifact_outbox_events
                 SET state = 'delivered', updated_at_ms = ?4
                 WHERE instance_id = ?1
                   AND state = 'pending'
                   AND target_kind = 'build'
                   AND push_intent_id IN (
                       SELECT id FROM artifact_push_intents
                       WHERE instance_id = ?1
                         AND repo_id = ?2
                         AND ref_name = ?3
                         AND id != ?5
                         AND (created_at_ms < ?6 OR (created_at_ms = ?6 AND id < ?5))
                   )",
                params![
                    instance_id,
                    repo_id,
                    ref_name,
                    now_ms,
                    delete_intent_id,
                    delete_created_at_ms,
                ],
            )
            .map_err(|_| db_error())
        })
    }

    /// Record a bounded delivery failure; transitions to `dead_letter` once `attempts >= max_attempts`.
    pub fn record_outbox_failure(
        &self,
        instance_id: InstanceId,
        event_id: &str,
        max_attempts: i64,
        next_retry_at_ms: i64,
        now_ms: i64,
    ) -> Result<ArtifactOutboxEventRecord, PlatformError> {
        validate_non_empty(event_id, 128, "Outbox event ID is invalid")?;
        validate_non_negative_ms(next_retry_at_ms)?;
        validate_non_negative_ms(now_ms)?;
        if max_attempts < 1 {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Outbox max_attempts must be at least 1",
            ));
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let existing = require_outbox_event(tx, instance_id, event_id)?;
            if existing.state != OutboxEventState::Pending {
                return Ok(existing);
            }
            let next_attempts = existing.attempts.saturating_add(1);
            let next_state = if next_attempts >= max_attempts {
                "dead_letter"
            } else {
                "pending"
            };
            tx.execute(
                "UPDATE artifact_outbox_events
                 SET attempts = ?3, state = ?4, next_retry_at_ms = ?5, updated_at_ms = ?6
                 WHERE event_id = ?1 AND instance_id = ?2 AND state = 'pending'",
                params![
                    event_id,
                    instance_id,
                    next_attempts,
                    next_state,
                    next_retry_at_ms,
                    now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            require_outbox_event(tx, instance_id, event_id)
        })
    }
}

fn commit_intent_tx(
    tx: &Transaction<'_>,
    instance_id: InstanceId,
    intent_id: &str,
    events: &[NewOutboxEvent<'_>],
    now_ms: i64,
) -> Result<(ArtifactPushIntentRecord, Vec<ArtifactOutboxEventRecord>), PlatformError> {
    let existing = require_intent(tx, instance_id, intent_id)?;
    if existing.state == PushIntentState::Paused {
        return Err(invalid_state(
            "Paused push intent cannot be committed without reconciliation",
        ));
    }
    if existing.state == PushIntentState::Pending {
        tx.execute(
            "UPDATE artifact_push_intents
             SET state = 'committed', updated_at_ms = ?3
             WHERE id = ?1 AND instance_id = ?2 AND state = 'pending'",
            params![intent_id, instance_id, now_ms],
        )
        .map_err(|_| db_error())?;
        tx.execute(
            "UPDATE artifact_repositories
             SET last_push_at_ms = ?2, updated_at_ms = ?2
             WHERE id = ?1 AND state = 'ready'",
            params![existing.repo_id, now_ms],
        )
        .map_err(|_| db_error())?;
    }
    for event in events {
        tx.execute(
            "INSERT OR IGNORE INTO artifact_outbox_events
             (event_id, instance_id, push_intent_id, target_kind, target_ref, payload_json,
              state, attempts, next_retry_at_ms, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0, ?7, ?7, ?7)",
            params![
                event.event_id,
                instance_id,
                intent_id,
                event.target_kind.as_str(),
                event.target_ref,
                event.payload_json,
                now_ms,
            ],
        )
        .map_err(|_| db_error())?;
    }
    let committed = require_intent(tx, instance_id, intent_id)?;
    let outbox = list_intent_outbox(tx, instance_id, intent_id)?;
    Ok((committed, outbox))
}

fn pause_intent_tx(
    tx: &Transaction<'_>,
    instance_id: InstanceId,
    intent_id: &str,
    now_ms: i64,
) -> Result<ArtifactPushIntentRecord, PlatformError> {
    let existing = require_intent(tx, instance_id, intent_id)?;
    if existing.state == PushIntentState::Committed {
        return Err(invalid_state("Committed push intent cannot be paused"));
    }
    if existing.state == PushIntentState::Pending {
        tx.execute(
            "UPDATE artifact_push_intents
             SET state = 'paused', updated_at_ms = ?3
             WHERE id = ?1 AND instance_id = ?2 AND state = 'pending'",
            params![intent_id, instance_id, now_ms],
        )
        .map_err(|_| db_error())?;
    }
    require_intent(tx, instance_id, intent_id)
}

fn ref_has_paused_intent(
    conn: &Connection,
    instance_id: InstanceId,
    repo_id: ArtifactRepoId,
    ref_name: &str,
) -> Result<bool, PlatformError> {
    conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM artifact_push_intents
           WHERE instance_id = ?1 AND repo_id = ?2 AND ref_name = ?3 AND state = 'paused'
         )",
        params![instance_id, repo_id, ref_name],
        |row| row.get(0),
    )
    .map_err(|_| db_error())
}

fn require_intent(
    conn: &Connection,
    instance_id: InstanceId,
    intent_id: &str,
) -> Result<ArtifactPushIntentRecord, PlatformError> {
    conn.query_row(
        "SELECT id, instance_id, repo_id, repo_generation, ref_name,
                old_oid, new_oid, state, created_at_ms, updated_at_ms
         FROM artifact_push_intents
         WHERE id = ?1 AND instance_id = ?2",
        params![intent_id, instance_id],
        map_intent,
    )
    .optional()
    .map_err(|_| db_error())?
    .ok_or_else(|| not_found("Push intent was not found"))
}

fn require_outbox_event(
    conn: &Connection,
    instance_id: InstanceId,
    event_id: &str,
) -> Result<ArtifactOutboxEventRecord, PlatformError> {
    conn.query_row(
        "SELECT event_id, instance_id, push_intent_id, target_kind, target_ref,
                payload_json, state, attempts, next_retry_at_ms, created_at_ms, updated_at_ms
         FROM artifact_outbox_events
         WHERE event_id = ?1 AND instance_id = ?2",
        params![event_id, instance_id],
        map_outbox_event,
    )
    .optional()
    .map_err(|_| db_error())?
    .ok_or_else(|| not_found("Outbox event was not found"))
}

fn list_intent_outbox(
    conn: &Connection,
    instance_id: InstanceId,
    intent_id: &str,
) -> Result<Vec<ArtifactOutboxEventRecord>, PlatformError> {
    let mut stmt = conn
        .prepare(
            "SELECT event_id, instance_id, push_intent_id, target_kind, target_ref,
                    payload_json, state, attempts, next_retry_at_ms, created_at_ms, updated_at_ms
             FROM artifact_outbox_events
             WHERE instance_id = ?1 AND push_intent_id = ?2
             ORDER BY created_at_ms ASC, event_id ASC",
        )
        .map_err(|_| db_error())?;
    let rows = stmt
        .query_map(params![instance_id, intent_id], map_outbox_event)
        .map_err(|_| db_error())?;
    collect_rows(rows)
}

fn map_intent(row: &Row<'_>) -> rusqlite::Result<ArtifactPushIntentRecord> {
    let state_raw: String = row.get(7)?;
    let state = PushIntentState::parse(&state_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(ArtifactPushIntentRecord {
        id: row.get(0)?,
        instance_id: row.get(1)?,
        repo_id: row.get(2)?,
        repo_generation: row.get(3)?,
        ref_name: row.get(4)?,
        old_oid: row.get(5)?,
        new_oid: row.get(6)?,
        state,
        created_at_ms: row.get(8)?,
        updated_at_ms: row.get(9)?,
    })
}

fn map_outbox_event(row: &Row<'_>) -> rusqlite::Result<ArtifactOutboxEventRecord> {
    let kind_raw: String = row.get(3)?;
    let target_kind = OutboxTargetKind::parse(&kind_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let state_raw: String = row.get(6)?;
    let state = OutboxEventState::parse(&state_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(ArtifactOutboxEventRecord {
        event_id: row.get(0)?,
        instance_id: row.get(1)?,
        push_intent_id: row.get(2)?,
        target_kind,
        target_ref: row.get(4)?,
        payload_json: row.get(5)?,
        state,
        attempts: row.get(7)?,
        next_retry_at_ms: row.get(8)?,
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}
