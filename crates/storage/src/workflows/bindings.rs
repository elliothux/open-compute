use super::*;

impl WorkflowBindingDescriptor {
    /// Validate canonical binding fields without serializing or hashing.
    pub fn validate(&self) -> Result<(), PlatformError> {
        let name = self.name.as_bytes();
        if self.kind != open_compute_core::BindingKind::Workflow
            || self.schema_version != 1
            || self.capability_version != 1
            || self.definition_lifecycle_generation < 1
            || self.schedules.len() > 100
            || name.is_empty()
            || name.len() > 64
            || self.name.starts_with("__")
            || self.name.starts_with("OPEN_COMPUTE_")
            || !(name[0].is_ascii_alphabetic() || matches!(name[0], b'_' | b'$'))
            || !name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
        {
            return Err(error(ErrorCode::WorkflowBindingStale));
        }
        validate_class_name(&self.class_name)
            .map_err(|_| error(ErrorCode::WorkflowBindingStale))?;
        if self
            .schedules
            .windows(2)
            .any(|values| values[0] >= values[1])
            || self
                .schedules
                .iter()
                .any(|value| open_compute_core::CronSchedule::parse(value).is_err())
        {
            return Err(error(ErrorCode::WorkflowBindingStale));
        }
        Ok(())
    }

    /// Validate and hash the canonical binding identity used by `RuntimeSource` and the private backend.
    pub fn sha256(&self) -> Result<[u8; 32], PlatformError> {
        self.validate()?;
        Ok(Sha256::digest(serde_json::to_vec(self).map_err(|_| invariant())?).into())
    }
}

