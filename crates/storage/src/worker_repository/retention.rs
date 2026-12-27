use super::*;

impl<'a> WorkerRepository<'a> {
    /// Register a typed version referrer. Future products must use this table.
    pub fn add_version_referrer(
        &self,
        version_id: VersionId,
        kind: &str,
        ref_id: &str,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        validate_referrer(kind, ref_id)?;
        self.db.with_immediate(|tx| {
            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM worker_versions WHERE id = ?1",
                    [version_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| db_error())?;
            if !state.is_some_and(|state| matches!(state.as_str(), "ready" | "rejected")) {
                return Err(PlatformError::new(
                    ErrorCode::VersionNotReady,
                    "version cannot accept a referrer in its current state",
                ));
            }
            tx.execute(
                "INSERT OR IGNORE INTO version_referrers
                 (version_id, kind, ref_id, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![version_id, kind, ref_id, now_ms],
            )
            .map_err(|_| db_error())?;
            Ok(())
        })
    }

    /// Remove a typed version referrer after its owner no longer needs replay/readback.
    pub fn remove_version_referrer(
        &self,
        version_id: VersionId,
        kind: &str,
        ref_id: &str,
    ) -> Result<(), PlatformError> {
        validate_referrer(kind, ref_id)?;
        self.db.with_immediate(|tx| {
            tx.execute(
                "DELETE FROM version_referrers
                 WHERE version_id = ?1 AND kind = ?2 AND ref_id = ?3",
                params![version_id, kind, ref_id],
            )
            .map_err(|_| db_error())?;
            Ok(())
        })
    }

    /// Enumerate every registered non-memory referrer for one version.
    pub fn version_referrers(
        &self,
        version_id: VersionId,
    ) -> Result<Vec<VersionReferrer>, PlatformError> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT version_id, kind, ref_id, created_at_ms
                     FROM version_referrers WHERE version_id = ?1
                     ORDER BY kind, ref_id",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([version_id], |row| {
                    Ok(VersionReferrer {
                        version_id: row.get(0)?,
                        kind: row.get(1)?,
                        ref_id: row.get(2)?,
                        created_at_ms: row.get(3)?,
                    })
                })
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Fence a non-active version in `SQLite` before waiting on in-memory pins.
    pub fn begin_version_delete(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<(), PlatformError> {
        self.begin_version_delete_checked(instance_id, worker_id, version_id, None)
    }

    /// Fence a non-active version inside one `BEGIN IMMEDIATE` transaction with optional rollback-window protection.
    pub fn begin_version_delete_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        rollback_policy: Option<VersionRollbackPolicy>,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            // Tombstoned Workers keep their versions until retention. The live-worker
            // guard would make those versions unreachable and pin their artifacts.
            let worker = read_worker_tx(tx, instance_id, worker_id)?;
            check_version_deletable_tx(tx, &worker, version_id, rollback_policy)?;
            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                    params![version_id, worker_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| db_error())?;
            if state.as_deref() == Some("deleting") {
                return Ok(());
            }
            let changed = tx
                .execute(
                    "UPDATE worker_versions SET state = 'deleting'
                 WHERE id = ?1 AND worker_id = ?2 AND state IN ('ready', 'rejected')",
                    params![version_id, worker_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(version_not_found());
            }
            Ok(())
        })
    }

    /// Finish a deleting version after its process-local pins drained.
    pub fn finalize_version_delete(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.finalize_version_delete_checked(
            instance_id,
            worker_id,
            version_id,
            None,
            request_id,
            now_ms,
        )
    }

    /// Finish a deleting version inside one `BEGIN IMMEDIATE` transaction with optional rollback-window protection.
    pub fn finalize_version_delete_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        rollback_policy: Option<VersionRollbackPolicy>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let worker = read_worker_tx(tx, instance_id, worker_id)?;
            let deleting: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM worker_versions
                        WHERE id = ?1 AND worker_id = ?2 AND state = 'deleting'
                    )",
                    params![version_id, worker_id],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if !deleting {
                return Err(version_not_found());
            }
            check_version_deletable_tx(tx, &worker, version_id, rollback_policy)?;
            delete_version_products(tx, version_id)?;
            let changed = tx
                .execute(
                    "UPDATE worker_versions SET state = 'tombstoned', deleted_at_ms = ?1
                 WHERE id = ?2 AND worker_id = ?3 AND state = 'deleting'",
                    params![now_ms, version_id, worker_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(version_not_found());
            }
            audit(
                tx,
                "version.delete",
                "version",
                &version_id.to_string(),
                request_id,
                br#"{"state":"tombstoned"}"#,
                now_ms,
            )?;
            Ok(())
        })
    }

    /// Tombstone synchronously when the caller has already proven no pins exist.
    pub fn tombstone_version(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.tombstone_version_checked(instance_id, worker_id, version_id, None, request_id, now_ms)
    }

    /// Centralized atomic version, asset, and secret cleanup inside one `BEGIN IMMEDIATE` transaction.
    ///
    /// Blocks deletion of versions referenced by active deployments, the optional rollback window,
    /// `version_referrers`, or unreleased `workflow_instance_referrers`.
    pub fn tombstone_version_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        rollback_policy: Option<VersionRollbackPolicy>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let worker = read_worker_tx(tx, instance_id, worker_id)?;
            check_version_deletable_tx(tx, &worker, version_id, rollback_policy)?;
            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                    params![version_id, worker_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| db_error())?;
            match state.as_deref() {
                Some("ready" | "rejected") => {
                    let fenced = tx
                        .execute(
                            "UPDATE worker_versions SET state = 'deleting'
                             WHERE id = ?1 AND worker_id = ?2 AND state IN ('ready', 'rejected')",
                            params![version_id, worker_id],
                        )
                        .map_err(|_| db_error())?;
                    if fenced != 1 {
                        return Err(version_not_found());
                    }
                }
                Some("deleting") => {}
                _ => return Err(version_not_found()),
            }
            delete_version_products(tx, version_id)?;
            let changed = tx
                .execute(
                    "UPDATE worker_versions SET state = 'tombstoned', deleted_at_ms = ?1
                     WHERE id = ?2 AND worker_id = ?3 AND state = 'deleting'",
                    params![now_ms, version_id, worker_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(version_not_found());
            }
            audit(
                tx,
                "version.delete",
                "version",
                &version_id.to_string(),
                request_id,
                br#"{"state":"tombstoned"}"#,
                now_ms,
            )
        })
    }

    /// List crash-recovery candidates left in `deleting`.
    pub fn deleting_versions(&self) -> Result<Vec<VersionId>, PlatformError> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM worker_versions WHERE state = 'deleting' ORDER BY id")
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([], |row| row.get(0))
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Re-enter a bounded batch of committed `deleting` rows after process restart.
    pub fn recover_deleting_versions(
        &self,
        request_id: RequestId,
        now_ms: i64,
        limit: u32,
    ) -> Result<u32, PlatformError> {
        if limit == 0 || limit > 10_000 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "delete recovery batch is invalid",
            ));
        }
        self.db.with_immediate(|tx| {
            let candidates = {
                let mut stmt = tx
                    .prepare(
                        "SELECT d.id
                         FROM worker_versions d
                         WHERE d.state = 'deleting'
                           AND NOT EXISTS (
                             SELECT 1 FROM workers w
                             JOIN worker_deployments active ON active.id = w.active_deployment_id
                             WHERE active.version_id = d.id
                           )
                           AND NOT EXISTS (
                             SELECT 1 FROM version_referrers r WHERE r.version_id = d.id
                           )
                           AND NOT EXISTS (
                             SELECT 1 FROM workflow_instance_referrers wir
                             WHERE wir.worker_version_id = d.id AND wir.state != 'released'
                           )
                         ORDER BY d.id LIMIT ?1",
                    )
                    .map_err(|_| db_error())?;
                let rows = stmt
                    .query_map([i64::from(limit)], |row| row.get::<_, VersionId>(0))
                    .map_err(|_| db_error())?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|_| db_error())?);
                }
                out
            };
            let mut recovered = 0_u32;
            for version in candidates {
                let version_id = version;
                delete_version_products(tx, version_id)?;
                let changed = tx
                    .execute(
                        "UPDATE worker_versions
                         SET state = 'tombstoned', deleted_at_ms = ?1
                         WHERE id = ?2 AND state = 'deleting'",
                        params![now_ms, version],
                    )
                    .map_err(|_| db_error())?;
                if changed == 1 {
                    audit(
                        tx,
                        "version.delete.recover",
                        "version",
                        &version.to_string(),
                        request_id,
                        br#"{"state":"tombstoned"}"#,
                        now_ms,
                    )?;
                    recovered = recovered.saturating_add(1);
                }
            }
            Ok(recovered)
        })
    }

    /// Remove expired idempotency rows and their registered version refs atomically.
    pub fn prune_expired_idempotency(&self, now_ms: i64, limit: u32) -> Result<u32, PlatformError> {
        if limit == 0 || limit > 10_000 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "idempotency prune batch is invalid",
            ));
        }
        self.db.with_immediate(|tx| {
            let instance_id: InstanceId = tx
                .query_row("SELECT instance_id FROM instance_identity", [], |row| {
                    row.get(0)
                })
                .map_err(|_| invariant())?;
            let expired = {
                let mut stmt = tx
                    .prepare(
                        "SELECT scope, idempotency_key, version_id
                         FROM control_idempotency
                         WHERE expires_at_ms <= ?1 ORDER BY expires_at_ms LIMIT ?2",
                    )
                    .map_err(|_| db_error())?;
                let rows = stmt
                    .query_map(params![now_ms, i64::from(limit)], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .map_err(|_| db_error())?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|_| db_error())?);
                }
                out
            };
            let mut pruned = 0_u32;
            for (scope, key, version) in expired {
                if let Some(version) = version {
                    tx.execute(
                        "DELETE FROM version_referrers
                         WHERE version_id = ?1 AND kind = 'control_idempotency' AND ref_id = ?2",
                        params![version, idempotency_ref_id(instance_id, &scope, &key)],
                    )
                    .map_err(|_| db_error())?;
                }
                pruned = pruned.saturating_add(
                    u32::try_from(
                        tx.execute(
                            "DELETE FROM control_idempotency
                             WHERE scope = ?1 AND idempotency_key = ?2
                               AND expires_at_ms <= ?3",
                            params![scope, key, now_ms],
                        )
                        .map_err(|_| db_error())?,
                    )
                    .unwrap_or(0),
                );
            }
            Ok(pruned)
        })
    }

    /// Select a bounded retention batch without mutating any row.
    pub fn retention_candidates(
        &self,
        now_ms: i64,
        min_age_ms: u64,
        retain_ready: u32,
        retain_rejected: u32,
        limit: u32,
    ) -> Result<Vec<RetentionCandidate>, PlatformError> {
        if retain_ready == 0
            || retain_rejected == 0
            || limit == 0
            || limit > 10_000
            || min_age_ms > i64::MAX as u64
        {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "version retention policy is invalid",
            ));
        }
        let cutoff = now_ms.saturating_sub(i64::try_from(min_age_ms).map_err(|_| invariant())?);
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT d.id, d.worker_id, (SELECT instance_id FROM instance_identity)
                     FROM worker_versions d JOIN workers w ON w.id = d.worker_id
                     WHERE d.state IN ('ready', 'rejected')
                       AND d.created_at_ms <= ?1
                       AND NOT EXISTS (
                         SELECT 1 FROM worker_deployments active
                         WHERE active.id=w.active_deployment_id AND active.version_id=d.id
                       )
                       AND NOT EXISTS (
                         SELECT 1 FROM version_referrers r WHERE r.version_id = d.id
                       )
                       AND NOT EXISTS (
                         SELECT 1 FROM workflow_instance_referrers wir
                         WHERE wir.worker_version_id = d.id AND wir.state != 'released'
                       )
                       AND (
                         w.deleted_at_ms IS NOT NULL
                         OR
                         (d.state = 'ready' AND (
                           SELECT count(*) FROM worker_versions newer
                           WHERE newer.worker_id = d.worker_id AND newer.state = 'ready'
                             AND newer.version_number > d.version_number
                         ) >= ?2)
                         OR
                         (d.state = 'rejected' AND (
                           SELECT count(*) FROM worker_versions newer
                           WHERE newer.worker_id = d.worker_id AND newer.state = 'rejected'
                             AND newer.version_number > d.version_number
                         ) >= ?3)
                       )
                     ORDER BY d.created_at_ms, d.id LIMIT ?4",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(
                    params![
                        cutoff,
                        i64::from(retain_ready),
                        i64::from(retain_rejected),
                        i64::from(limit)
                    ],
                    |row| {
                        Ok(RetentionCandidate {
                            instance_id: row.get(2)?,
                            worker_id: row.get(1)?,
                            version_id: row.get(0)?,
                        })
                    },
                )
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Return all artifact references still retained by non-tombstoned versions.
    pub fn referenced_artifacts(&self) -> Result<Vec<([u8; 32], u64)>, PlatformError> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT r.sha256, r.size
                     FROM version_object_refs r
                     JOIN worker_versions d ON d.id = r.version_id
                     WHERE d.state != 'tombstoned'
                     UNION
                     SELECT p.artifact_sha256, p.artifact_size
                     FROM version_python_prepared p
                     JOIN worker_versions d ON d.id = p.version_id
                     WHERE d.state != 'tombstoned'
                     UNION
                     SELECT DISTINCT o.sha256, o.size
                     FROM version_upload_objects o
                     JOIN version_uploads u ON u.id = o.session_id
                     WHERE o.verified = 1 AND u.status IN ('open', 'finalizing')
                     UNION
                     SELECT i.artifact_sha256, i.artifact_size FROM container_images i
                     WHERE i.snapshot_only=0 OR EXISTS (
                       SELECT 1 FROM container_instance_leases l
                       WHERE l.effective_image_sha256=i.manifest_sha256 AND l.state!='stopped')
                     UNION
                     SELECT i.artifact_sha256,i.artifact_size
                     FROM container_instance_leases l
                     JOIN json_each(l.directory_restores_json) d
                     JOIN container_snapshots s ON s.id=json_extract(d.value,'$.snapshotId')
                     JOIN container_images i ON i.manifest_sha256=s.image_sha256
                     WHERE l.state!='stopped'
                     UNION
                     SELECT artifact_sha256,artifact_size FROM container_snapshots
                     WHERE artifact_sha256 IS NOT NULL AND (state IN ('pending','ready') OR
                       (state='retiring' AND captured_at_ms IS NULL AND EXISTS (
                         SELECT 1 FROM container_instance_leases l
                         WHERE l.namespace_resource_id=container_snapshots.namespace_resource_id
                           AND l.object_id=container_snapshots.object_id
                           AND l.object_generation=container_snapshots.object_generation
                           AND l.lease_generation=container_snapshots.lease_generation
                           AND l.state!='stopped')))
                     UNION
                     SELECT artifact_sha256, artifact_size FROM container_registry_blobs",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([], |row| {
                    let digest: Vec<u8> = row.get(0)?;
                    let size: i64 = row.get(1)?;
                    Ok((digest, size))
                })
                .map_err(|_| db_error())?;
            let mut out = Vec::new();
            for row in rows {
                let (digest, size) = row.map_err(|_| db_error())?;
                out.push((
                    array32(&digest).map_err(|_| invariant())?,
                    u64::try_from(size).map_err(|_| db_error())?,
                ));
            }
            Ok(out)
        })
    }
}

