use super::*;

impl<'a> ResourceRepository<'a> {
    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Atomically reserve idempotency and insert or recover one creating row.
    pub fn reserve_create(
        &self,
        input: &ReserveResourceCreate<'_>,
        max_live: u32,
    ) -> Result<ResourceCreateReservation, PlatformError> {
        validate_name(input.name)?;
        validate_idempotency_key(input.idempotency_key)?;
        if max_live == 0 || input.driver_schema_version == 0 || input.expires_at_ms <= input.now_ms
        {
            return Err(resource_invariant());
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, input.instance_id)?;
            let existing: Option<ExistingCreate> = tx
                .query_row(
                    "SELECT request_fingerprint, state, response_json, resource_id
                     FROM control_idempotency
                     WHERE scope = 'resource.create' AND idempotency_key = ?1",
                    [input.idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            if let Some((fingerprint, state, response, resource)) = existing {
                if fingerprint.as_slice() != input.request_fingerprint {
                    return Err(PlatformError::new(
                        ErrorCode::IdempotencyConflict,
                        "idempotency key fingerprint does not match",
                    ));
                }
                return match state.as_str() {
                    "complete" => response
                        .map(ResourceCreateReservation::Complete)
                        .ok_or_else(resource_invariant),
                    "running" => {
                        let id = resource
                            .ok_or_else(resource_invariant)?
                            .parse::<ResourceId>()
                            .map_err(|_| resource_invariant())?;
                        read_resource_tx(tx, input.instance_id, id)
                            .map(ResourceCreateReservation::Continue)
                    }
                    _ => Err(resource_invariant()),
                };
            }

            check_live_quota_and_name(tx, input.kind, input.name, max_live)?;
            tx.execute(
                "INSERT INTO control_idempotency
                 (scope, idempotency_key, fingerprint_key_id,
                  request_fingerprint, response_json, version_id, state,
                  created_at_ms, expires_at_ms, resource_id)
                 VALUES ('resource.create', ?1, ?2, ?3, NULL, NULL,
                         'running', ?4, ?5, ?6)",
                params![
                    input.idempotency_key,
                    input.fingerprint_key_id,
                    input.request_fingerprint.as_slice(),
                    input.now_ms,
                    input.expires_at_ms,
                    input.resource_id,
                ],
            )
            .map_err(|_| db_error())?;
            insert_creating_resource_tx(
                tx,
                input.instance_id,
                input.kind,
                input.name,
                input.resource_id,
                input.driver_schema_version,
                input.request_id,
                input.now_ms,
            )
            .map(ResourceCreateReservation::Reserved)
        })
    }

