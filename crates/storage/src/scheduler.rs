//! Scheduler state in the shared control SQLite database.

use open_compute_core::{
    DurableObjectId, ErrorCode, InstanceId, PlatformError, ResourceId, VersionId, WorkloadSummary,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[path = "scheduler/cron.rs"]
mod cron;
#[path = "scheduler/helpers.rs"]
mod helpers;
use helpers::*;
#[path = "scheduler/inspection.rs"]
mod inspection;
#[path = "scheduler/migrations.rs"]
#[cfg(test)]
mod migration_registry;
#[path = "scheduler/queue.rs"]
mod queue;
#[path = "scheduler/queue_consumer.rs"]
mod queue_consumer;
#[path = "scheduler/recovery.rs"]
mod recovery;
pub(crate) use recovery::reset_claims_tx;
#[path = "scheduler/summary.rs"]
mod summary;
#[path = "scheduler/wake.rs"]
mod wake;
#[path = "scheduler/workflow.rs"]
mod workflow;

pub use workflow::{
    ClaimedWorkflowRun, WorkflowClaimCursor, WorkflowCompletion, WorkflowDatabaseInspection,
    WorkflowDelayResolution, WorkflowFailure, WorkflowInspection, WorkflowInstanceAction,
    WorkflowInstanceInspection, WorkflowInstanceRecord, WorkflowState, WorkflowStepAttempt,
    WorkflowStepGrant, WorkflowStepInspection, WorkflowStepOutcome, WorkflowStepResult,
    inspect_workflow_databases, inspect_workflow_databases_readonly,
};

pub use cron::{
    ClaimedCronRun, CronCompletion, CronCompletionResult, CronRunState, CronRuntimeInspection,
    CronScheduleState, CronSlotSummary, CronUnknownReason,
};
pub(crate) use inspection::inspect_scheduler_schema_version;
pub use inspection::{
    CronInspectionSummary, P23CrossDatabaseInspection, QueueConsumerInspectionSummary,
    QueueInspectionSummary, SchedulerInspection, inspect_p23_cross_database,
    inspect_p23_cross_database_readonly, inspect_scheduler_db, inspect_scheduler_db_readonly,
};

/// Ordered legacy scheduler migration identities shipped by this binary.
#[cfg(test)]
pub(crate) fn scheduler_migration_registry() -> Vec<(i64, &'static str, [u8; 32])> {
    migration_registry::SCHEDULER_MIGRATIONS
        .iter()
        .map(|migration| (migration.version, migration.name, migration.checksum()))
        .collect()
}
pub use queue::{
    QueueContentType, QueueCounterMismatch, QueueDeleteBatch, QueueEnqueueRequest,
    QueueEnqueueResult, QueueMessageInput, QueueMetrics, QueueProjection,
};
pub use queue_consumer::{
    ClaimedQueueBatch, ClaimedQueueMessage, QueueCompletionAction, QueueCompletionDecision,
    QueueCompletionSummary, QueueConsumerRuntimeInspection, QueueDlqForwardSummary,
};
use summary::{summary_connection, workload_summary_connection};
pub use wake::{SchedulerWakeFuture, SchedulerWakeSignal};

pub(crate) const DATA_FORMAT: &str = "open-compute-scheduler-v1";

/// Current scheduler database schema implemented by this binary.
#[must_use]
pub fn current_scheduler_schema_version() -> i64 {
    crate::schema_migrations::current_version(crate::schema_migrations::DatabaseKind::Control)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchedulerMigrationFault {
    BeforeExecution,
    AfterCommit,
}

/// One authoritative alarm projection submitted by the object-local shim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlarmProjection {
    /// Owning Durable Object namespace resource.
    pub namespace_resource_id: ResourceId,
    /// Opaque object identity.
    pub object_id: DurableObjectId,
    /// Object lifecycle generation.
    pub object_generation: u64,
    /// Object-authority random mutation fence.
    pub row_token: String,
    /// Persisted Unix due time in milliseconds.
    pub due_at_ms: i64,
    /// Version observed by the trusted projection backend.
    pub target_version_id: VersionId,
    /// Worker execution generation observed by the projection backend.
    pub execution_generation: u64,
    /// Handler retry count already consumed.
    pub retry_count: u8,
}

/// One due projection claimed by the scheduler.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimedJob {
    /// Random scheduler job identity.
    pub id: String,
    /// Owning namespace resource.
    pub namespace_resource_id: ResourceId,
    /// Opaque object identity.
    pub object_id: DurableObjectId,
    /// Object lifecycle generation.
    pub object_generation: u64,
    /// Object-authority mutation fence.
    pub row_token: String,
    /// Persisted due time.
    pub due_at_ms: i64,
    /// Version recorded on the projection.
    pub target_version_id: VersionId,
    /// Execution generation recorded on the projection.
    pub execution_generation: u64,
    /// Handler retry count already consumed.
    pub retry_count: u8,
}

