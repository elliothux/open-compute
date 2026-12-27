use super::*;
use open_compute_core::WorkerId;

impl WorkflowRepository<'_> {
    /// List a bounded immutable version page, ordered by monotonic version number.
    pub fn versions(
        &self,
        instance: InstanceId,
        definition: WorkflowId,
        after: i64,
        limit: u32,
    ) -> Result<Vec<WorkflowVersion>, PlatformError> {
        if after < 0 || limit == 0 || limit > 1000 {
            return Err(error(ErrorCode::LimitInvalid));
        }
        self.definition(instance, definition)?;
        self.db.with_read(|conn| {
            let mut statement = conn.prepare(&format!("{VERSION_SELECT} WHERE (SELECT instance_id FROM instance_identity)=?1 AND f.id=?2 AND v.version_number>?3 ORDER BY v.version_number LIMIT ?4")).map_err(sql_error)?;
            let versions = statement.query_map(params![instance,definition,after,limit], version_row).map_err(sql_error)?.collect::<Result<Vec<_>,_>>().map_err(sql_error)?;
            for version in &versions {
                if version_digest(&version.target)? != version.target.descriptor_sha256 { return Err(invariant()); }
            }
            Ok(versions)
        })
    }

    /// Resume validation after a crash using a bounded, stable identity cursor.
    pub fn pending_versions(
        &self,
        after: Option<WorkflowVersionId>,
        limit: u32,
    ) -> Result<Vec<WorkflowVersion>, PlatformError> {
        if limit == 0 || limit > 1000 {
            return Err(error(ErrorCode::LimitInvalid));
        }
        self.db.with_read(|conn| {
            let mut statement = conn.prepare(&format!("{VERSION_SELECT} JOIN worker_versions d ON d.id=v.worker_version_id WHERE v.state='validating' AND d.state='ready' AND (?1 IS NULL OR v.id>?1) ORDER BY v.id LIMIT ?2")).map_err(sql_error)?;
            let versions = statement.query_map(params![after,limit], version_row).map_err(sql_error)?.collect::<Result<Vec<_>,_>>().map_err(sql_error)?;
            for version in &versions {
                if version_digest(&version.target)? != version.target.descriptor_sha256 { return Err(invariant()); }
            }
            Ok(versions)
        })
    }

    /// Freeze a ready same-instance version and protect it before asynchronous class validation.
    pub fn stage_version(
        &self,
        instance: InstanceId,
        definition: WorkflowId,
        version: VersionId,
        class_name: &str,
        now_ms: i64,
    ) -> Result<WorkflowVersion, PlatformError> {
        self.stage_version_inner(instance, definition, version, class_name, None, now_ms)
    }

    /// Freeze a version only while the exact upload-before-PUT reservation still owns admission.
    pub fn stage_reserved_version(
        &self,
        instance: InstanceId,
        definition: WorkflowId,
        version: VersionId,
        class_name: &str,
        reservation: &WorkflowDefinitionReservation,
        now_ms: i64,
    ) -> Result<WorkflowVersion, PlatformError> {
        if reservation.definition.id != definition
            || reservation.definition.instance_id != instance
            || reservation.definition.reserved_class_name.as_deref() != Some(class_name)
        {
            return Err(invariant());
        }
        self.stage_version_inner(
            instance,
            definition,
            version,
            class_name,
            Some((reservation.owner.as_str(), reservation.fence)),
            now_ms,
        )
    }

    fn stage_version_inner(
        self,
        instance: InstanceId,
        definition: WorkflowId,
        version: VersionId,
        class_name: &str,
        reservation: Option<(&str, i64)>,
        now_ms: i64,
    ) -> Result<WorkflowVersion, PlatformError> {
        validate_class_name(class_name)?;
        self.db.with_immediate(|tx| {
            let definition_row = tx.query_row(&format!("{DEFINITION_SELECT} WHERE id=?1 AND (SELECT instance_id FROM instance_identity)=?2"),
                params![definition,instance], definition_row).optional().map_err(sql_error)?
                .ok_or_else(||error(ErrorCode::WorkflowNotFound))?;
            if !matches!(definition_row.state, ResourceState::Creating|ResourceState::Ready) {
                return Err(error(ErrorCode::WorkflowNotReady));
            }
            match reservation {
                Some((owner, fence))
                    if definition_row.reserved_class_name.as_deref() == Some(class_name)
                        && definition_row.reservation_owner.as_deref() == Some(owner)
                        && definition_row.reservation_fence == fence
                        && definition_row.reservation_state.is_some() =>
                {
                    let changed = tx.execute(
                        "UPDATE workflow_definitions SET reservation_state='bound',updated_at_ms=?4
                         WHERE id=?1 AND reservation_owner=?2 AND reservation_fence=?3
                         AND reservation_state IN ('reserved','bound')",
                        params![definition,owner,fence,now_ms],
                    ).map_err(sql_error)?;
                    if changed != 1 {
                        return Err(error(ErrorCode::WorkflowVersionNotReady));
                    }
                }
                None if definition_row.reserved_class_name.is_none() => {}
                _ => {
                    return Err(error(ErrorCode::WorkflowVersionNotReady));
                }
            }
            let version: (WorkerId, VersionId, [u8; 32], i64) = tx.query_row("SELECT w.id,d.id,d.worker_code_sha256,d.loader_schema_version
                FROM worker_versions d JOIN workers w ON w.id=d.worker_id
                WHERE d.id=?1 AND (SELECT instance_id FROM instance_identity)=?2
                  AND (d.state='ready' OR (?3 IS NOT NULL AND d.state='validating')) AND w.deleted_at_ms IS NULL",
                params![version,instance,reservation.map(|value| value.0)], |row| {
                    Ok((row.get::<_, WorkerId>(0)?,row.get::<_, VersionId>(1)?,digest(row,2)?,row.get::<_,i64>(3)?))
                }).optional().map_err(sql_error)?.ok_or_else(||error(ErrorCode::WorkflowVersionNotReady))?;
            if let Some((owner, fence)) = reservation {
                let existing = tx.query_row(&format!("{VERSION_SELECT} WHERE v.definition_id=?1 AND v.worker_version_id=?2
                    AND v.class_name=?3 AND v.reservation_owner=?4 AND v.reservation_fence=?5"),
                    params![definition,version.1,class_name,owner,fence],version_row)
                    .optional().map_err(sql_error)?;
                if let Some(existing) = existing {
                    if version_digest(&existing.target)? != existing.target.descriptor_sha256 { return Err(invariant()); }
                    return Ok(existing);
                }
            }
            let version_number: i64 = tx.query_row("SELECT coalesce(MAX(version_number),0)+1 FROM workflow_versions WHERE definition_id=?1",
                [definition],|row|row.get(0)).map_err(sql_error)?;
            if version_number > 10000 { return Err(error(ErrorCode::QuotaExceeded)); }
            let mut target = WorkflowTarget { instance_id: instance, definition_id: definition,
                definition_name: definition_row.name, workflow_version_id: WorkflowVersionId::generate(),
                worker_id: version.0, worker_version_id: version.1, worker_code_sha256: version.2,
                class_name: class_name.into(), loader_schema_version: version.3, capability_version: 1,
                descriptor_sha256: [0;32] };
            target.descriptor_sha256 = version_digest(&target)?;
            tx.execute("INSERT INTO workflow_versions(id,definition_id,version_number,state,worker_id,worker_version_id,
                class_name,reservation_owner,reservation_fence,worker_code_sha256,loader_schema_version,
                capability_version,descriptor_sha256,created_at_ms)
                VALUES(?1,?2,?3,'staging',?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)", params![target.workflow_version_id,
                definition,version_number,target.worker_id,target.worker_version_id,
                class_name,reservation.map(|value| value.0),reservation.map(|value| value.1),
                target.worker_code_sha256.as_slice(),target.loader_schema_version,1,target.descriptor_sha256.as_slice(),now_ms]).map_err(sql_error)?;
            tx.execute("UPDATE workflow_versions SET state='validating' WHERE id=?1",[target.workflow_version_id]).map_err(sql_error)?;
            Ok(WorkflowVersion { target, version_number, state: VersionState::Validating,
                created_at_ms: now_ms, rejection_code: None,
                reservation_owner: reservation.map(|value| value.0.to_owned()),
                reservation_fence: reservation.map(|value| value.1) })
        })
    }

    /// Read an immutable version and verify its canonical frozen descriptor.
    pub fn version(
        &self,
        instance: InstanceId,
        id: WorkflowVersionId,
    ) -> Result<WorkflowVersion, PlatformError> {
        let version = self.db.with_read(|conn| {
            conn.query_row(
                &format!("{VERSION_SELECT} WHERE (SELECT instance_id FROM instance_identity)=?1 AND v.id=?2"),
                params![instance, id],
                version_row,
            )
            .optional()
            .map_err(sql_error)?
            .ok_or_else(|| error(ErrorCode::WorkflowVersionNotReady))
        })?;
        if version_digest(&version.target)? != version.target.descriptor_sha256 {
            return Err(invariant());
        }
        Ok(version)
    }

    /// Commit a proven class, or retain a rejected version without disturbing an older current version.
    pub fn finish_version(
        &self,
        instance: InstanceId,
        id: WorkflowVersionId,
        accepted: bool,
        now_ms: i64,
    ) -> Result<WorkflowVersion, PlatformError> {
        self.db.with_immediate(|tx| {
            let version = tx.query_row(&format!("{VERSION_SELECT} WHERE (SELECT instance_id FROM instance_identity)=?1 AND v.id=?2"),
                params![instance,id],version_row).optional().map_err(sql_error)?
                .ok_or_else(||error(ErrorCode::WorkflowVersionNotReady))?;
            if version.state == if accepted { VersionState::Ready } else { VersionState::Rejected } { return Ok(Ok(version)); }
            if version.state != VersionState::Validating { return Err(error(ErrorCode::WorkflowVersionNotReady)); }
            let mut deterministic_err: Option<PlatformError> = None;
            let mut rejection_code = "WORKFLOW_VERSION_NOT_READY";
            if accepted {
                let worker_status: Option<(bool, bool)> = tx
                    .query_row(
                        "SELECT d.state = 'ready', w.deleted_at_ms IS NOT NULL
                         FROM worker_versions d
                         JOIN workers w ON w.id = d.worker_id
                         WHERE d.id = ?1",
                        [version.target.worker_version_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(sql_error)?;
                let Some((worker_ready, worker_deleted)) = worker_status else {
                    return Ok(Err(error(ErrorCode::WorkflowVersionNotReady)));
                };
                if !worker_ready {
                    return Ok(Err(error(ErrorCode::WorkflowVersionNotReady)));
                }
                if worker_deleted {
                    rejection_code = "WORKER_DELETED";
                    deterministic_err = Some(PlatformError::new(
                        ErrorCode::WorkerDeleted,
                        "Worker is tombstoned",
                    ));
                }
            }
            let definition = tx.query_row(
                &format!("{DEFINITION_SELECT} WHERE id=?1 AND (SELECT instance_id FROM instance_identity)=?2"),
                params![version.target.definition_id,instance],
                definition_row,
            ).map_err(sql_error)?;
            let reservation_is_current = match (&version.reservation_owner, version.reservation_fence) {
                (Some(owner), Some(fence)) => definition.reserved_class_name.as_deref()
                    == Some(version.target.class_name.as_str())
                    && definition.reservation_owner.as_deref() == Some(owner.as_str())
                    && definition.reservation_fence == fence,
                (None, None) => definition.reserved_class_name.is_none(),
                _ => false,
            };
            if accepted
                && reservation_is_current
                && deterministic_err.is_none()
                && let Some(current_version_id) = definition.current_version_id
            {
                let current_row: Option<(String, String, Option<i64>)> = tx
                    .query_row(
                        "SELECT wf.class_name, wf.worker_id, w.deleted_at_ms
                         FROM workflow_versions wf
                         JOIN workers w ON w.id = wf.worker_id
                         WHERE wf.id = ?1",
                        [current_version_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(sql_error)?;
                if let Some((current_class, current_worker, owner_deleted_at)) = current_row {
                    if owner_deleted_at.is_none()
                        && current_worker != version.target.worker_id.to_string()
                    {
                        rejection_code = "WORKFLOW_NAME_CONFLICT";
                        deterministic_err = Some(PlatformError::new(
                            ErrorCode::WorkflowNameConflict,
                            "Workflow definition is owned by another Worker",
                        ));
                    } else if current_class != version.target.class_name {
                        let has_cross_script_ref: bool = tx
                            .query_row(
                                "SELECT EXISTS(
                                    SELECT 1 FROM workflow_bindings b
                                    JOIN worker_versions d ON d.id = b.version_id
                                    JOIN workers caller ON caller.id = d.worker_id
                                    WHERE b.definition_id = ?1
                                      AND b.class_name != ?2
                                      AND caller.id != ?3
                                      AND caller.deleted_at_ms IS NULL
                                      AND d.deleted_at_ms IS NULL
                                      AND d.state IN ('staging', 'validating', 'ready')
                                )",
                                params![
                                    version.target.definition_id,
                                    version.target.class_name,
                                    version.target.worker_id
                                ],
                                |row| row.get(0),
                            )
                            .map_err(sql_error)?;
                        if has_cross_script_ref {
                            rejection_code = "RESOURCE_REFERENCED";
                            deterministic_err = Some(PlatformError::new(
                                ErrorCode::ResourceReferenced,
                                "Workflow class is retained by another Worker version",
                            ));
                        }
                    }
                }
            }
            if accepted && reservation_is_current && deterministic_err.is_none() {
                tx.execute("UPDATE workflow_versions SET state='ready',ready_at_ms=?2 WHERE id=?1 AND state='validating'",
                    params![id,now_ms]).map_err(sql_error)?;
                let changed = tx.execute("UPDATE workflow_definitions SET state='ready',availability='healthy',availability_code=NULL,
                    reserved_class_name=NULL,reservation_owner=NULL,reservation_state=NULL,reservation_created_definition=NULL,
                    current_version_id=?2,updated_at_ms=?3 WHERE id=?1 AND state IN ('creating','ready')
                    AND (current_version_id IS NULL OR (SELECT version_number FROM workflow_versions WHERE id=current_version_id)<?4)",
                    params![version.target.definition_id,id,now_ms,version.version_number]).map_err(sql_error)?;
                if changed != 1 && version.reservation_owner.is_some() {
                    return Err(invariant());
                }
            } else {
                tx.execute("UPDATE workflow_versions SET state='rejected',rejected_at_ms=?2,rejection_code=?3
                    WHERE id=?1 AND state='validating'",params![id,now_ms,rejection_code]).map_err(sql_error)?;
                if let (Some(owner), Some(fence)) =
                    (&version.reservation_owner, version.reservation_fence)
                    && reservation_is_current
                {
                    let other_active = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM workflow_versions
                             WHERE definition_id=?1 AND reservation_owner=?2 AND reservation_fence=?3
                               AND id!=?4 AND state IN ('staging','validating','ready'))",
                            params![
                                version.target.definition_id,
                                owner,
                                fence,
                                id
                            ],
                            |row| row.get::<_, bool>(0),
                        )
                        .map_err(sql_error)?;
                    if !other_active {
                        let cleared = tx
                            .execute(
                                "UPDATE workflow_definitions SET reserved_class_name=NULL,
                                 reservation_owner=NULL,reservation_state=NULL,
                                 reservation_created_definition=NULL,updated_at_ms=?5
                                 WHERE (SELECT instance_id FROM instance_identity)=?1 AND id=?2 AND reservation_owner=?3
                                   AND reservation_fence=?4 AND state IN ('creating','ready')",
                                params![
                                    instance,
                                    version.target.definition_id,
                                    owner,
                                    fence,
                                    now_ms
                                ],
                            )
                            .map_err(sql_error)?;
                        if cleared != 1 {
                            return Err(invariant());
                        }
                    }
                }
            }
            if let Some(err) = deterministic_err {
                return Ok(Err(err));
            }
            tx.query_row(&format!("{VERSION_SELECT} WHERE v.id=?1"),[id],version_row)
                .map_err(sql_error)
                .map(Ok)
        })?
    }

    pub(crate) fn check_versions_batch_tx(
        tx: &rusqlite::Transaction<'_>,
        instance: InstanceId,
        ids: &[WorkflowVersionId],
    ) -> Result<
        Result<
            Vec<(WorkflowVersion, WorkflowDefinition)>,
            (
                Vec<(WorkflowVersion, WorkflowDefinition)>,
                WorkflowVersionId,
                &'static str,
                PlatformError,
            ),
        >,
        PlatformError,
    > {
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        let mut entries = Vec::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let version = tx
                .query_row(
                    &format!("{VERSION_SELECT} WHERE (SELECT instance_id FROM instance_identity)=?1 AND v.id=?2"),
                    params![instance, id],
                    version_row,
                )
                .optional()
                .map_err(sql_error)?
                .ok_or_else(|| error(ErrorCode::WorkflowVersionNotReady))?;
            let definition = tx
                .query_row(
                    &format!("{DEFINITION_SELECT} WHERE id=?1 AND (SELECT instance_id FROM instance_identity)=?2"),
                    params![version.target.definition_id, instance],
                    definition_row,
                )
                .map_err(sql_error)?;
            entries.push((version, definition));
        }
        let mut failure: Option<(WorkflowVersionId, &'static str, PlatformError)> = None;
        for (version, definition) in &entries {
            if version.state == VersionState::Ready {
                continue;
            }
            if version.state != VersionState::Validating {
                failure = Some((
                    version.target.workflow_version_id,
                    "WORKFLOW_VERSION_NOT_READY",
                    error(ErrorCode::WorkflowVersionNotReady),
                ));
                break;
            }
            if let Some((code, err)) = check_finish_acceptance(tx, version, definition)? {
                failure = Some((version.target.workflow_version_id, code, err));
                break;
            }
        }
        if let Some((failing_id, failing_code, err)) = failure {
            Ok(Err((entries, failing_id, failing_code, err)))
        } else {
            Ok(Ok(entries))
        }
    }

    pub(crate) fn reject_versions_batch_tx(
        tx: &rusqlite::Transaction<'_>,
        instance: InstanceId,
        entries: &[(WorkflowVersion, WorkflowDefinition)],
        failing_id: WorkflowVersionId,
        failing_code: &str,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        for (version, definition) in entries {
            if version.state == VersionState::Validating {
                let code = if version.target.workflow_version_id == failing_id {
                    failing_code
                } else {
                    "WORKFLOW_VERSION_NOT_READY"
                };
                reject_clear_and_tombstone(tx, instance, version, definition, code, now_ms)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_validated_versions_batch_tx(
        tx: &rusqlite::Transaction<'_>,
        entries: &[(WorkflowVersion, WorkflowDefinition)],
        now_ms: i64,
    ) -> Result<Vec<WorkflowVersion>, PlatformError> {
        let mut committed = Vec::with_capacity(entries.len());
        for (version, _) in entries {
            let id = version.target.workflow_version_id;
            if version.state == VersionState::Validating {
                tx.execute(
                    "UPDATE workflow_versions SET state='ready',ready_at_ms=?2 WHERE id=?1 AND state='validating'",
                    params![id, now_ms],
                )
                .map_err(sql_error)?;
                let changed = tx
                    .execute(
                        "UPDATE workflow_definitions SET state='ready',availability='healthy',availability_code=NULL,
                         reserved_class_name=NULL,reservation_owner=NULL,reservation_state=NULL,reservation_created_definition=NULL,
                         current_version_id=?2,updated_at_ms=?3 WHERE id=?1 AND state IN ('creating','ready')
                         AND (current_version_id IS NULL OR (SELECT version_number FROM workflow_versions WHERE id=current_version_id)<?4)",
                        params![version.target.definition_id, id, now_ms, version.version_number],
                    )
                    .map_err(sql_error)?;
                if changed != 1 && version.reservation_owner.is_some() {
                    return Err(invariant());
                }
            }
            let updated = tx
                .query_row(
                    &format!("{VERSION_SELECT} WHERE v.id=?1"),
                    [id],
                    version_row,
                )
                .map_err(sql_error)?;
            committed.push(updated);
        }
        Ok(committed)
    }

    /// Atomically reject validating Workflow versions, tombstone unreferenced rejected versions,
    /// and release unconsumed reservations inside one SQLite transaction.
    pub fn reject_and_tombstone_versions_batch(
        &self,
        instance: InstanceId,
        ids: &[WorkflowVersionId],
        reservations: &[WorkflowDefinitionReservation],
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            let mut rejected_entries = Vec::with_capacity(ids.len());
            for &id in ids {
                if !seen.insert(id) {
                    continue;
                }
                let Some(version) = tx
                    .query_row(
                        &format!("{VERSION_SELECT} WHERE (SELECT instance_id FROM instance_identity)=?1 AND v.id=?2"),
                        params![instance, id],
                        version_row,
                    )
                    .optional()
                    .map_err(sql_error)?
                else {
                    continue;
                };
                let definition = tx
                    .query_row(
                        &format!("{DEFINITION_SELECT} WHERE id=?1 AND (SELECT instance_id FROM instance_identity)=?2"),
                        params![version.target.definition_id, instance],
                        definition_row,
                    )
                    .map_err(sql_error)?;
                let id_str = id.to_string();
                match version.state {
                    VersionState::Staging | VersionState::Validating => {
                        tx.execute(
                            "UPDATE workflow_versions SET state='rejected',rejected_at_ms=?2,rejection_code='WORKFLOW_VERSION_NOT_READY'
                             WHERE id=?1 AND state IN ('staging','validating')",
                            params![&id_str, now_ms],
                        )
                        .map_err(sql_error)?;
                        tombstone_rejected_version_tx(tx, &id_str, now_ms)?;
                        rejected_entries.push((version, definition));
                    }
                    VersionState::Rejected => {
                        tombstone_rejected_version_tx(tx, &id_str, now_ms)?;
                        rejected_entries.push((version, definition));
                    }
                    VersionState::Deleting => {
                        tx.execute(
                            "UPDATE workflow_versions SET state='tombstoned',deleted_at_ms=?2 WHERE id=?1 AND state='deleting'",
                            params![&id_str, now_ms],
                        )
                        .map_err(sql_error)?;
                        rejected_entries.push((version, definition));
                    }
                    VersionState::Ready | VersionState::Tombstoned => {}
                }
            }
            for reservation in reservations {
                release_definition_reservation_tx(tx, instance, reservation, now_ms)?;
            }
            for (version, definition) in &rejected_entries {
                clear_reservation_if_unreferenced(tx, instance, version, definition, now_ms, false)?;
            }
            Ok(())
        })
    }

    /// Tombstone a rejected Workflow version whose parent Worker version failed validation
    /// so `version_referrers` and catalog integrity stay consistent across reopen.
    pub fn tombstone_rejected_version(
        &self,
        instance: InstanceId,
        id: WorkflowVersionId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let Some(state) = tx
                .query_row(
                    "SELECT v.state FROM workflow_versions v
                     WHERE (SELECT instance_id FROM instance_identity)=?1 AND v.id=?2",
                    params![instance, id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(sql_error)?
            else {
                return Ok(());
            };
            if state != "rejected" {
                return Ok(());
            }
            tombstone_rejected_version_tx(tx, &id.to_string(), now_ms)
        })
    }

    /// Release bounded noncurrent versions only after every live instance has released its pin.
    pub fn retire_unused_versions(&self, limit: u32, now_ms: i64) -> Result<u64, PlatformError> {
        if limit == 0 || limit > 1000 {
            return Err(error(ErrorCode::LimitInvalid));
        }
        self.db.with_immediate(|tx| {
            let mut statement = tx.prepare("SELECT v.id FROM workflow_versions v
                WHERE v.state IN ('ready','rejected') AND NOT EXISTS(SELECT 1 FROM workflow_definitions f WHERE f.current_version_id=v.id)
                AND NOT EXISTS(SELECT 1 FROM workflow_instance_referrers r WHERE r.workflow_version_id=v.id AND r.state!='released')
                ORDER BY v.created_at_ms,v.id LIMIT ?1").map_err(sql_error)?;
            let ids = statement.query_map([limit],|row|row.get::<_,String>(0)).map_err(sql_error)?
                .collect::<Result<Vec<_>,_>>().map_err(sql_error)?;
            for id in &ids {
                tx.execute("UPDATE workflow_versions SET state='deleting' WHERE id=?1",[id]).map_err(sql_error)?;
                tx.execute("UPDATE workflow_versions SET state='tombstoned',deleted_at_ms=?2 WHERE id=?1",params![id,now_ms]).map_err(sql_error)?;
            }
            Ok(ids.len() as u64)
        })
    }
}

fn is_reservation_current(version: &WorkflowVersion, definition: &WorkflowDefinition) -> bool {
    match (&version.reservation_owner, version.reservation_fence) {
        (Some(owner), Some(fence)) => {
            definition.reserved_class_name.as_deref() == Some(version.target.class_name.as_str())
                && definition.reservation_owner.as_deref() == Some(owner.as_str())
                && definition.reservation_fence == fence
        }
        (None, None) => definition.reserved_class_name.is_none(),
        _ => false,
    }
}

fn check_finish_acceptance(
    tx: &rusqlite::Transaction<'_>,
    version: &WorkflowVersion,
    definition: &WorkflowDefinition,
) -> Result<Option<(&'static str, PlatformError)>, PlatformError> {
    if !is_reservation_current(version, definition) {
        return Ok(Some((
            "WORKFLOW_VERSION_NOT_READY",
            PlatformError::new(
                ErrorCode::WorkflowVersionNotReady,
                "Workflow reservation fence is no longer current",
            ),
        )));
    }
    if let Some(current_version_id) = definition.current_version_id {
        let current_row: Option<(String, String, Option<i64>)> = tx
            .query_row(
                "SELECT wf.class_name, wf.worker_id, w.deleted_at_ms
                 FROM workflow_versions wf
                 JOIN workers w ON w.id = wf.worker_id
                 WHERE wf.id = ?1",
                [current_version_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(sql_error)?;
        if let Some((current_class, current_worker, owner_deleted_at)) = current_row {
            if owner_deleted_at.is_none() && current_worker != version.target.worker_id.to_string()
            {
                return Ok(Some((
                    "WORKFLOW_NAME_CONFLICT",
                    PlatformError::new(
                        ErrorCode::WorkflowNameConflict,
                        "Workflow definition is owned by another Worker",
                    ),
                )));
            } else if current_class != version.target.class_name {
                let has_cross_script_ref: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM workflow_bindings b
                            JOIN worker_versions d ON d.id = b.version_id
                            JOIN workers caller ON caller.id = d.worker_id
                            WHERE b.definition_id = ?1
                              AND b.class_name != ?2
                              AND caller.id != ?3
                              AND caller.deleted_at_ms IS NULL
                              AND d.deleted_at_ms IS NULL
                              AND d.state IN ('staging', 'validating', 'ready')
                        )",
                        params![
                            version.target.definition_id,
                            version.target.class_name,
                            version.target.worker_id
                        ],
                        |row| row.get(0),
                    )
                    .map_err(sql_error)?;
                if has_cross_script_ref {
                    return Ok(Some((
                        "RESOURCE_REFERENCED",
                        PlatformError::new(
                            ErrorCode::ResourceReferenced,
                            "Workflow class is retained by another Worker version",
                        ),
                    )));
                }
            }
        }
    }
    Ok(None)
}

fn reject_clear_and_tombstone(
    tx: &rusqlite::Transaction<'_>,
    instance: InstanceId,
    version: &WorkflowVersion,
    definition: &WorkflowDefinition,
    rejection_code: &str,
    now_ms: i64,
) -> Result<(), PlatformError> {
    let id = version.target.workflow_version_id;
    tx.execute(
        "UPDATE workflow_versions SET state='rejected',rejected_at_ms=?2,rejection_code=?3
         WHERE id=?1 AND state='validating'",
        params![id, now_ms, rejection_code],
    )
    .map_err(sql_error)?;
    clear_reservation_if_unreferenced(tx, instance, version, definition, now_ms, true)?;
    tombstone_rejected_version_tx(tx, &id.to_string(), now_ms)
}

fn clear_reservation_if_unreferenced(
    tx: &rusqlite::Transaction<'_>,
    instance: InstanceId,
    version: &WorkflowVersion,
    definition: &WorkflowDefinition,
    now_ms: i64,
    require_row: bool,
) -> Result<(), PlatformError> {
    let id = version.target.workflow_version_id;
    if let (Some(owner), Some(fence)) = (&version.reservation_owner, version.reservation_fence)
        && is_reservation_current(version, definition)
    {
        let other_active = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_versions
                 WHERE definition_id=?1 AND reservation_owner=?2 AND reservation_fence=?3
                   AND id!=?4 AND state IN ('staging','validating','ready'))",
                params![version.target.definition_id, owner, fence, id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(sql_error)?;
        if !other_active {
            let cleared = tx
                .execute(
                    "UPDATE workflow_definitions SET reserved_class_name=NULL,
                     reservation_owner=NULL,reservation_state=NULL,
                     reservation_created_definition=NULL,updated_at_ms=?5
                     WHERE (SELECT instance_id FROM instance_identity)=?1 AND id=?2 AND reservation_owner=?3
                       AND reservation_fence=?4 AND state IN ('creating','ready')",
                    params![instance, version.target.definition_id, owner, fence, now_ms],
                )
                .map_err(sql_error)?;
            if require_row && cleared != 1 {
                return Err(invariant());
            }
        }
    }
    Ok(())
}
