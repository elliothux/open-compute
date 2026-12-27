//! P29.3 Workers Builds connections, lease-fenced jobs, external webhook deliveries, preview routes, and provenance.

use super::model::{
    BranchTeardownResult, BuildConnectionRecord, BuildJobRecord, BuildJobStatus, BuildTriggerKind,
    NewBuildConnection, NewBuildJob, NewVersionProvenance, RepoSourceKind, UpsertPreviewRoute,
    VersionProvenanceRecord, WebhookProvider, WorkerPreviewRouteRecord,
};
use super::{
    collect_rows, db_error, invalid_state, normalize_limit, not_found, validate_branch_or_ref,
    validate_hostname, validate_non_empty, validate_non_negative_ms, validate_oid,
    validate_sha256_hex, validate_subdir,
};
use crate::control_db::ControlDb;
use crate::worker_repository::require_instance;
use open_compute_core::{
    ArtifactRepoId, ErrorCode, InstanceId, PlatformError, VersionId, WorkerId,
};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

/// SQLite repository for Workers Builds, webhook delivery dedupe, preview routes, and provenance.
#[derive(Clone, Copy, Debug)]
pub struct BuildsRepository<'a> {
    db: &'a ControlDb,
}

impl<'a> BuildsRepository<'a> {
    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    // -------------------------------------------------------------------------
    // Build connections
    // -------------------------------------------------------------------------

    /// Create a build connection linking a Worker to an Artifact or external Git repository.
    pub fn create_connection(
        &self,
        input: NewBuildConnection<'_>,
    ) -> Result<BuildConnectionRecord, PlatformError> {
        validate_non_empty(input.id, 128, "Build connection ID is invalid")?;
        validate_branch_or_ref(input.branch)?;
        validate_subdir(input.subdir)?;
        validate_subdir(input.root_dir)?;
        validate_non_negative_ms(input.now_ms)?;
        if let Some(cmd) = input.build_command {
            validate_non_empty(cmd, 2048, "Build command is invalid")?;
        }
        if let Some(digest) = input.webhook_secret_sha256 {
            validate_sha256_hex(digest)?;
        }
        match input.repo_source_kind {
            RepoSourceKind::Artifact if input.repo_id.is_none() => {
                return Err(PlatformError::new(
                    ErrorCode::ConfigInvalid,
                    "Artifact build connection requires repo_id",
                ));
            }
            RepoSourceKind::External => {
                let url = input.repo_url.ok_or_else(|| {
                    PlatformError::new(
                        ErrorCode::ConfigInvalid,
                        "External build connection requires repo_url",
                    )
                })?;
                validate_non_empty(url, 2048, "Build connection repo_url is invalid")?;
            }
            RepoSourceKind::Artifact => {}
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            tx.execute(
                "INSERT INTO build_connections
                 (id, instance_id, worker_id, repo_source_kind, repo_id, repo_url, branch,
                  subdir, build_command, root_dir, preview_enabled, webhook_secret_sha256,
                  created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                params![
                    input.id,
                    input.instance_id,
                    input.worker_id,
                    input.repo_source_kind.as_str(),
                    input.repo_id,
                    input.repo_url,
                    input.branch,
                    input.subdir,
                    input.build_command,
                    input.root_dir,
                    i64::from(input.preview_enabled),
                    input.webhook_secret_sha256,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            require_connection(tx, input.instance_id, input.id)
        })
    }

    /// Fetch one build connection by ID.
    pub fn get_connection(
        &self,
        instance_id: InstanceId,
        connection_id: &str,
    ) -> Result<Option<BuildConnectionRecord>, PlatformError> {
        validate_non_empty(connection_id, 128, "Build connection ID is invalid")?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            read_connection(conn, instance_id, connection_id)
        })
    }