impl WorkflowRepository<'_> {
    /// Prepare an immutable binding from a ready same-instance definition, without inserting it yet.
    pub fn prepare_binding(
        &self,
        instance: InstanceId,
        version: VersionId,
        name: &str,
        definition: WorkflowId,
        class_name: &str,
        reservation_owner: Option<&str>,
        reservation_fence: Option<i64>,
        mut schedules: Vec<String>,
        now_ms: i64,
    ) -> Result<WorkflowBindingRecord, PlatformError> {
        let definition = self.definition(instance, definition)?;
        validate_class_name(class_name)?;
        if reservation_owner.is_some() != reservation_fence.is_some()
            || reservation_owner.is_some_and(|owner| owner.is_empty() || owner.len() > 128)
            || reservation_fence.is_some_and(|fence| fence < 1)
        {
            return Err(invariant());
        }
        match (reservation_owner, reservation_fence) {
            (Some(owner), Some(fence))
                if matches!(
                    definition.state,
                    ResourceState::Creating | ResourceState::Ready
                ) && definition.reserved_class_name.as_deref() == Some(class_name)
                    && definition.reservation_owner.as_deref() == Some(owner)
                    && definition.reservation_fence == fence
                    && definition.reservation_state.is_some() => {}
            (None, None)
                if definition.state == ResourceState::Ready
                    && definition.availability == ResourceAvailability::Healthy =>
            {
                let current = definition
                    .current_version_id
                    .ok_or_else(|| error(ErrorCode::WorkflowNotReady))?;
                let current = self.version(instance, current)?;
                if current.state != VersionState::Ready
                    || current.target.definition_id != definition.id
                    || current.target.class_name != class_name
                {
                    return Err(error(ErrorCode::WorkflowNotReady));
                }
                let owner_live: bool = self.db.with_read(|conn| {
                    conn.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM workers
                            WHERE id = ?1
                              AND (SELECT instance_id FROM instance_identity) = ?2
                              AND deleted_at_ms IS NULL
                        )",
                        params![current.target.worker_id, instance],
                        |row| row.get(0),
                    )
                    .map_err(sql_error)
                })?;
                if !owner_live {
                    return Err(error(ErrorCode::WorkflowNotReady));
                }
            }
            _ => return Err(error(ErrorCode::WorkflowNotReady)),
        }
        schedules.sort();
        schedules.dedup();
        let descriptor = WorkflowBindingDescriptor {
            kind: open_compute_core::BindingKind::Workflow,
            schema_version: 1,
            binding_id: BindingId::generate(),
            name: name.into(),
            definition_id: definition.id,
            definition_lifecycle_generation: definition.lifecycle_generation,
            class_name: class_name.to_owned(),
            capability_version: 1,
            schedules,
        };
        Ok(WorkflowBindingRecord {
            descriptor_sha256: descriptor.sha256()?,
            descriptor,
            version_id: version,
            reservation_owner: reservation_owner.map(str::to_owned),
            reservation_fence,
            created_at_ms: now_ms,
        })
    }

    /// Resolve a ready caller version and exact immutable descriptor before any public method.
    pub fn authorize_binding(
        &self,
        id: BindingId,
        version: VersionId,
        expected: &[u8; 32],
    ) -> Result<(InstanceId, WorkflowBindingRecord), PlatformError> {
        self.db.with_read(|conn| {
            let binding = conn.query_row(&format!("{BINDING_SELECT} JOIN worker_versions d ON d.id=b.version_id
                JOIN workflow_definitions f ON f.id=b.definition_id JOIN workflow_versions v ON v.id=f.current_version_id
                JOIN workers w ON w.id=d.worker_id
                JOIN workers owner ON owner.id=v.worker_id
                WHERE b.id=?1 AND b.version_id=?2 AND d.state='ready' AND d.deleted_at_ms IS NULL
                AND w.deleted_at_ms IS NULL AND owner.deleted_at_ms IS NULL
                AND EXISTS(SELECT 1 FROM instance_identity)
                AND b.definition_lifecycle_generation=f.lifecycle_generation AND f.state='ready'
                AND f.availability='healthy' AND v.state='ready' AND v.definition_id=f.id
                AND v.class_name=b.class_name"),params![id,version],binding_row)
                .optional().map_err(sql_error)?.ok_or_else(||error(ErrorCode::WorkflowBindingStale))?;
            if binding.descriptor_sha256 != *expected || binding.descriptor.sha256()? != *expected { return Err(error(ErrorCode::WorkflowBindingStale)); }
            let instance = conn.query_row("SELECT (SELECT instance_id FROM instance_identity) FROM workflow_definitions WHERE id=?1",
                [binding.descriptor.definition_id],|row|row.get(0)).map_err(sql_error)?;
            Ok((instance,binding))
        })
    }

    /// Prepare one binding mutation or replay its exact durably recorded response.
    pub fn begin_binding_operation(
        &self,
        binding: BindingId,
        operation: WorkflowOperationId,
        kind: &str,
        fingerprint: &[u8; 32],
        request_json: &[u8],
        now_ms: i64,
    ) -> Result<Option<Vec<u8>>, PlatformError> {
        if kind.is_empty()
            || kind.len() > 32
            || !kind
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
            || request_json.len() > 2 * 1024 * 1024
        {
            return Err(error(ErrorCode::WorkflowMethodUnsupported));
        }
        self.db.with_immediate(|tx| {
            let existing = tx.query_row(
                "SELECT binding_id,kind,fingerprint,request_json,state,response_json
                 FROM workflow_binding_operations WHERE operation_id=?1",
                [operation],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?, row.get::<_, String>(4)?, row.get::<_, Option<Vec<u8>>>(5)?)),
            ).optional().map_err(sql_error)?;
            if let Some((stored_binding, stored_kind, stored_fingerprint, stored_request, state, response)) = existing {
                if stored_binding != binding.to_string() || stored_kind != kind
                    || stored_fingerprint.as_slice() != fingerprint || stored_request != request_json
                {
                    return Err(invariant());
                }
                return match (state.as_str(), response) {
                    ("prepared", None) => {
                        let locked: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM workflow_binding_operation_locks
                             WHERE binding_id=?1 AND operation_id=?2)",
                            params![binding, operation],
                            |row| row.get(0),
                        ).map_err(sql_error)?;
                        if !locked { return Err(invariant()); }
                        Ok(None)
                    }
                    ("applied", Some(response)) => Ok(Some(response)),
                    _ => Err(invariant()),
                };
            }
            tx.execute(
                "INSERT INTO workflow_binding_operations(operation_id,binding_id,kind,fingerprint,request_json,state,
                 response_json,created_at_ms,updated_at_ms) VALUES(?1,?2,?3,?4,?5,'prepared',NULL,?6,?6)",
                params![operation, binding, kind, fingerprint.as_slice(), request_json, now_ms],
            ).map_err(sql_error)?;
            tx.execute(
                "INSERT INTO workflow_binding_operation_locks(binding_id,operation_id,created_at_ms) VALUES(?1,?2,?3)",
                params![binding, operation, now_ms],
            ).map_err(sql_error)?;
            Ok(None)
        })
    }

    /// Commit the exact response before acknowledging a binding mutation to workerd.
    pub fn finish_binding_operation(
        &self,
        binding: BindingId,
        operation: WorkflowOperationId,
        response_json: &[u8],
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        if response_json.len() > 2 * 1024 * 1024 {
            return Err(error(ErrorCode::WorkflowResultTooLarge));
        }
        self.db.with_immediate(|tx| {
            let state = tx.query_row(
                "SELECT state,response_json FROM workflow_binding_operations
                 WHERE operation_id=?1 AND binding_id=?2",
                params![operation, binding],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
            ).optional().map_err(sql_error)?.ok_or_else(invariant)?;
            if state.0 == "applied" {
                return if state.1.as_deref() == Some(response_json) {
                    Ok(())
                } else {
                    Err(invariant())
                };
            }
            if state.0 != "prepared" || state.1.is_some() {
                return Err(invariant());
            }
            let changed = tx.execute(
                "UPDATE workflow_binding_operations SET state='applied',response_json=?3,updated_at_ms=?4
                 WHERE operation_id=?1 AND binding_id=?2 AND state='prepared'",
                params![operation, binding, response_json, now_ms],
            ).map_err(sql_error)?;
            if changed != 1 { return Err(invariant()); }
            let removed = tx.execute(
                "DELETE FROM workflow_binding_operation_locks WHERE binding_id=?1 AND operation_id=?2",
                params![binding, operation],
            ).map_err(sql_error)?;
            if removed != 1 { return Err(invariant()); }
            Ok(())
        })
    }
}