fn check_version_deletable_tx(
    tx: &Transaction<'_>,
    worker: &WorkerRecord,
    version_id: VersionId,
    rollback_policy: Option<VersionRollbackPolicy>,
) -> Result<(), PlatformError> {
    let active_in_deployment: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM workers w
                JOIN worker_deployments d ON d.id = w.active_deployment_id
                WHERE d.version_id = ?1
            )",
            [version_id],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if worker.active_version_id == Some(version_id) || active_in_deployment {
        return Err(PlatformError::new(
            ErrorCode::VersionActive,
            "active version cannot be deleted",
        ));
    }
    let referenced: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM version_referrers WHERE version_id = ?1)",
            [version_id],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if referenced {
        return Err(PlatformError::new(
            ErrorCode::VersionReferenced,
            "version still has registered referrers",
        ));
    }
    let workflow_referenced: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM workflow_instance_referrers
                WHERE worker_version_id = ?1 AND state != 'released'
            )",
            [version_id],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if workflow_referenced {
        return Err(PlatformError::new(
            ErrorCode::VersionReferenced,
            "version still has unreleased Workflow instance referrers",
        ));
    }
    if let Some(policy) = rollback_policy {
        if policy.retain_ready == 0
            || policy.retain_rejected == 0
            || policy.min_age_ms > i64::MAX as u64
        {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "version retention policy is invalid",
            ));
        }
        if worker.deleted_at_ms.is_none() {
            let meta: Option<(String, i64, i64)> = tx
                .query_row(
                    "SELECT state, version_number, created_at_ms
                     FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                    params![version_id, worker.id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            if let Some((state, version_number, created_at_ms)) = meta {
                let min_age = i64::try_from(policy.min_age_ms).map_err(|_| invariant())?;
                let cutoff = policy.now_ms.saturating_sub(min_age);
                if created_at_ms > cutoff {
                    return Err(PlatformError::new(
                        ErrorCode::VersionReferenced,
                        "version is within the minimum retention age",
                    ));
                }
                let required_newer = match state.as_str() {
                    "ready" => Some(i64::from(policy.retain_ready)),
                    "rejected" => Some(i64::from(policy.retain_rejected)),
                    _ => None,
                };
                if let Some(required) = required_newer {
                    let newer_count: i64 = tx
                        .query_row(
                            "SELECT count(*) FROM worker_versions
                             WHERE worker_id = ?1 AND state = ?2 AND version_number > ?3",
                            params![worker.id, state, version_number],
                            |row| row.get(0),
                        )
                        .map_err(|_| db_error())?;
                    if newer_count < required {
                        return Err(PlatformError::new(
                            ErrorCode::VersionReferenced,
                            "version is protected by the Worker rollback window",
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn delete_version_products(tx: &Transaction<'_>, version: VersionId) -> Result<(), PlatformError> {
    for statement in [
        "DELETE FROM version_services WHERE version_id=?1",
        "DELETE FROM version_cron_declarations WHERE version_id=?1",
        "DELETE FROM version_cron_configs WHERE version_id=?1",
        "DELETE FROM version_queue_consumers WHERE version_id=?1",
        "DELETE FROM queue_producer_bindings WHERE version_id=?1",
        "DELETE FROM workflow_bindings WHERE version_id=?1",
        "DELETE FROM version_bindings WHERE version_id=?1",
        "DELETE FROM version_vars WHERE version_id=?1",
        "DELETE FROM version_secrets WHERE version_id=?1",
        "DELETE FROM version_python_prepared WHERE version_id=?1",
        "DELETE FROM version_legacy_digests WHERE version_id=?1",
        "DELETE FROM version_containers WHERE version_id=?1",
        "DELETE FROM worker_preview_routes WHERE version_id=?1",
        "DELETE FROM version_provenance WHERE version_id=?1",
    ] {
        tx.execute(statement, [version]).map_err(|_| db_error())?;
    }
    crate::assets::delete_version_assets(tx, version)
}