    /// List all build connections for an instance.
    pub fn list_connections(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<BuildConnectionRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, repo_source_kind, repo_id, repo_url,
                            branch, subdir, build_command, root_dir, preview_enabled,
                            webhook_secret_sha256, created_at_ms, updated_at_ms
                     FROM build_connections
                     WHERE instance_id = ?1
                     ORDER BY created_at_ms DESC, id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([instance_id], map_connection)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// List build connections belonging to one Worker.
    pub fn list_connections_for_worker(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<BuildConnectionRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, repo_source_kind, repo_id, repo_url,
                            branch, subdir, build_command, root_dir, preview_enabled,
                            webhook_secret_sha256, created_at_ms, updated_at_ms
                     FROM build_connections
                     WHERE instance_id = ?1 AND worker_id = ?2
                     ORDER BY created_at_ms DESC, id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, worker_id], map_connection)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Find all build connections linked to an internal Artifact repository.
    pub fn find_connections_for_artifact_repo(
        &self,
        instance_id: InstanceId,
        repo_id: ArtifactRepoId,
    ) -> Result<Vec<BuildConnectionRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, repo_source_kind, repo_id, repo_url,
                            branch, subdir, build_command, root_dir, preview_enabled,
                            webhook_secret_sha256, created_at_ms, updated_at_ms
                     FROM build_connections
                     WHERE instance_id = ?1 AND repo_source_kind = 'artifact' AND repo_id = ?2
                     ORDER BY created_at_ms ASC, id ASC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, repo_id], map_connection)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Find all build connections linked to a canonical external Git repository URL.
    pub fn find_connections_for_external_url(
        &self,
        instance_id: InstanceId,
        repo_url: &str,
    ) -> Result<Vec<BuildConnectionRecord>, PlatformError> {
        validate_non_empty(repo_url, 2048, "Build connection repo_url is invalid")?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, repo_source_kind, repo_id, repo_url,
                            branch, subdir, build_command, root_dir, preview_enabled,
                            webhook_secret_sha256, created_at_ms, updated_at_ms
                     FROM build_connections
                     WHERE instance_id = ?1 AND repo_source_kind = 'external' AND repo_url = ?2
                     ORDER BY created_at_ms ASC, id ASC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, repo_url], map_connection)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Delete one build connection. Returns `true` if a row was deleted.
    pub fn delete_connection(
        &self,
        instance_id: InstanceId,
        connection_id: &str,
    ) -> Result<bool, PlatformError> {
        validate_non_empty(connection_id, 128, "Build connection ID is invalid")?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let deleted = tx
                .execute(
                    "DELETE FROM build_connections WHERE id = ?1 AND instance_id = ?2",
                    params![connection_id, instance_id],
                )
                .map_err(|_| db_error())?;
            Ok(deleted > 0)
        })
    }

    // -------------------------------------------------------------------------
    // Lease-fenced build jobs
    // -------------------------------------------------------------------------

    /// Enqueue a new `queued` build job.
    pub fn enqueue_job(&self, input: NewBuildJob<'_>) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(input.build_uuid, 128, "Build UUID is invalid")?;
        if let Some(connection_id) = input.connection_id {
            validate_non_empty(connection_id, 128, "Build connection ID is invalid")?;
        }
        if let Some(hook_id) = input.hook_id {
            validate_non_empty(hook_id, 128, "Deploy hook ID is invalid")?;
        }
        if let Some(commit_oid) = input.commit_oid {
            validate_oid(commit_oid)?;
        }
        validate_branch_or_ref(input.branch)?;
        validate_non_negative_ms(input.now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            tx.execute(
                "INSERT INTO build_jobs
                 (build_uuid, instance_id, connection_id, hook_id, worker_id, trigger_kind,
                  commit_oid, branch, status, lease_owner, lease_expires_at_ms, version_id,
                  preview_route_id, log_artifact_sha256, error_code, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', NULL, NULL, NULL,
                         NULL, NULL, NULL, ?9, ?9)",
                params![
                    input.build_uuid,
                    input.instance_id,
                    input.connection_id,
                    input.hook_id,
                    input.worker_id,
                    input.trigger_kind.as_str(),
                    input.commit_oid,
                    input.branch,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            require_build_job(tx, input.instance_id, input.build_uuid)
        })
    }

    /// Fetch one build job by UUID.
    pub fn get_job(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
    ) -> Result<Option<BuildJobRecord>, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            read_build_job(conn, instance_id, build_uuid)
        })
    }

    /// List build jobs with optional worker, connection, and status filters, ordered newest first.
    pub fn list_jobs(
        &self,
        instance_id: InstanceId,
        worker_id: Option<WorkerId>,
        connection_id: Option<&str>,
        status: Option<BuildJobStatus>,
        limit: usize,
    ) -> Result<Vec<BuildJobRecord>, PlatformError> {
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        let status_str = status.map(BuildJobStatus::as_str);
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT build_uuid, instance_id, connection_id, hook_id, worker_id,
                            trigger_kind, commit_oid, branch, status, lease_owner,
                            lease_expires_at_ms, version_id, preview_route_id,
                            log_artifact_sha256, error_code, created_at_ms, updated_at_ms
                     FROM build_jobs
                     WHERE instance_id = ?1
                       AND (?2 IS NULL OR worker_id = ?2)
                       AND (?3 IS NULL OR connection_id = ?3)
                       AND (?4 IS NULL OR status = ?4)
                     ORDER BY created_at_ms DESC, build_uuid DESC
                     LIMIT ?5",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(
                    params![instance_id, worker_id, connection_id, status_str, limit],
                    map_build_job,
                )
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Claim the oldest `queued` build job for `lease_owner`, transitioning it to `initializing`.
    pub fn claim_next_job(
        &self,
        instance_id: InstanceId,
        lease_owner: &str,
        lease_ttl_ms: i64,
        now_ms: i64,
    ) -> Result<Option<BuildJobRecord>, PlatformError> {
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        validate_non_negative_ms(now_ms)?;
        let lease_expires_at_ms = compute_lease_expiry(now_ms, lease_ttl_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let next_uuid: Option<String> = tx
                .query_row(
                    "SELECT build_uuid FROM build_jobs
                     WHERE instance_id = ?1 AND status = 'queued'
                     ORDER BY created_at_ms ASC, build_uuid ASC
                     LIMIT 1",
                    [instance_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| db_error())?;
            let Some(build_uuid) = next_uuid else {
                return Ok(None);
            };
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'initializing', lease_owner = ?3,
                         lease_expires_at_ms = ?4, updated_at_ms = ?5
                     WHERE build_uuid = ?1 AND instance_id = ?2 AND status = 'queued'",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        lease_expires_at_ms,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Ok(None);
            }
            require_build_job(tx, instance_id, &build_uuid).map(Some)
        })
    }

    /// Advance a leased `initializing` job to `running`, optionally recording resolved `commit_oid`.
    pub fn transition_to_running(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        commit_oid: Option<&str>,
        lease_ttl_ms: i64,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        if let Some(commit_oid) = commit_oid {
            validate_oid(commit_oid)?;
        }
        validate_non_negative_ms(now_ms)?;
        let lease_expires_at_ms = compute_lease_expiry(now_ms, lease_ttl_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'running',
                         commit_oid = COALESCE(?4, commit_oid),
                         lease_expires_at_ms = ?5,
                         updated_at_ms = ?6
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status = 'initializing'
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?6",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        commit_oid,
                        lease_expires_at_ms,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease is invalid, expired, or job was canceled",
                ));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// Extend the active lease on an `initializing` or `running` build job.
    pub fn heartbeat_job(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        lease_ttl_ms: i64,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        validate_non_negative_ms(now_ms)?;
        let lease_expires_at_ms = compute_lease_expiry(now_ms, lease_ttl_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET lease_expires_at_ms = ?4, updated_at_ms = ?5
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?5",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        lease_expires_at_ms,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease is invalid, expired, or job was canceled",
                ));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// Cancel a `queued`, `initializing`, or `running` build job and clear its lease fence.
    ///
    /// Idempotent when already `canceled`. Fails once `succeeded` or `failed`.
    pub fn cancel_job(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        error_code: Option<&str>,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        if let Some(code) = error_code {
            validate_non_empty(code, 128, "Build error code is invalid")?;
        }
        validate_non_negative_ms(now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let existing = require_build_job(tx, instance_id, build_uuid)?;
            if existing.status == BuildJobStatus::Canceled {
                return Ok(existing);
            }
            if !matches!(
                existing.status,
                BuildJobStatus::Queued | BuildJobStatus::Initializing | BuildJobStatus::Running
            ) {
                return Err(invalid_state("Completed build job cannot be canceled"));
            }
            tx.execute(
                "UPDATE build_jobs
                 SET status = 'canceled', lease_owner = NULL, lease_expires_at_ms = NULL,
                     error_code = COALESCE(?3, error_code), updated_at_ms = ?4
                 WHERE build_uuid = ?1 AND instance_id = ?2
                   AND status IN ('queued', 'initializing', 'running')",
                params![build_uuid, instance_id, error_code, now_ms],
            )
            .map_err(|_| db_error())?;
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// Persist the built `version_id` and optional log artifact digest on a leased `running`
    /// job before promoting production traffic, extending the lease so promotion has headroom.
    pub fn record_job_version_for_publish(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        version_id: VersionId,
        log_artifact_sha256: Option<&str>,
        lease_ttl_ms: i64,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        if let Some(digest) = log_artifact_sha256 {
            validate_sha256_hex(digest)?;
        }
        validate_non_negative_ms(now_ms)?;
        let lease_expires_at_ms = compute_lease_expiry(now_ms, lease_ttl_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET version_id = ?4,
                         log_artifact_sha256 = COALESCE(?5, log_artifact_sha256),
                         lease_expires_at_ms = ?6,
                         updated_at_ms = ?7
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status = 'running'
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?7",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        version_id,
                        log_artifact_sha256,
                        lease_expires_at_ms,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease expired or job was canceled before publishing",
                ));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// Reconcile an expired `running` production job whose recorded `version_id` is already
    /// live as the Worker's active production version.
    pub fn reconcile_expired_published_job(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        expected_version_id: VersionId,
        now_ms: i64,
    ) -> Result<Option<BuildJobRecord>, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'succeeded', lease_owner = NULL, lease_expires_at_ms = NULL,
                         error_code = NULL, updated_at_ms = ?4
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND version_id = ?3
                       AND lease_expires_at_ms IS NOT NULL
                       AND lease_expires_at_ms <= ?4",
                    params![build_uuid, instance_id, expected_version_id, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Ok(None);
            }
            require_build_job(tx, instance_id, build_uuid).map(Some)
        })
    }

    /// Atomically complete a preview build job and upsert its branch preview route in ONE
    /// SQLite transaction so concurrent branch teardown/cancellation can never leave an
    /// orphaned preview route attached to a canceled job.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_preview_and_complete_job_succeeded(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        preview: UpsertPreviewRoute<'_>,
        log_artifact_sha256: Option<&str>,
    ) -> Result<(BuildJobRecord, WorkerPreviewRouteRecord), PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        validate_non_empty(preview.id, 128, "Preview route ID is invalid")?;
        validate_branch_or_ref(preview.branch)?;
        validate_hostname(preview.hostname)?;
        if let Some(digest) = log_artifact_sha256 {
            validate_sha256_hex(digest)?;
        }
        validate_non_negative_ms(preview.now_ms)?;
        if preview.instance_id != instance_id {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "Preview route instance does not match build job instance",
            ));
        }

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'succeeded',
                         lease_owner = NULL,
                         lease_expires_at_ms = NULL,
                         version_id = ?4,
                         log_artifact_sha256 = COALESCE(?5, log_artifact_sha256),
                         error_code = NULL,
                         updated_at_ms = ?6
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?6",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        preview.version_id,
                        log_artifact_sha256,
                        preview.now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease expired or job was canceled before preview publication",
                ));
            }
            if let Some(owner) = read_preview_by_hostname(tx, preview.hostname)?
                && (owner.instance_id != preview.instance_id
                    || owner.worker_id != preview.worker_id
                    || owner.branch != preview.branch)
            {
                return Err(PlatformError::new(
                    ErrorCode::RouteConflict,
                    "Preview hostname is already claimed by another Worker or branch",
                ));
            }
            tx.execute(
                "INSERT INTO worker_preview_routes
                 (id, instance_id, worker_id, branch, hostname, version_id,
                  created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT(instance_id, worker_id, branch) DO UPDATE SET
                   hostname = excluded.hostname,
                   version_id = excluded.version_id,
                   updated_at_ms = excluded.updated_at_ms",
                params![
                    preview.id,
                    preview.instance_id,
                    preview.worker_id,
                    preview.branch,
                    preview.hostname,
                    preview.version_id,
                    preview.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            let route = read_preview_by_hostname(tx, preview.hostname)?
                .ok_or_else(|| not_found("Preview route was not found"))?;
            tx.execute(
                "UPDATE build_jobs
                 SET preview_route_id = ?3
                 WHERE build_uuid = ?1 AND instance_id = ?2",
                params![build_uuid, instance_id, route.id],
            )
            .map_err(|_| db_error())?;
            let job = require_build_job(tx, instance_id, build_uuid)?;
            Ok((job, route))
        })
    }

    /// Atomically mark a build job `succeeded` ONLY while `lease_owner` holds an unexpired lease.
    ///
    /// Once canceled or lease-expired, this fence rejects late completions and blocks promotion.
    pub fn complete_job_succeeded(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        version_id: VersionId,
        preview_route_id: Option<&str>,
        log_artifact_sha256: Option<&str>,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        if let Some(route_id) = preview_route_id {
            validate_non_empty(route_id, 128, "Preview route ID is invalid")?;
        }
        if let Some(digest) = log_artifact_sha256 {
            validate_sha256_hex(digest)?;
        }
        validate_non_negative_ms(now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'succeeded',
                         lease_owner = NULL,
                         lease_expires_at_ms = NULL,
                         version_id = ?4,
                         preview_route_id = ?5,
                         log_artifact_sha256 = COALESCE(?6, log_artifact_sha256),
                         error_code = NULL,
                         updated_at_ms = ?7
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?7",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        version_id,
                        preview_route_id,
                        log_artifact_sha256,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease expired or job was canceled before completion",
                ));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// Atomically mark a build job `failed` while `lease_owner` holds an unexpired lease.
    pub fn complete_job_failed(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        lease_owner: &str,
        error_code: &str,
        log_artifact_sha256: Option<&str>,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(lease_owner, 128, "Build lease owner is invalid")?;
        validate_non_empty(error_code, 128, "Build error code is invalid")?;
        if let Some(digest) = log_artifact_sha256 {
            validate_sha256_hex(digest)?;
        }
        validate_non_negative_ms(now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'failed',
                         lease_owner = NULL,
                         lease_expires_at_ms = NULL,
                         error_code = ?4,
                         log_artifact_sha256 = COALESCE(?5, log_artifact_sha256),
                         updated_at_ms = ?6
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND lease_owner = ?3
                       AND lease_expires_at_ms > ?6",
                    params![
                        build_uuid,
                        instance_id,
                        lease_owner,
                        error_code,
                        log_artifact_sha256,
                        now_ms,
                    ],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(invalid_state(
                    "Build job lease expired or job was canceled before failure recording",
                ));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    /// List active leased jobs whose lease has expired at or before `now_ms`.
    pub fn list_expired_leased_jobs(
        &self,
        instance_id: InstanceId,
        now_ms: i64,
    ) -> Result<Vec<BuildJobRecord>, PlatformError> {
        validate_non_negative_ms(now_ms)?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT build_uuid, instance_id, connection_id, hook_id, worker_id,
                            trigger_kind, commit_oid, branch, status, lease_owner,
                            lease_expires_at_ms, version_id, preview_route_id,
                            log_artifact_sha256, error_code, created_at_ms, updated_at_ms
                     FROM build_jobs
                     WHERE instance_id = ?1
                       AND status IN ('initializing', 'running')
                       AND lease_expires_at_ms IS NOT NULL
                       AND lease_expires_at_ms <= ?2
                     ORDER BY lease_expires_at_ms ASC, build_uuid ASC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, now_ms], map_build_job)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Mark an expired leased job as `failed` after startup or timeout recovery checks its runner.
    pub fn expire_stale_job(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        error_code: &str,
        now_ms: i64,
    ) -> Result<Option<BuildJobRecord>, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_non_empty(error_code, 128, "Build error code is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'failed', lease_owner = NULL, lease_expires_at_ms = NULL,
                         error_code = ?3, updated_at_ms = ?4
                     WHERE build_uuid = ?1 AND instance_id = ?2
                       AND status IN ('initializing', 'running')
                       AND lease_expires_at_ms IS NOT NULL
                       AND lease_expires_at_ms <= ?4",
                    params![build_uuid, instance_id, error_code, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Ok(None);
            }
            require_build_job(tx, instance_id, build_uuid).map(Some)
        })
    }

    /// Attach or update the SHA-256 digest of a scrubbed build log artifact.
    pub fn attach_log_artifact(
        &self,
        instance_id: InstanceId,
        build_uuid: &str,
        log_artifact_sha256: &str,
        now_ms: i64,
    ) -> Result<BuildJobRecord, PlatformError> {
        validate_non_empty(build_uuid, 128, "Build UUID is invalid")?;
        validate_sha256_hex(log_artifact_sha256)?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let updated = tx
                .execute(
                    "UPDATE build_jobs
                     SET log_artifact_sha256 = ?3, updated_at_ms = ?4
                     WHERE build_uuid = ?1 AND instance_id = ?2",
                    params![build_uuid, instance_id, log_artifact_sha256, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated == 0 {
                return Err(not_found("Build job was not found"));
            }
            require_build_job(tx, instance_id, build_uuid)
        })
    }

    // -------------------------------------------------------------------------
    // External webhook delivery deduplication
    // -------------------------------------------------------------------------

    /// Record an external webhook delivery `(provider, delivery_id)` and enqueue a build job
    /// atomically in one SQLite transaction.
    ///
    /// Returns `Ok(None)` if `(provider, delivery_id)` was already recorded.
    pub fn record_external_delivery_and_enqueue_job(
        &self,
        instance_id: InstanceId,
        provider: WebhookProvider,
        delivery_id: &str,
        job: NewBuildJob<'_>,
        now_ms: i64,
    ) -> Result<Option<BuildJobRecord>, PlatformError> {
        validate_non_empty(delivery_id, 256, "Webhook delivery ID is invalid")?;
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
                "Build job instance does not match webhook delivery instance",
            ));
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO build_external_deliveries
                     (provider, delivery_id, instance_id, received_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![provider.as_str(), delivery_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            if inserted == 0 {
                return Ok(None);
            }
            tx.execute(
                "INSERT INTO build_jobs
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
            require_build_job(tx, instance_id, job.build_uuid).map(Some)
        })
    }

    /// Record an external webhook delivery `(provider, delivery_id)` and tear down the deleted
    /// branch's preview routes and in-flight jobs atomically in one SQLite transaction.
    ///
    /// Returns `Ok(None)` if `(provider, delivery_id)` was already recorded.
    pub fn record_external_delivery_and_teardown_branch(
        &self,
        instance_id: InstanceId,
        provider: WebhookProvider,
        delivery_id: &str,
        worker_id: WorkerId,
        branch: &str,
        now_ms: i64,
    ) -> Result<Option<BranchTeardownResult>, PlatformError> {
        validate_non_empty(delivery_id, 256, "Webhook delivery ID is invalid")?;
        validate_branch_or_ref(branch)?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO build_external_deliveries
                     (provider, delivery_id, instance_id, received_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![provider.as_str(), delivery_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            if inserted == 0 {
                return Ok(None);
            }
            let deleted_routes = tx
                .execute(
                    "DELETE FROM worker_preview_routes
                     WHERE instance_id = ?1 AND worker_id = ?2 AND branch = ?3",
                    params![instance_id, worker_id, branch],
                )
                .map_err(|_| db_error())?;
            let canceled_jobs = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'canceled', lease_owner = NULL, lease_expires_at_ms = NULL,
                         error_code = 'BRANCH_DELETED', updated_at_ms = ?4
                     WHERE instance_id = ?1 AND worker_id = ?2 AND branch = ?3
                       AND status IN ('queued', 'initializing', 'running')",
                    params![instance_id, worker_id, branch, now_ms],
                )
                .map_err(|_| db_error())?;
            Ok(Some(BranchTeardownResult {
                deleted_routes,
                canceled_jobs,
            }))
        })
    }

    /// Record an external webhook delivery `(provider, delivery_id)`.
    ///
    /// Returns `Ok(true)` if this delivery is new, or `Ok(false)` if it was already processed.
    pub fn record_external_delivery(
        &self,
        instance_id: InstanceId,
        provider: WebhookProvider,
        delivery_id: &str,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        validate_non_empty(delivery_id, 256, "Webhook delivery ID is invalid")?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO build_external_deliveries
                     (provider, delivery_id, instance_id, received_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![provider.as_str(), delivery_id, instance_id, now_ms],
                )
                .map_err(|_| db_error())?;
            Ok(inserted == 1)
        })
    }

    // -------------------------------------------------------------------------
    // Preview routes & branch-delete teardown
    // -------------------------------------------------------------------------

    /// Create or atomically update a Worker preview route for `(instance_id, worker_id, branch)`.
    pub fn upsert_preview_route(
        &self,
        input: UpsertPreviewRoute<'_>,
    ) -> Result<WorkerPreviewRouteRecord, PlatformError> {
        validate_non_empty(input.id, 128, "Preview route ID is invalid")?;
        validate_branch_or_ref(input.branch)?;
        validate_hostname(input.hostname)?;
        validate_non_negative_ms(input.now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            if let Some(owner) = read_preview_by_hostname(tx, input.hostname)?
                && (owner.instance_id != input.instance_id
                    || owner.worker_id != input.worker_id
                    || owner.branch != input.branch)
            {
                return Err(PlatformError::new(
                    ErrorCode::RouteConflict,
                    "Preview hostname is already claimed by another Worker or branch",
                ));
            }
            tx.execute(
                "INSERT INTO worker_preview_routes
                 (id, instance_id, worker_id, branch, hostname, version_id,
                  created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT(instance_id, worker_id, branch) DO UPDATE SET
                   hostname = excluded.hostname,
                   version_id = excluded.version_id,
                   updated_at_ms = excluded.updated_at_ms",
                params![
                    input.id,
                    input.instance_id,
                    input.worker_id,
                    input.branch,
                    input.hostname,
                    input.version_id,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            read_preview_by_hostname(tx, input.hostname)?
                .ok_or_else(|| not_found("Preview route was not found"))
        })
    }

    /// Look up one preview route by its canonical lowercase hostname.
    pub fn get_preview_route_by_hostname(
        &self,
        instance_id: InstanceId,
        hostname: &str,
    ) -> Result<Option<WorkerPreviewRouteRecord>, PlatformError> {
        validate_hostname(hostname)?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            Ok(read_preview_by_hostname(conn, hostname)?
                .filter(|route| route.instance_id == instance_id))
        })
    }

    /// List preview routes for an instance, optionally filtered to one Worker.
    pub fn list_preview_routes(
        &self,
        instance_id: InstanceId,
        worker_id: Option<WorkerId>,
    ) -> Result<Vec<WorkerPreviewRouteRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, instance_id, worker_id, branch, hostname, version_id,
                            created_at_ms, updated_at_ms
                     FROM worker_preview_routes
                     WHERE instance_id = ?1 AND (?2 IS NULL OR worker_id = ?2)
                     ORDER BY created_at_ms DESC, id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, worker_id], map_preview_route)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Delete one preview route by ID. Returns `true` if a row was deleted.
    pub fn delete_preview_route(
        &self,
        instance_id: InstanceId,
        preview_id: &str,
    ) -> Result<bool, PlatformError> {
        validate_non_empty(preview_id, 128, "Preview route ID is invalid")?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let deleted = tx
                .execute(
                    "DELETE FROM worker_preview_routes WHERE id = ?1 AND instance_id = ?2",
                    params![preview_id, instance_id],
                )
                .map_err(|_| db_error())?;
            Ok(deleted > 0)
        })
    }

    /// Atomically remove preview routes and cancel all in-flight build jobs for a deleted branch.
    pub fn teardown_branch_preview(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        branch: &str,
        now_ms: i64,
    ) -> Result<BranchTeardownResult, PlatformError> {
        validate_branch_or_ref(branch)?;
        validate_non_negative_ms(now_ms)?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let deleted_routes = tx
                .execute(
                    "DELETE FROM worker_preview_routes
                     WHERE instance_id = ?1 AND worker_id = ?2 AND branch = ?3",
                    params![instance_id, worker_id, branch],
                )
                .map_err(|_| db_error())?;
            let canceled_jobs = tx
                .execute(
                    "UPDATE build_jobs
                     SET status = 'canceled', lease_owner = NULL, lease_expires_at_ms = NULL,
                         error_code = 'BRANCH_DELETED', updated_at_ms = ?4
                     WHERE instance_id = ?1 AND worker_id = ?2 AND branch = ?3
                       AND status IN ('queued', 'initializing', 'running')",
                    params![instance_id, worker_id, branch, now_ms],
                )
                .map_err(|_| db_error())?;
            Ok(BranchTeardownResult {
                deleted_routes,
                canceled_jobs,
            })
        })
    }

    // -------------------------------------------------------------------------
    // Version provenance
    // -------------------------------------------------------------------------

    /// Persist immutable provenance metadata for a published Worker version.
    pub fn record_version_provenance(
        &self,
        input: NewVersionProvenance<'_>,
    ) -> Result<VersionProvenanceRecord, PlatformError> {
        if let Some(url) = input.repo_url {
            validate_non_empty(url, 2048, "Provenance repo_url is invalid")?;
        }
        if let Some(oid) = input.commit_oid {
            validate_oid(oid)?;
        }
        if let Some(branch) = input.branch {
            validate_branch_or_ref(branch)?;
        }
        validate_subdir(input.subdir)?;
        if let Some(build_uuid) = input.build_uuid {
            validate_non_empty(build_uuid, 128, "Provenance build_uuid is invalid")?;
        }
        if let Some(template_id) = input.template_id {
            validate_non_empty(template_id, 128, "Provenance template_id is invalid")?;
        }
        validate_non_negative_ms(input.now_ms)?;

        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            tx.execute(
                "INSERT INTO version_provenance
                 (version_id, instance_id, source_kind, repo_url, commit_oid, branch,
                  subdir, build_uuid, template_id, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    input.version_id,
                    input.instance_id,
                    input.source_kind.as_str(),
                    input.repo_url,
                    input.commit_oid,
                    input.branch,
                    input.subdir,
                    input.build_uuid,
                    input.template_id,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            read_version_provenance(tx, input.instance_id, input.version_id)?
                .ok_or_else(|| not_found("Version provenance was not found"))
        })
    }

    /// Read provenance for one Worker version (preserved across rollbacks).
    pub fn get_version_provenance(
        &self,
        instance_id: InstanceId,
        version_id: VersionId,
    ) -> Result<Option<VersionProvenanceRecord>, PlatformError> {
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            read_version_provenance(conn, instance_id, version_id)
        })
    }

    /// List provenance records for a Worker's versions ordered newest first.
    pub fn list_provenance_for_worker(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        limit: usize,
    ) -> Result<Vec<VersionProvenanceRecord>, PlatformError> {
        let limit = i64::try_from(normalize_limit(limit)).map_err(|_| db_error())?;
        self.db.with_read(|conn| {
            require_instance(conn, instance_id)?;
            let mut stmt = conn
                .prepare(
                    "SELECT p.version_id, p.instance_id, p.source_kind, p.repo_url,
                            p.commit_oid, p.branch, p.subdir, p.build_uuid,
                            p.template_id, p.created_at_ms
                     FROM version_provenance p
                     JOIN worker_versions v ON v.id = p.version_id
                     WHERE p.instance_id = ?1 AND v.worker_id = ?2
                     ORDER BY p.created_at_ms DESC, p.version_id DESC
                     LIMIT ?3",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(params![instance_id, worker_id, limit], map_provenance)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }
}

fn compute_lease_expiry(now_ms: i64, lease_ttl_ms: i64) -> Result<i64, PlatformError> {
    if lease_ttl_ms <= 0 {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Build job lease TTL must be positive",
        ));
    }
    now_ms.checked_add(lease_ttl_ms).ok_or_else(|| {
        PlatformError::new(
            ErrorCode::ConfigInvalid,
            "Build job lease expiry timestamp overflowed",
        )
    })
}

fn require_connection(
    conn: &Connection,
    instance_id: InstanceId,
    connection_id: &str,
) -> Result<BuildConnectionRecord, PlatformError> {
    read_connection(conn, instance_id, connection_id)?
        .ok_or_else(|| not_found("Build connection was not found"))
}

fn read_connection(
    conn: &Connection,
    instance_id: InstanceId,
    connection_id: &str,
) -> Result<Option<BuildConnectionRecord>, PlatformError> {
    conn.query_row(
        "SELECT id, instance_id, worker_id, repo_source_kind, repo_id, repo_url,
                branch, subdir, build_command, root_dir, preview_enabled,
                webhook_secret_sha256, created_at_ms, updated_at_ms
         FROM build_connections
         WHERE id = ?1 AND instance_id = ?2",
        params![connection_id, instance_id],
        map_connection,
    )
    .optional()
    .map_err(|_| db_error())
}

pub(super) fn require_build_job(
    conn: &Connection,
    instance_id: InstanceId,
    build_uuid: &str,
) -> Result<BuildJobRecord, PlatformError> {
    read_build_job(conn, instance_id, build_uuid)?
        .ok_or_else(|| not_found("Build job was not found"))
}

fn read_build_job(
    conn: &Connection,
    instance_id: InstanceId,
    build_uuid: &str,
) -> Result<Option<BuildJobRecord>, PlatformError> {
    conn.query_row(
        "SELECT build_uuid, instance_id, connection_id, hook_id, worker_id,
                trigger_kind, commit_oid, branch, status, lease_owner,
                lease_expires_at_ms, version_id, preview_route_id,
                log_artifact_sha256, error_code, created_at_ms, updated_at_ms
         FROM build_jobs
         WHERE build_uuid = ?1 AND instance_id = ?2",
        params![build_uuid, instance_id],
        map_build_job,
    )
    .optional()
    .map_err(|_| db_error())
}

fn read_preview_by_hostname(
    conn: &Connection,
    hostname: &str,
) -> Result<Option<WorkerPreviewRouteRecord>, PlatformError> {
    conn.query_row(
        "SELECT id, instance_id, worker_id, branch, hostname, version_id,
                created_at_ms, updated_at_ms
         FROM worker_preview_routes
         WHERE hostname = ?1",
        [hostname],
        map_preview_route,
    )
    .optional()
    .map_err(|_| db_error())
}

fn read_version_provenance(
    conn: &Connection,
    instance_id: InstanceId,
    version_id: VersionId,
) -> Result<Option<VersionProvenanceRecord>, PlatformError> {
    conn.query_row(
        "SELECT version_id, instance_id, source_kind, repo_url, commit_oid, branch,
                subdir, build_uuid, template_id, created_at_ms
         FROM version_provenance
         WHERE version_id = ?1 AND instance_id = ?2",
        params![version_id, instance_id],
        map_provenance,
    )
    .optional()
    .map_err(|_| db_error())
}

fn map_connection(row: &Row<'_>) -> rusqlite::Result<BuildConnectionRecord> {
    let source_raw: String = row.get(3)?;
    let repo_source_kind = RepoSourceKind::parse(&source_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let preview_flag: i64 = row.get(10)?;
    Ok(BuildConnectionRecord {
        id: row.get(0)?,
        instance_id: row.get(1)?,
        worker_id: row.get(2)?,
        repo_source_kind,
        repo_id: row.get(4)?,
        repo_url: row.get(5)?,
        branch: row.get(6)?,
        subdir: row.get(7)?,
        build_command: row.get(8)?,
        root_dir: row.get(9)?,
        preview_enabled: preview_flag != 0,
        webhook_secret_sha256: row.get(11)?,
        created_at_ms: row.get(12)?,
        updated_at_ms: row.get(13)?,
    })
}

pub(super) fn map_build_job(row: &Row<'_>) -> rusqlite::Result<BuildJobRecord> {
    let trigger_raw: String = row.get(5)?;
    let trigger_kind = BuildTriggerKind::parse(&trigger_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let status_raw: String = row.get(8)?;
    let status = BuildJobStatus::parse(&status_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(BuildJobRecord {
        build_uuid: row.get(0)?,
        instance_id: row.get(1)?,
        connection_id: row.get(2)?,
        hook_id: row.get(3)?,
        worker_id: row.get(4)?,
        trigger_kind,
        commit_oid: row.get(6)?,
        branch: row.get(7)?,
        status,
        lease_owner: row.get(9)?,
        lease_expires_at_ms: row.get(10)?,
        version_id: row.get(11)?,
        preview_route_id: row.get(12)?,
        log_artifact_sha256: row.get(13)?,
        error_code: row.get(14)?,
        created_at_ms: row.get(15)?,
        updated_at_ms: row.get(16)?,
    })
}

fn map_preview_route(row: &Row<'_>) -> rusqlite::Result<WorkerPreviewRouteRecord> {
    Ok(WorkerPreviewRouteRecord {
        id: row.get(0)?,
        instance_id: row.get(1)?,
        worker_id: row.get(2)?,
        branch: row.get(3)?,
        hostname: row.get(4)?,
        version_id: row.get(5)?,
        created_at_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

fn map_provenance(row: &Row<'_>) -> rusqlite::Result<VersionProvenanceRecord> {
    let source_raw: String = row.get(2)?;
    let source_kind = BuildTriggerKind::parse(&source_raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(VersionProvenanceRecord {
        version_id: row.get(0)?,
        instance_id: row.get(1)?,
        source_kind,
        repo_url: row.get(3)?,
        commit_oid: row.get(4)?,
        branch: row.get(5)?,
        subdir: row.get(6)?,
        build_uuid: row.get(7)?,
        template_id: row.get(8)?,
        created_at_ms: row.get(9)?,
    })
}