    /// Atomically validate quota and name uniqueness and insert one creating row without idempotency state.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_create_direct(
        &self,
        instance_id: InstanceId,
        kind: BindingKind,
        name: &str,
        resource_id: ResourceId,
        driver_schema_version: u32,
        request_id: RequestId,
        now_ms: i64,
        max_live: u32,
    ) -> Result<ResourceRecord, PlatformError> {
        validate_name(name)?;
        if max_live == 0 || driver_schema_version == 0 {
            return Err(resource_invariant());
        }
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            check_live_quota_and_name(tx, kind, name, max_live)?;
            insert_creating_resource_tx(
                tx,
                instance_id,
                kind,
                name,
                resource_id,
                driver_schema_version,
                request_id,
                now_ms,
            )
        })
    }

    /// Atomically transition a creating resource to ready and complete its idempotency row.
    ///
    /// Prevents a crash or concurrent retry between `mark_ready` and `complete_create` from
    /// re-running a restore import against an already-ready resource. Returns `Ok(Some(bytes))`
    /// when an identical concurrent request already completed the reservation.
    pub fn complete_create_and_mark_ready(
        self,
        instance_id: InstanceId,
        key: &str,
        fingerprint: &[u8; 32],
        resource_id: ResourceId,
        response: &[u8],
        now_ms: i64,
    ) -> Result<Option<Vec<u8>>, PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let resource_changed = tx
                .execute(
                    "UPDATE resources SET state = 'ready', updated_at_ms = ?1
                     WHERE id = ?2 AND state = 'creating'",
                    params![now_ms, resource_id],
                )
                .map_err(|_| db_error())?;
            if resource_changed != 1 {
                let current = read_resource_tx(tx, instance_id, resource_id)?;
                if current.state != ResourceState::Ready {
                    return Err(resource_not_ready());
                }
            }
            let idem_changed = tx
                .execute(
                    "UPDATE control_idempotency
                     SET state = 'complete', response_json = ?1
                     WHERE scope = 'resource.create'
                       AND idempotency_key = ?2 AND request_fingerprint = ?3
                       AND resource_id = ?4 AND state = 'running'",
                    params![response, key, fingerprint.as_slice(), resource_id],
                )
                .map_err(|_| db_error())?;
            if idem_changed != 1 {
                let existing: Option<(Vec<u8>, String, Option<Vec<u8>>, Option<String>)> = tx
                    .query_row(
                        "SELECT request_fingerprint, state, response_json, resource_id
                         FROM control_idempotency
                         WHERE scope = 'resource.create' AND idempotency_key = ?1",
                        [key],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
                    .map_err(|_| db_error())?;
                if let Some((stored_fp, state, Some(stored_response), Some(stored_resource))) =
                    existing
                    && state == "complete"
                    && stored_fp.as_slice() == fingerprint.as_slice()
                    && stored_resource == resource_id.to_string()
                {
                    return Ok(Some(stored_response));
                }
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "resource idempotency reservation is no longer owned",
                ));
            }
            Ok(None)
        })
    }

    /// Mark an owned resource-create idempotency row complete.
    pub fn complete_create(
        self,
        instance_id: InstanceId,
        key: &str,
        fingerprint: &[u8; 32],
        resource_id: ResourceId,
        response: &[u8],
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let changed = tx
                .execute(
                    "UPDATE control_idempotency
                     SET state = 'complete', response_json = ?1
                     WHERE scope = 'resource.create'
                       AND idempotency_key = ?2 AND request_fingerprint = ?3
                       AND resource_id = ?4 AND state = 'running'",
                    params![response, key, fingerprint.as_slice(), resource_id,],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "resource idempotency reservation is no longer owned",
                ));
            }
            Ok(())
        })
    }

    /// Tombstone a create with no physical effect and release its reservation for retry.
    pub fn fail_create(
        self,
        instance_id: InstanceId,
        key: &str,
        fingerprint: &[u8; 32],
        resource_id: ResourceId,
        code: ErrorCode,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let response = serde_json::to_vec(&serde_json::json!({ "code": code.as_str() }))
            .map_err(|_| resource_invariant())?;
        self.db.with_immediate(|tx| {
            tombstone_failed_create_tx(tx, instance_id, resource_id, now_ms)?;
            let operation_changed = tx
                .execute(
                    "DELETE FROM control_idempotency
                     WHERE scope = 'resource.create'
                       AND idempotency_key = ?1 AND request_fingerprint = ?2
                       AND resource_id = ?3 AND state = 'running'",
                    params![key, fingerprint.as_slice(), resource_id],
                )
                .map_err(|_| db_error())?;
            if operation_changed != 1 {
                return Err(resource_invariant());
            }
            audit(
                tx,
                "resource.create_failed",
                "resource",
                &resource_id.to_string(),
                request_id,
                &response,
                now_ms,
            )
        })
    }

    /// Tombstone a direct create with no physical effect and no idempotency reservation.
    pub fn fail_create_direct(
        self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        code: ErrorCode,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        let response = serde_json::to_vec(&serde_json::json!({ "code": code.as_str() }))
            .map_err(|_| resource_invariant())?;
        self.db.with_immediate(|tx| {
            tombstone_failed_create_tx(tx, instance_id, resource_id, now_ms)?;
            audit(
                tx,
                "resource.create_failed",
                "resource",
                &resource_id.to_string(),
                request_id,
                &response,
                now_ms,
            )
        })
    }

    /// Reserve or replay one instance-scoped resource deletion.
    pub fn reserve_delete(
        &self,
        input: &ReserveResourceDelete<'_>,
    ) -> Result<ResourceDeleteReservation, PlatformError> {
        validate_idempotency_key(input.idempotency_key)?;
        if input.expires_at_ms <= input.now_ms {
            return Err(resource_invariant());
        }
        self.db.with_immediate(|tx| {
            let resource = read_resource_tx(tx, input.instance_id, input.resource_id)?;
            let existing: Option<ExistingCreate> = tx
                .query_row(
                    "SELECT request_fingerprint, state, response_json, resource_id
                     FROM control_idempotency
                     WHERE scope = 'resource.delete' AND idempotency_key = ?1",
                    [input.idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            if let Some((fingerprint, state, response, stored_resource)) = existing {
                if fingerprint.as_slice() != input.request_fingerprint
                    || stored_resource.as_deref() != Some(&input.resource_id.to_string())
                {
                    return Err(PlatformError::new(
                        ErrorCode::IdempotencyConflict,
                        "idempotency key fingerprint does not match",
                    ));
                }
                return match state.as_str() {
                    "complete" => response
                        .map(ResourceDeleteReservation::Complete)
                        .ok_or_else(resource_invariant),
                    "running" => Ok(ResourceDeleteReservation::Continue(resource)),
                    _ => Err(resource_invariant()),
                };
            }
            tx.execute(
                "INSERT INTO control_idempotency
                 (scope, idempotency_key, fingerprint_key_id,
                  request_fingerprint, response_json, version_id, state,
                  created_at_ms, expires_at_ms, resource_id)
                 VALUES ('resource.delete', ?1, ?2, ?3, NULL, NULL,
                         'running', ?4, ?5, ?6)",
                params![
                    input.idempotency_key,
                    input.fingerprint_key_id,
                    input.request_fingerprint.as_slice(),
                    input.now_ms,
                    input.expires_at_ms,
                    input.resource_id,
                ],
            )
            .map_err(|_| db_error())?;
            Ok(ResourceDeleteReservation::Reserved(resource))
        })
    }

    /// Mark an owned resource-delete idempotency row complete.
    pub fn complete_delete(
        self,
        instance_id: InstanceId,
        key: &str,
        fingerprint: &[u8; 32],
        resource_id: ResourceId,
        response: &[u8],
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let changed = tx
                .execute(
                    "UPDATE control_idempotency
                     SET state = 'complete', response_json = ?1
                     WHERE scope = 'resource.delete'
                       AND idempotency_key = ?2 AND request_fingerprint = ?3
                       AND resource_id = ?4 AND state = 'running'",
                    params![response, key, fingerprint.as_slice(), resource_id,],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "resource idempotency reservation is no longer owned",
                ));
            }
            Ok(())
        })
    }

    /// Read one resource while hiding cross-instance existence.
    pub fn get(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
    ) -> Result<ResourceRecord, PlatformError> {
        self.db
            .with_read(|conn| read_resource_conn(conn, instance_id, resource_id))
    }

    /// Resolve one resource by its indexed 32-hex Cloudflare v4 public ID.
    pub fn get_by_public_id(
        &self,
        instance_id: InstanceId,
        kind: BindingKind,
        public_id: &str,
    ) -> Result<ResourceRecord, PlatformError> {
        if !is_valid_public_resource_id(public_id) {
            return Err(resource_not_found());
        }
        self.db.with_read(|conn| {
            conn.query_row(
                "SELECT id, (SELECT instance_id FROM instance_identity), kind, name, state, availability,
                        availability_code, spec_generation, driver_schema_version,
                        created_at_ms, updated_at_ms, deleted_at_ms
                 FROM resources
                 WHERE kind = ?1 AND public_id = ?2 AND public_id IS NOT NULL
                   AND (SELECT instance_id FROM instance_identity) = ?3",
                params![kind.as_str(), public_id, instance_id],
                map_resource,
            )
            .optional()
            .map_err(|_| db_error())?
            .ok_or_else(resource_not_found)
        })
    }

    /// List instance resources, optionally restricted to one kind.
    pub fn list(
        &self,
        instance_id: InstanceId,
        kind: Option<BindingKind>,
    ) -> Result<Vec<ResourceRecord>, PlatformError> {
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT id, (SELECT instance_id FROM instance_identity), kind, name, state, availability,
                            availability_code, spec_generation, driver_schema_version,
                            created_at_ms, updated_at_ms, deleted_at_ms
                     FROM resources
                     WHERE (SELECT instance_id FROM instance_identity) = ?1 AND (?2 IS NULL OR kind = ?2)
                     ORDER BY kind, name, id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map(
                    params![instance_id, kind.map(BindingKind::as_str)],
                    map_resource,
                )
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Rename only the display name without changing physical identity.
    pub fn rename(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        name: &str,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<ResourceRecord, PlatformError> {
        validate_name(name)?;
        self.db.with_immediate(|tx| {
            let current = read_resource_tx(tx, instance_id, resource_id)?;
            if current.state == ResourceState::Tombstoned {
                return Err(resource_not_ready());
            }
            let conflict: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM resources
                     WHERE kind = ?1 AND name = ?2
                       AND state != 'tombstoned' AND id != ?3)",
                    params![current.kind.as_str(), name, resource_id,],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if conflict {
                return Err(PlatformError::new(
                    ErrorCode::ResourceNameConflict,
                    "a live resource already owns this name",
                ));
            }
            tx.execute(
                "UPDATE resources SET name = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![name, now_ms, resource_id],
            )
            .map_err(|_| db_error())?;
            audit(
                tx,
                "resource.rename",
                "resource",
                &resource_id.to_string(),
                request_id,
                b"{}",
                now_ms,
            )?;
            read_resource_tx(tx, instance_id, resource_id)
        })
    }

    /// Persist a probe-derived availability state for one ready resource.
    pub fn set_availability(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        availability: ResourceAvailability,
        code: Option<&str>,
        now_ms: i64,
    ) -> Result<ResourceRecord, PlatformError> {
        if (availability == ResourceAvailability::Healthy) != code.is_none()
            || code.is_some_and(|value| {
                value.is_empty()
                    || value.len() > 128
                    || value.bytes().any(|byte| byte.is_ascii_control())
            })
        {
            return Err(resource_invariant());
        }
        self.db.with_immediate(|tx| {
            let current = read_resource_tx(tx, instance_id, resource_id)?;
            if current.state != ResourceState::Ready {
                return Err(resource_not_ready());
            }
            tx.execute(
                "UPDATE resources
                 SET availability = ?1, availability_code = ?2, updated_at_ms = ?3
                 WHERE id = ?4",
                params![availability.as_str(), code, now_ms, resource_id],
            )
            .map_err(|_| db_error())?;
            read_resource_tx(tx, instance_id, resource_id)
        })
    }

    /// Transition a creating resource to ready after driver verification.
    pub fn mark_ready(&self, resource_id: ResourceId, now_ms: i64) -> Result<(), PlatformError> {
        self.transition(
            resource_id,
            ResourceState::Creating,
            ResourceState::Ready,
            now_ms,
        )
    }

    /// Atomically recheck referrers and enter the deleting lifecycle.
    pub fn begin_delete(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let current = read_resource_tx(tx, instance_id, resource_id)?;
            if current.state == ResourceState::Deleting {
                return Ok(());
            }
            if !matches!(
                current.state,
                ResourceState::Ready | ResourceState::Creating
            ) {
                return Err(resource_not_ready());
            }
            if has_referrers(tx, resource_id)? {
                return Err(PlatformError::new(
                    ErrorCode::ResourceReferenced,
                    "resource still has retained referrers",
                ));
            }
            tx.execute(
                "UPDATE resources SET state = 'deleting', updated_at_ms = ?1
                 WHERE id = ?2",
                params![now_ms, resource_id],
            )
            .map_err(|_| db_error())?;
            Ok(())
        })
    }

    /// Permanently tombstone a deleting identity after driver deletion.
    pub fn mark_tombstoned(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            read_resource_tx(tx, instance_id, resource_id)?;
            let changed = tx
                .execute(
                    "UPDATE resources
                     SET state = 'tombstoned', deleted_at_ms = ?1, updated_at_ms = ?1
                     WHERE id = ?2 AND state = 'deleting'",
                    params![now_ms, resource_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(resource_not_ready());
            }
            audit(
                tx,
                "resource.delete",
                "resource",
                &resource_id.to_string(),
                request_id,
                b"{\"state\":\"tombstoned\"}",
                now_ms,
            )?;
            Ok(())
        })
    }

    /// Return durable creating/deleting rows for startup reconciliation.
    pub fn reconcile_candidates(&self) -> Result<Vec<ResourceRecord>, PlatformError> {
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT id, (SELECT instance_id FROM instance_identity), kind, name, state, availability,
                            availability_code, spec_generation, driver_schema_version,
                            created_at_ms, updated_at_ms, deleted_at_ms
                     FROM resources WHERE state IN ('creating', 'deleting')
                     ORDER BY state, updated_at_ms, id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([], map_resource)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Read every typed delete blocker for one resource.
    pub fn referrers(
        &self,
        resource_id: ResourceId,
    ) -> Result<Vec<ResourceReferrer>, PlatformError> {
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT resource_id, referrer_kind, referrer_id, created_at_ms
                     FROM resource_referrers WHERE resource_id = ?1
                     ORDER BY referrer_kind, referrer_id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([resource_id], map_referrer)
                .map_err(|_| db_error())?;
            let mut output = collect_rows(rows)?;
            let mut statement = conn
                .prepare(
                    "SELECT bucket_resource_id, instance_resource_id, created_at_ms
                       FROM ai_search_r2_sources WHERE bucket_resource_id = ?1
                       ORDER BY instance_resource_id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([resource_id], map_ai_search_r2_referrer)
                .map_err(|_| db_error())?;
            output.extend(collect_rows(rows)?);
            output.sort_by(|left, right| {
                left.referrer_kind
                    .cmp(&right.referrer_kind)
                    .then_with(|| left.referrer_id.cmp(&right.referrer_id))
            });
            Ok(output)
        })
    }

    fn transition(
        self,
        resource_id: ResourceId,
        expected: ResourceState,
        target: ResourceState,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE resources SET state = ?1, updated_at_ms = ?2
                     WHERE id = ?3 AND state = ?4",
                    params![target.as_str(), now_ms, resource_id, expected.as_str(),],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(resource_not_ready());
            }
            Ok(())
        })
    }
}