pub(crate) fn insert_workflow_bindings(
    tx: &rusqlite::Transaction<'_>,
    version: VersionId,
    bindings: &[WorkflowBindingRecord],
) -> Result<(), PlatformError> {
    for binding in bindings {
        let descriptor = &binding.descriptor;
        if binding.version_id != version || descriptor.sha256()? != binding.descriptor_sha256 {
            return Err(invariant());
        }
        tx.execute("INSERT INTO workflow_bindings(id,version_id,name,definition_id,definition_lifecycle_generation,
            class_name,capability_version,schedules_json,descriptor_sha256,reservation_owner,reservation_fence,created_at_ms)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",params![
            descriptor.binding_id,binding.version_id,descriptor.name,descriptor.definition_id,
            descriptor.definition_lifecycle_generation,descriptor.class_name,descriptor.capability_version,
            serde_json::to_vec(&descriptor.schedules).map_err(|_| invariant())?,binding.descriptor_sha256.as_slice(),
            binding.reservation_owner,binding.reservation_fence,binding.created_at_ms]).map_err(sql_error)?;
    }
    Ok(())
}

pub(crate) fn read_workflow_bindings(
    conn: &rusqlite::Connection,
    version: VersionId,
) -> Result<Vec<WorkflowBindingRecord>, PlatformError> {
    let mut statement = conn
        .prepare(&format!(
            "{BINDING_SELECT} WHERE b.version_id=?1 ORDER BY b.name"
        ))
        .map_err(sql_error)?;
    statement
        .query_map([version], binding_row)
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)
}

pub(super) const BINDING_SELECT: &str =
    "SELECT b.id,b.version_id,b.name,b.definition_id,b.definition_lifecycle_generation,
    b.class_name,b.capability_version,b.schedules_json,b.descriptor_sha256,b.created_at_ms,
    b.reservation_owner,b.reservation_fence FROM workflow_bindings b";
pub(super) fn binding_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowBindingRecord> {
    Ok(WorkflowBindingRecord {
        descriptor: WorkflowBindingDescriptor {
            kind: open_compute_core::BindingKind::Workflow,
            schema_version: 1,
            binding_id: row.get(0)?,
            name: row.get(2)?,
            definition_id: row.get(3)?,
            definition_lifecycle_generation: row.get(4)?,
            class_name: row.get(5)?,
            capability_version: row.get(6)?,
            schedules: serde_json::from_slice(&row.get::<_, Vec<u8>>(7)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        },
        version_id: row.get(1)?,
        descriptor_sha256: digest(row, 8)?,
        reservation_owner: row.get(10)?,
        reservation_fence: row.get(11)?,
        created_at_ms: row.get(9)?,
    })
}