/// Conditional result applied after a claimed job leaves workerd.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimResult {
    /// Authority was consumed, absent, stale, or exhausted; remove this exact projection.
    Delete,
    /// Authority still exists at a new due time; reschedule this exact projection.
    Reschedule {
        /// New authoritative due time.
        due_at_ms: i64,
        /// New authoritative retry count.
        retry_count: u8,
        /// Stable low-cardinality failure code, when retrying.
        last_error_code: Option<&'static str>,
    },
    /// Exhaustion cleanup must run before the projection can be removed.
    MarkDiscarding {
        /// Stable failure code retained for operator inspection.
        last_error_code: &'static str,
    },
}

/// Low-cardinality state counts and lag information for health and doctor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchedulerSummary {
    /// Scheduled row count.
    pub scheduled: u64,
    /// Claimed row count.
    pub claimed: u64,
    /// Discarding row count.
    pub discarding: u64,
    /// Oldest scheduled due time, if any.
    pub oldest_due_at_ms: Option<i64>,
}

/// Single-process scheduler connection to `control.sqlite` and its bounded writer lane.
#[derive(Debug)]
pub struct SchedulerStore {
    connection: Mutex<Connection>,
    wake: Arc<SchedulerWakeSignal>,
    instance_id: InstanceId,
}

impl SchedulerStore {
    /// Open, migrate, and bind the scheduler database to its control instance before recovery.
    pub fn open(
        path: &std::path::Path,
        busy_timeout_ms: u64,
        now_ms: i64,
        instance_id: InstanceId,
    ) -> Result<Self, PlatformError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let open_path = crate::control_db::canonical_database_path(path)?;
        let connection = Connection::open_with_flags(open_path, flags).map_err(map_open_error)?;
        connection
            .busy_timeout(Duration::from_millis(busy_timeout_ms))
            .map_err(map_sql_error)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(map_sql_error)?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(map_sql_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(map_sql_error)?;
        connection
            .pragma_update(None, "trusted_schema", "OFF")
            .map_err(map_sql_error)?;
        let store = Self {
            connection: Mutex::new(connection),
            wake: Arc::new(SchedulerWakeSignal::default()),
            instance_id,
        };
        store.migrate(
            now_ms,
            #[cfg(test)]
            None,
        )?;
        store.bind_instance(instance_id)?;
        store.quick_check()?;
        store.reset_claims(now_ms, 3)?;
        Ok(store)
    }

    /// Instance that owns this scheduler state.
    #[must_use]
    pub const fn instance_id(&self) -> InstanceId {
        self.instance_id
    }

    pub(crate) fn require_instance(&self, instance_id: InstanceId) -> Result<(), PlatformError> {
        if instance_id != self.instance_id {
            return Err(invalid());
        }
        Ok(())
    }