fn check_live_quota_and_name(
    tx: &Transaction<'_>,
    kind: BindingKind,
    name: &str,
    max_live: u32,
) -> Result<(), PlatformError> {
    let live_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM resources
             WHERE kind = ?1 AND state != 'tombstoned'",
            [kind.as_str()],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if live_count >= i64::from(max_live) {
        return Err(PlatformError::new(
            ErrorCode::QuotaExceeded,
            "instance resource count quota was exceeded",
        ));
    }

    let name_conflict: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM resources
             WHERE kind = ?1 AND name = ?2
               AND state != 'tombstoned')",
            params![kind.as_str(), name],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if name_conflict {
        return Err(PlatformError::new(
            ErrorCode::ResourceNameConflict,
            "a live resource already owns this name",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_creating_resource_tx(
    tx: &Transaction<'_>,
    instance_id: InstanceId,
    kind: BindingKind,
    name: &str,
    resource_id: ResourceId,
    driver_schema_version: u32,
    request_id: RequestId,
    now_ms: i64,
) -> Result<ResourceRecord, PlatformError> {
    let public_id = public_resource_id(instance_id, kind, resource_id);
    tx.execute(
        "INSERT INTO resources
         (id, kind, name, state, availability,
          availability_code, spec_generation, driver_schema_version,
          created_at_ms, updated_at_ms, deleted_at_ms, public_id)
         VALUES (?1, ?2, ?3, 'creating', 'healthy', NULL,
                 1, ?4, ?5, ?5, NULL, ?6)",
        params![
            resource_id,
            kind.as_str(),
            name,
            i64::from(driver_schema_version),
            now_ms,
            public_id,
        ],
    )
    .map_err(|_| db_error())?;
    audit(
        tx,
        "resource.create",
        "resource",
        &resource_id.to_string(),
        request_id,
        b"{\"state\":\"creating\"}",
        now_ms,
    )?;
    read_resource_tx(tx, instance_id, resource_id)
}

fn tombstone_failed_create_tx(
    tx: &Transaction<'_>,
    instance_id: InstanceId,
    resource_id: ResourceId,
    now_ms: i64,
) -> Result<(), PlatformError> {
    let resource = read_resource_tx(tx, instance_id, resource_id)?;
    if resource.state != ResourceState::Creating || has_referrers(tx, resource_id)? {
        return Err(resource_invariant());
    }
    let deleting_changed = tx
        .execute(
            "UPDATE resources SET state = 'deleting', updated_at_ms = ?1
             WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'creating'",
            params![now_ms, resource_id, instance_id],
        )
        .map_err(|_| db_error())?;
    let resource_changed = tx
        .execute(
            "UPDATE resources SET state = 'tombstoned', updated_at_ms = ?1,
                    deleted_at_ms = ?1
             WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'deleting'",
            params![now_ms, resource_id, instance_id],
        )
        .map_err(|_| db_error())?;
    if deleting_changed != 1 || resource_changed != 1 {
        return Err(resource_invariant());
    }
    Ok(())
}