    fn bind_instance(&self, expected: InstanceId) -> Result<(), PlatformError> {
        let mut connection = self.lock()?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT instance_id FROM scheduler_identity WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| corrupt())?;
        match stored {
            Some(stored) if stored == expected.as_str() => {}
            Some(_) => return Err(corrupt()),
            None => {
                // A populated database without its owner cannot be safely adopted.
                let has_work: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM scheduled_jobs)
                         OR EXISTS(SELECT 1 FROM queue_state)
                         OR EXISTS(SELECT 1 FROM cron_schedules)
                         OR EXISTS(SELECT 1 FROM workflow_instances)",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|_| corrupt())?;
                if has_work {
                    return Err(corrupt());
                }
                tx.execute(
                    "INSERT INTO scheduler_identity(singleton,instance_id) VALUES(1,?1)",
                    [expected.as_str()],
                )
                .map_err(|_| corrupt())?;
            }
        }
        tx.commit().map_err(map_sql_error)
    }

    fn migrate(
        &self,
        now_ms: i64,
        #[cfg(test)] fault: Option<SchedulerMigrationFault>,
    ) -> Result<(), PlatformError> {
        let mut connection = self.lock()?;
        #[cfg(test)]
        if fault == Some(SchedulerMigrationFault::BeforeExecution) {
            return Err(corrupt());
        }
        crate::schema_migrations::migrate(
            &mut connection,
            crate::schema_migrations::DatabaseKind::Control,
        )
        .map_err(|error| {
            if error.code() == ErrorCode::SchemaTooNew {
                error
            } else {
                corrupt()
            }
        })?;
        connection
            .execute(
                "INSERT INTO scheduler_meta
                 (singleton, data_format, created_at_ms, updated_at_ms)
                 VALUES (1, ?1, ?2, ?2)
                 ON CONFLICT(singleton) DO NOTHING",
                params![DATA_FORMAT, now_ms],
            )
            .map_err(map_sql_error)?;
        let marker: String = connection
            .query_row(
                "SELECT data_format FROM scheduler_meta WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .map_err(map_sql_error)?;
        if marker != DATA_FORMAT {
            return Err(corrupt());
        }
        workflow::verify_operation_progress(&connection)?;
        #[cfg(test)]
        if fault == Some(SchedulerMigrationFault::AfterCommit) {
            return Err(corrupt());
        }
        Ok(())
    }

    /// Process-local committed-mutation notification used by the wake coordinator.
    #[must_use]
    pub fn wake_signal(&self) -> Arc<SchedulerWakeSignal> {
        self.wake.clone()
    }

    /// Run a bounded SQLite integrity check without rebuilding on failure.
    pub fn quick_check(&self) -> Result<(), PlatformError> {
        let connection = self.lock()?;
        let status: String = connection
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .map_err(map_sql_error)?;
        if status != "ok" {
            return Err(corrupt());
        }
        Ok(())
    }

    /// Insert or replace one object-generation projection, clearing any old claim.
    pub fn upsert_alarm(
        &self,
        projection: &AlarmProjection,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let connection = self.lock()?;
        write_alarm(&connection, projection, now_ms)?;
        drop(connection);
        self.wake.notify();
        Ok(())
    }

    /// Mark a live generation dirty before changing its object-local alarm.
    /// The caller supplies a fresh random UUID for each begin.
    pub fn begin_alarm_repair(
        &self,
        namespace: ResourceId,
        object: DurableObjectId,
        generation: u64,
        revision: &str,
    ) -> Result<(), PlatformError> {
        Uuid::parse_str(revision).map_err(|_| invalid())?;
        let affected = self.lock()?
            .execute(
                "INSERT INTO do_alarm_repair (namespace_resource_id, object_id, generation, revision)
                 SELECT namespace_resource_id, object_id, generation, ?4 FROM do_objects
                 WHERE (namespace_resource_id, object_id, generation) = (?1, ?2, ?3)
                   AND state IN ('creating', 'ready')
                 ON CONFLICT(namespace_resource_id, object_id, generation) DO UPDATE SET
                   revision = excluded.revision, expected_row_token = NULL,
                   expected_due_at_ms = NULL, expected_retry_count = NULL",
                params![
                    namespace.to_string(),
                    object.to_string(),
                    i64::try_from(generation).map_err(|_| invalid())?,
                    revision,
                ],
            )
            .map_err(map_sql_error)?;
        if affected == 0 {
            return Err(PlatformError::new(
                ErrorCode::DoObjectDeleting,
                "Durable Object generation is no longer live",
            ));
        }
        Ok(())
    }

    /// Publish the alarm projection only while its repair revision is current.
    pub fn finish_alarm_repair(
        &self,
        namespace: ResourceId,
        object: DurableObjectId,
        generation: u64,
        revision: &str,
        projection: Option<&AlarmProjection>,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        Uuid::parse_str(revision).map_err(|_| invalid())?;
        let mut connection = self.lock()?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        let namespace_key = namespace.to_string();
        let object_key = object.to_string();
        let generation_key = i64::try_from(generation).map_err(|_| invalid())?;
        let affected = if let Some(projection) = projection {
            tx.execute(
                "UPDATE do_alarm_repair
                 SET expected_row_token = ?5, expected_due_at_ms = ?6, expected_retry_count = ?7
                 WHERE (namespace_resource_id, object_id, generation, revision) = (?1, ?2, ?3, ?4)",
                params![
                    namespace_key,
                    object_key,
                    generation_key,
                    revision,
                    projection.row_token,
                    projection.due_at_ms,
                    projection.retry_count,
                ],
            )
        } else {
            tx.execute(
                "DELETE FROM do_alarm_repair
                 WHERE (namespace_resource_id, object_id, generation, revision) = (?1, ?2, ?3, ?4)",
                params![namespace_key, object_key, generation_key, revision],
            )
        }
        .map_err(map_sql_error)?;
        if affected == 0 {
            return Ok(());
        }
        if let Some(projection) = projection {
            if (
                projection.namespace_resource_id,
                projection.object_id,
                projection.object_generation,
            ) != (namespace, object, generation)
            {
                return Err(invalid());
            }
            write_alarm(&tx, projection, now_ms)?;
        } else {
            tx.execute(
                "DELETE FROM scheduled_jobs
                 WHERE (namespace_resource_id, object_id, object_generation) = (?1, ?2, ?3)",
                params![namespace_key, object_key, generation_key],
            )
            .map_err(map_sql_error)?;
        }
        tx.commit().map_err(map_sql_error)?;
        drop(connection);
        self.wake.notify();
        Ok(())
    }

    /// Delete only the projection carrying the supplied object-authority token.
    pub fn delete_alarm_exact(
        &self,
        namespace_resource_id: ResourceId,
        object_id: DurableObjectId,
        object_generation: u64,
        row_token: &str,
    ) -> Result<bool, PlatformError> {
        validate_token(row_token)?;
        let connection = self.lock()?;
        let affected = connection
            .execute(
                "DELETE FROM scheduled_jobs
                 WHERE namespace_resource_id = ?1 AND object_id = ?2
                   AND object_generation = ?3 AND row_token = ?4",
                params![
                    namespace_resource_id.to_string(),
                    object_id.to_string(),
                    i64::try_from(object_generation).map_err(|_| invalid())?,
                    row_token,
                ],
            )
            .map_err(map_sql_error)?;
        drop(connection);
        if affected > 0 {
            self.wake.notify();
        }
        Ok(affected == 1)
    }

    /// Remove every projection for an object lifecycle generation during its delete fence.
    pub fn delete_object(
        &self,
        namespace_resource_id: ResourceId,
        object_id: DurableObjectId,
        object_generation: u64,
    ) -> Result<u64, PlatformError> {
        let connection = self.lock()?;
        let affected = connection
            .execute(
                "DELETE FROM scheduled_jobs
                 WHERE namespace_resource_id = ?1 AND object_id = ?2 AND object_generation = ?3",
                params![
                    namespace_resource_id.to_string(),
                    object_id.to_string(),
                    i64::try_from(object_generation).map_err(|_| invalid())?,
                ],
            )
            .map_err(map_sql_error)?;
        drop(connection);
        if affected > 0 {
            self.wake.notify();
        }
        u64::try_from(affected).map_err(|_| invalid())
    }

    /// Claim a deterministic bounded due batch atomically.
    pub fn claim_due(&self, now_ms: i64, batch: u32) -> Result<Vec<ClaimedJob>, PlatformError> {
        if batch == 0 {
            return Err(invalid());
        }
        let mut connection = self.lock()?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        let candidates = {
            let mut statement = tx
                .prepare(
                    "SELECT id FROM scheduled_jobs
                     WHERE state = 'scheduled' AND due_at_ms <= ?1
                     ORDER BY due_at_ms, id LIMIT ?2",
                )
                .map_err(map_sql_error)?;
            let rows = statement
                .query_map(params![now_ms, i64::from(batch)], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(map_sql_error)?;
            let mut values = Vec::new();
            for row in rows {
                values.push(row.map_err(map_sql_error)?);
            }
            values
        };
        let mut claimed = Vec::with_capacity(candidates.len());
        for id in candidates {
            let affected = tx
                .execute(
                    "UPDATE scheduled_jobs SET state = 'claimed', updated_at_ms = ?1
                     WHERE id = ?2 AND state = 'scheduled' AND due_at_ms <= ?1",
                    params![now_ms, id],
                )
                .map_err(map_sql_error)?;
            if affected != 1 {
                return Err(corrupt());
            }
            claimed.push(read_claimed(&tx, &id)?);
        }
        tx.commit().map_err(map_sql_error)?;
        Ok(claimed)
    }

    /// Apply one result only while the row is claimed and its object row token still matches.
    pub fn finish_claim(
        &self,
        job: &ClaimedJob,
        result: ClaimResult,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        let mut connection = self.lock()?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_error)?;
        let affected = match result {
            ClaimResult::Delete => tx.execute(
                "DELETE FROM scheduled_jobs
                 WHERE id = ?1 AND state = 'claimed' AND row_token = ?2",
                params![job.id, job.row_token],
            ),
            ClaimResult::Reschedule {
                due_at_ms,
                retry_count,
                last_error_code,
            } => {
                if due_at_ms <= 0 || retry_count > 6 {
                    return Err(invalid());
                }
                let affected = tx.execute(
                    "UPDATE scheduled_jobs SET state = 'scheduled', due_at_ms = ?1,
                            retry_count = ?2,
                            last_error_code = ?3, updated_at_ms = ?4
                     WHERE id = ?5 AND state = 'claimed' AND row_token = ?6",
                    params![
                        due_at_ms,
                        i64::from(retry_count),
                        last_error_code,
                        now_ms,
                        job.id,

                        job.row_token,
                    ],
                ).map_err(map_sql_error)?;
                if affected == 1 {
                    // An accepted retry advances an intact projection's expected values.
                    tx.execute(
                        "UPDATE do_alarm_repair SET expected_due_at_ms = ?1, expected_retry_count = ?2
                         WHERE (namespace_resource_id, object_id, generation) = (?3, ?4, ?5)
                           AND (expected_row_token, expected_due_at_ms, expected_retry_count)
                               = (?6, ?7, ?8)",
                        params![
                            due_at_ms,
                            retry_count,
                            job.namespace_resource_id.to_string(),
                            job.object_id.to_string(),
                            i64::try_from(job.object_generation).map_err(|_| invalid())?,
                            job.row_token,
                            job.due_at_ms,
                            job.retry_count,
                        ],
                    ).map_err(map_sql_error)?;
                }
                Ok(affected)
            }
            ClaimResult::MarkDiscarding { last_error_code } => tx.execute(
                "UPDATE scheduled_jobs SET state = 'discarding', last_error_code = ?1, updated_at_ms = ?2
                 WHERE id = ?3 AND state = 'claimed' AND row_token = ?4",
                params![
                    last_error_code,
                    now_ms,
                    job.id,

                    job.row_token,
                ],
            ),
        }
        .map_err(map_sql_error)?;
        tx.commit().map_err(map_sql_error)?;
        drop(connection);
        if affected > 0 {
            self.wake.notify();
        }
        Ok(affected == 1)
    }

    /// Retarget a live claim to the current version while preserving object authority.
    pub fn retarget_claim(
        &self,
        job: &ClaimedJob,
        version_id: VersionId,
        execution_generation: u64,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        let connection = self.lock()?;
        let affected = connection
            .execute(
                "UPDATE scheduled_jobs SET target_version_id = ?1,
                        execution_generation = ?2, updated_at_ms = ?3
                 WHERE id = ?4 AND state = 'claimed' AND row_token = ?5",
                params![
                    version_id.to_string(),
                    i64::try_from(execution_generation).map_err(|_| invalid())?,
                    now_ms,
                    job.id,
                    job.row_token,
                ],
            )
            .map_err(map_sql_error)?;
        drop(connection);
        if affected > 0 {
            self.wake.notify();
        }
        Ok(affected == 1)
    }

    /// Remove an exhausted projection only after its exact claim entered discarding.
    pub fn finish_discarding(&self, job: &ClaimedJob) -> Result<bool, PlatformError> {
        let connection = self.lock()?;
        let affected = connection
            .execute(
                "DELETE FROM scheduled_jobs
                 WHERE id = ?1 AND state = 'discarding' AND row_token = ?2",
                params![job.id, job.row_token],
            )
            .map_err(map_sql_error)?;
        drop(connection);
        if affected > 0 {
            self.wake.notify();
        }
        Ok(affected == 1)
    }

    /// Read bounded scheduler counts for metrics, health, and doctor.
    pub fn summary(&self, now_ms: i64) -> Result<SchedulerSummary, PlatformError> {
        let connection = self.lock()?;
        summary_connection(&connection, now_ms)
    }

    /// Typed Alarm pool summary for scheduler wake and operator inspection.
    pub fn workload_summary(&self, now_ms: i64) -> Result<WorkloadSummary, PlatformError> {
        let connection = self.lock()?;
        workload_summary_connection(&connection, now_ms)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, PlatformError> {
        self.connection.lock().map_err(|_| unavailable())
    }
}

fn read_claimed(connection: &Connection, id: &str) -> Result<ClaimedJob, PlatformError> {
    connection
        .query_row(
            "SELECT id, namespace_resource_id, object_id, object_generation, row_token,
                    due_at_ms, target_version_id, execution_generation, retry_count
             FROM scheduled_jobs WHERE id = ?1 AND state = 'claimed'",
            [id],
            |row| {
                let namespace: String = row.get(1)?;
                let object: String = row.get(2)?;
                let object_generation: i64 = row.get(3)?;
                let version: String = row.get(6)?;
                let execution_generation: i64 = row.get(7)?;
                let retry_count: i64 = row.get(8)?;
                Ok(ClaimedJob {
                    id: row.get(0)?,
                    namespace_resource_id: ResourceId::from_str(&namespace)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    object_id: DurableObjectId::from_str(&object)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    object_generation: u64::try_from(object_generation)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    row_token: row.get(4)?,
                    due_at_ms: row.get(5)?,
                    target_version_id: VersionId::from_str(&version)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    execution_generation: u64::try_from(execution_generation)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    retry_count: u8::try_from(retry_count)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                })
            },
        )
        .map_err(map_sql_error)
}

#[cfg(test)]
mod scheduler_tests;

#[cfg(any(test, feature = "test-support"))]
pub use cron::NewCronSchedule;
#[cfg(any(test, feature = "test-support"))]
pub use queue_consumer::NewQueueConsumer;
