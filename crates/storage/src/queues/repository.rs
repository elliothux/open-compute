use super::*;

impl<'a> QueueRepository<'a> {
    /// Bind the central control database.
    #[must_use]
    pub const fn new(db: &'a ControlDb) -> Self {
        Self { db }
    }

    /// Atomically reserve Queue create idempotency and insert its creating identity.
    pub fn reserve_create(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        name: &str,
        config: QueueConfig,
        idempotency_key: &str,
        fingerprint_key_id: &str,
        request_fingerprint: &[u8; 32],
        now_ms: i64,
        expires_at_ms: i64,
        max_live: u32,
    ) -> Result<QueueCreateReservation, PlatformError> {
        validate_name(name)?;
        let config = config.validate()?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let existing: Option<(String, Vec<u8>, Option<Vec<u8>>)> = tx
                .query_row(
                    "SELECT state, request_fingerprint, response_json
                     FROM control_idempotency
                     WHERE scope = 'queue.create' AND idempotency_key = ?1",
                    [idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            if let Some((state, stored, response)) = existing {
                if stored.as_slice() != request_fingerprint {
                    return Err(PlatformError::new(
                        ErrorCode::IdempotencyConflict,
                        "Queue idempotency key fingerprint does not match",
                    ));
                }
                return match (state.as_str(), response) {
                    ("complete", Some(bytes)) => Ok(QueueCreateReservation::Complete(bytes)),
                    ("running", _) => Ok(QueueCreateReservation::Running),
                    _ => Err(invariant()),
                };
            }
            let live_count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM queues
                     WHERE state != 'tombstoned'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if live_count >= i64::from(max_live) {
                return Err(PlatformError::new(
                    ErrorCode::QuotaExceeded,
                    "instance Queue count quota was exceeded",
                ));
            }
            tx.execute(
                "INSERT INTO control_idempotency
                 (scope, idempotency_key, fingerprint_key_id,
                  request_fingerprint, response_json, state, created_at_ms,
                  expires_at_ms, queue_id)
                 VALUES ('queue.create', ?1, ?2, ?3, NULL, 'running', ?4, ?5, ?6)",
                params![
                    idempotency_key,
                    fingerprint_key_id,
                    request_fingerprint.as_slice(),
                    now_ms,
                    expires_at_ms,
                    queue_id,
                ],
            )
            .map_err(|_| db_error())?;
            let queue = insert_creating_tx(tx, instance_id, queue_id, name, config, now_ms)?;
            Ok(QueueCreateReservation::Reserved(queue))
        })
    }

    /// Atomically validate quota and insert a new Queue in creating state without idempotency state.
    pub fn reserve_create_direct(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        name: &str,
        config: QueueConfig,
        now_ms: i64,
        max_live: u32,
    ) -> Result<QueueRecord, PlatformError> {
        validate_name(name)?;
        let config = config.validate()?;
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let live_count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM queues
                     WHERE state != 'tombstoned'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if live_count >= i64::from(max_live) {
                return Err(PlatformError::new(
                    ErrorCode::QuotaExceeded,
                    "instance Queue count quota was exceeded",
                ));
            }
            insert_creating_tx(tx, instance_id, queue_id, name, config, now_ms)
        })
    }

    /// Insert a new Queue in projection-pending state.
    pub fn insert_creating(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        name: &str,
        config: QueueConfig,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        validate_name(name)?;
        let config = config.validate()?;
        self.db.with_immediate(|tx| {
            insert_creating_tx(tx, instance_id, queue_id, name, config, now_ms)
        })
    }

    /// Read one Queue under its instance scope.
    pub fn get(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
    ) -> Result<QueueRecord, PlatformError> {
        self.db
            .with_read(|conn| read_queue_conn(conn, instance_id, queue_id)?.ok_or_else(not_found))
    }

    /// List one bounded, filtered, and sorted Queue catalog page.
    pub fn list(
        &self,
        instance_id: InstanceId,
        search: Option<&str>,
        status: Option<QueueState>,
        sort: CatalogSort,
        direction: CatalogDirection,
        after: Option<CatalogCursor>,
        limit: u16,
    ) -> Result<CatalogListPage<QueueRecord>, PlatformError> {
        if limit == 0 || limit > 1000 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "Queue list limit is invalid",
            ));
        }
        let search = search.map(str::trim).filter(|value| !value.is_empty());
        let exact_id = search.and_then(crate::catalog_page::search_as_queue_id);
        let search_needle = if exact_id.is_some() {
            None
        } else {
            search.map(str::to_lowercase)
        };
        let fetch = u32::from(limit).saturating_add(1);
        let query = build_catalog_sql(
            "SELECT id, (SELECT instance_id FROM instance_identity), name, state, availability, availability_code,
                    lifecycle_generation, config_generation, delivery_paused, delivery_delay_seconds,
                    retention_seconds, max_message_bytes, max_batch_messages,
                    max_batch_bytes, max_backlog_bytes, created_at_ms, updated_at_ms,
                    deleted_at_ms
             FROM queues WHERE (SELECT instance_id FROM instance_identity) = ? AND state != 'tombstoned'",
            CatalogColumns {
                id: "id",
                name: "name",
                state: "state",
                created_at: "created_at_ms",
                updated_at: "updated_at_ms",
            },
            instance_id.to_string(),
            search_needle,
            exact_id.map(|id| id.to_string()),
            status.map(|value| value.as_str().to_string()),
            sort,
            direction,
            after,
            fetch,
        )?;
        self.db.with_read(|conn| {
            let mut statement = conn.prepare(&query.text).map_err(|_| db_error())?;
            let rows = statement
                .query_map(params_from_iter(query.values), map_queue)
                .map_err(|_| db_error())?;
            let mut queues = collect(rows)?;
            let next_cursor = if queues.len() > usize::from(limit) {
                queues.pop();
                queues.last().map(|queue| {
                    record_catalog_cursor(
                        sort,
                        direction,
                        &queue.name,
                        queue.created_at_ms,
                        queue.updated_at_ms,
                        &queue.id.to_string(),
                    )
                })
            } else {
                None
            };
            Ok(CatalogListPage {
                items: queues,
                next_cursor,
            })
        })
    }

    /// List every live Queue for one instance in stable identity order.
    pub fn list_instance(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<QueueRecord>, PlatformError> {
        self.db.with_read(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, (SELECT instance_id FROM instance_identity), name, state, availability, availability_code,
                            lifecycle_generation, config_generation, delivery_paused, delivery_delay_seconds,
                            retention_seconds, max_message_bytes, max_batch_messages,
                            max_batch_bytes, max_backlog_bytes, created_at_ms, updated_at_ms,
                            deleted_at_ms
                     FROM queues WHERE (SELECT instance_id FROM instance_identity) = ?1 AND state != 'tombstoned'
                     ORDER BY created_at_ms, id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([instance_id], map_queue)
                .map_err(|_| db_error())?;
            collect(rows)
        })
    }

    /// List a bounded stable batch that requires cross-database reconciliation.
    pub fn list_reconcile(&self, limit: u32) -> Result<Vec<QueueRecord>, PlatformError> {
        if limit == 0 || limit > 1000 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "Queue reconcile limit is invalid",
            ));
        }
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT id, (SELECT instance_id FROM instance_identity), name, state, availability, availability_code,
                            lifecycle_generation, config_generation, delivery_paused, delivery_delay_seconds,
                            retention_seconds, max_message_bytes, max_batch_messages,
                            max_batch_bytes, max_backlog_bytes, created_at_ms, updated_at_ms,
                            deleted_at_ms
                     FROM queues
                     WHERE state != 'tombstoned'
                       AND (state IN ('creating', 'deleting') OR availability != 'healthy')
                     ORDER BY updated_at_ms, id LIMIT ?1",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([i64::from(limit)], map_queue)
                .map_err(|_| db_error())?;
            collect(rows)
        })
    }

    /// Persist the desired Queue delivery pause without changing send-policy generation.
    pub fn set_delivery_paused(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        paused: bool,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET delivery_paused = ?1, updated_at_ms = ?2
                     WHERE id = ?3 AND (SELECT instance_id FROM instance_identity) = ?4 AND state = 'ready'
                       AND availability = 'healthy'",
                    params![paused, now_ms, queue_id, instance_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(not_ready());
            }
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// List active Worker producers that reference one Queue.
    pub fn active_producer_names(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
    ) -> Result<Vec<String>, PlatformError> {
        self.db.with_read(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT DISTINCT w.name
                     FROM queue_producer_bindings b
                     JOIN worker_versions v ON v.id = b.version_id
                     JOIN workers w ON w.id = v.worker_id
                     JOIN worker_deployments d ON d.id = w.active_deployment_id
                     WHERE b.queue_id = ?1 AND (SELECT instance_id FROM instance_identity) = ?2
                       AND d.version_id = b.version_id AND w.deleted_at_ms IS NULL
                     ORDER BY w.name",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map(params![queue_id, instance_id], |row| row.get(0))
                .map_err(|_| db_error())?;
            collect(rows)
        })
    }

    /// Atomically reserve a restart-recoverable Queue mutation intent.
    pub fn reserve_mutation(
        &self,
        instance_id: InstanceId,
        scope: &str,
        idempotency_key: &str,
        fingerprint_key_id: &str,
        request_fingerprint: &[u8; 32],
        queue_id: QueueId,
        intent_json: &[u8],
        now_ms: i64,
        expires_at_ms: i64,
    ) -> Result<IdempotencyReservation, PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, instance_id)?;
            let stored: Option<MutationReservationRow> = tx
                .query_row(
                    "SELECT state, request_fingerprint, queue_id, response_json
                     FROM control_idempotency
                     WHERE scope = ?1 AND idempotency_key = ?2",
                    params![scope, idempotency_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            let Some((state, fingerprint, stored_queue, stored_intent)) = stored else {
                tx.execute(
                    "INSERT INTO control_idempotency
                     (scope, idempotency_key, fingerprint_key_id,
                      request_fingerprint, response_json, state, created_at_ms,
                      expires_at_ms, queue_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8)",
                    params![
                        scope,
                        idempotency_key,
                        fingerprint_key_id,
                        request_fingerprint.as_slice(),
                        intent_json,
                        now_ms,
                        expires_at_ms,
                        queue_id,
                    ],
                )
                .map_err(|_| db_error())?;
                return Ok(IdempotencyReservation::Reserved);
            };
            let queue = queue_id.to_string();
            if fingerprint.as_slice() != request_fingerprint
                || stored_queue.as_deref() != Some(queue.as_str())
            {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Queue mutation reservation fingerprint or target conflicts",
                ));
            }
            match (state.as_str(), stored_intent) {
                ("running", Some(_)) => Ok(IdempotencyReservation::Running),
                ("complete", Some(response)) => Ok(IdempotencyReservation::Complete(response)),
                ("running", _) => Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Queue mutation intent conflicts with the running reservation",
                )),
                _ => Err(invariant()),
            }
        })
    }

    /// Replace one owned running Queue mutation intent before its destructive phase.
    pub fn replace_mutation_intent(
        &self,
        mutation: &RunningQueueMutation,
        intent_json: &[u8],
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, mutation.instance_id)?;
            let changed = tx
                .execute(
                    "UPDATE control_idempotency SET response_json = ?1
                     WHERE scope = ?2 AND idempotency_key = ?3
                       AND state = 'running' AND request_fingerprint = ?4 AND queue_id = ?5",
                    params![
                        intent_json,
                        mutation.scope,
                        mutation.idempotency_key,
                        mutation.request_fingerprint.as_slice(),
                        mutation.queue_id,
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Queue mutation reservation is no longer owned",
                ));
            }
            Ok(())
        })
    }

    /// List a bounded batch of restart-recoverable running Queue mutation intents.
    pub fn list_running_mutations(
        &self,
        limit: u32,
    ) -> Result<Vec<RunningQueueMutation>, PlatformError> {
        if limit == 0 || limit > 1000 {
            return Err(PlatformError::new(
                ErrorCode::LimitInvalid,
                "Queue mutation reconcile limit is invalid",
            ));
        }
        self.db.with_read(|connection| {
            let instance_id: InstanceId = connection
                .query_row("SELECT instance_id FROM instance_identity", [], |row| {
                    row.get(0)
                })
                .map_err(|_| invariant())?;
            let mut statement = connection
                .prepare(
                    "SELECT scope, idempotency_key, request_fingerprint,
                            queue_id, response_json
                     FROM control_idempotency
                     WHERE state = 'running' AND queue_id IS NOT NULL
                       AND response_json IS NOT NULL
                       AND (scope LIKE 'queue.patch:%' OR scope LIKE 'queue.delete:%')
                     ORDER BY created_at_ms, scope, idempotency_key LIMIT ?1",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([i64::from(limit)], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, QueueId>(3)?,
                        row.get::<_, Vec<u8>>(4)?,
                    ))
                })
                .map_err(|_| db_error())?;
            let mut output = Vec::new();
            for row in rows {
                let (scope, key, fingerprint, queue, intent_json) = row.map_err(|_| db_error())?;
                let request_fingerprint: [u8; 32] =
                    fingerprint.try_into().map_err(|_| invariant())?;
                output.push(RunningQueueMutation {
                    instance_id,
                    scope,
                    idempotency_key: key,
                    request_fingerprint,
                    queue_id: queue,
                    intent_json,
                });
            }
            Ok(output)
        })
    }

    /// Complete the exact running create reservation after startup reconciliation.
    pub fn complete_reconciled_create(
        &self,
        queue: &QueueRecord,
        response: &[u8],
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_instance(tx, queue.instance_id)?;
            let changed = tx
                .execute(
                    "UPDATE control_idempotency
                     SET state = 'complete', response_json = ?1
                     WHERE scope = 'queue.create' AND queue_id = ?2 AND state = 'running'",
                    params![response, queue.id],
                )
                .map_err(|_| db_error())?;
            if changed > 1 {
                return Err(invariant());
            }
            Ok(())
        })
    }

    /// Complete the create lifecycle only after the exact scheduler projection exists.
    pub fn mark_ready(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET state = 'ready', availability = 'healthy',
                            availability_code = NULL, updated_at_ms = ?1
                     WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'creating'
                       AND lifecycle_generation = 1 AND config_generation = 1",
                    params![now_ms, queue_id, instance_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(not_ready());
            }
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Rename a healthy ready Queue without changing either generation.
    pub fn rename(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        name: &str,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        validate_name(name)?;
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET name = ?1, updated_at_ms = ?2
                     WHERE id = ?3 AND (SELECT instance_id FROM instance_identity) = ?4 AND state = 'ready'
                       AND availability = 'healthy'",
                    params![name, now_ms, queue_id, instance_id],
                )
                .map_err(|error| {
                    if error.to_string().contains("UNIQUE") {
                        PlatformError::new(
                            ErrorCode::QueueNameConflict,
                            "live Queue name conflicts",
                        )
                    } else {
                        db_error()
                    }
                })?;
            if changed != 1 {
                return Err(not_ready());
            }
            audit(tx, "queue.rename", queue_id, request_id, now_ms)?;
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Persist a new Queue config generation after the scheduler accepting fence is installed.
    pub fn write_config_pending(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        expected_generation: u64,
        config: QueueConfig,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        let config = config.validate()?;
        let next = expected_generation.checked_add(1).ok_or_else(invariant)?;
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET config_generation = ?1, delivery_delay_seconds = ?2,
                            retention_seconds = ?3, max_message_bytes = ?4,
                            max_batch_messages = ?5, max_batch_bytes = ?6,
                            max_backlog_bytes = ?7, availability = 'degraded',
                            availability_code = 'QUEUE_CONFIG_PENDING', updated_at_ms = ?8
                     WHERE id = ?9 AND (SELECT instance_id FROM instance_identity) = ?10 AND state = 'ready'
                       AND availability = 'healthy' AND config_generation = ?11",
                    params![
                        i64::try_from(next).map_err(|_| invariant())?,
                        i64::from(config.delivery_delay_seconds),
                        i64::from(config.retention_seconds),
                        i64::try_from(config.max_message_bytes).map_err(|_| invariant())?,
                        i64::from(config.max_batch_messages),
                        i64::try_from(config.max_batch_bytes).map_err(|_| invariant())?,
                        i64::try_from(config.max_backlog_bytes).map_err(|_| invariant())?,
                        now_ms,
                        queue_id,
                        instance_id,
                        i64::try_from(expected_generation).map_err(|_| invariant())?,
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::QueueConfigPending,
                    "Queue config generation is stale or unavailable",
                ));
            }
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Mark an exact projected config generation healthy.
    pub fn mark_config_healthy(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        config_generation: u64,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET availability = 'healthy', availability_code = NULL,
                            updated_at_ms = ?1
                     WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'ready'
                       AND availability = 'degraded'
                       AND availability_code = 'QUEUE_CONFIG_PENDING'
                       AND config_generation = ?4",
                    params![
                        now_ms,
                        queue_id,
                        instance_id,
                        i64::try_from(config_generation).map_err(|_| invariant())?,
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::QueueConfigPending,
                    "Queue config projection did not converge",
                ));
            }
            audit(tx, "queue.configure", queue_id, request_id, now_ms)?;
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Fence a healthy unreferenced Queue before scheduler deletion.
    pub fn begin_delete(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        expected_generation: u64,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        self.db.with_immediate(|tx| {
            let referenced: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM queue_referrers WHERE queue_id = ?1)",
                    [queue_id],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if referenced {
                return Err(PlatformError::new(
                    ErrorCode::QueueReferenced,
                    "Queue still has a live referrer",
                ));
            }
            let changed = tx
                .execute(
                    "UPDATE queues SET state = 'deleting', availability = 'degraded',
                            availability_code = 'QUEUE_DELETE_PENDING', updated_at_ms = ?1
                     WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'ready'
                       AND availability = 'healthy' AND lifecycle_generation = ?4",
                    params![
                        now_ms,
                        queue_id,
                        instance_id,
                        i64::try_from(expected_generation).map_err(|_| invariant())?,
                    ],
                )
                .map_err(|error| {
                    if error.to_string().contains("referenced") {
                        PlatformError::new(ErrorCode::QueueReferenced, "Queue is referenced")
                    } else {
                        db_error()
                    }
                })?;
            if changed != 1 {
                return Err(not_ready());
            }
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Finish an exact Queue tombstone after scheduler state has been removed.
    pub fn mark_tombstoned(
        &self,
        instance_id: InstanceId,
        queue_id: QueueId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<QueueRecord, PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE queues SET state = 'tombstoned', availability = 'degraded',
                            availability_code = 'QUEUE_DELETED', deleted_at_ms = ?1,
                            updated_at_ms = ?1
                     WHERE id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3 AND state = 'deleting'",
                    params![now_ms, queue_id, instance_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(not_ready());
            }
            audit(tx, "queue.delete", queue_id, request_id, now_ms)?;
            read_queue_tx(tx, instance_id, queue_id)
        })
    }

    /// Read immutable Queue producer bindings for descriptor reconstruction.
    pub fn version_bindings(
        &self,
        version_id: VersionId,
    ) -> Result<Vec<QueueProducerBindingRecord>, PlatformError> {
        self.db
            .with_read(|conn| read_version_bindings_conn(conn, version_id))
    }

    /// Authorize one private producer call from immutable version authority.
    pub fn authorize(
        &self,
        binding_id: BindingId,
        version_id: VersionId,
        descriptor_sha256: &[u8; 32],
    ) -> Result<AuthorizedQueueBinding, PlatformError> {
        self.db.with_read(|conn| {
            let row = conn
                .query_row(
                    "SELECT b.id, b.version_id, b.name, b.queue_id,
                            b.queue_lifecycle_generation, b.capability_version,
                            b.descriptor_sha256, b.created_at_ms,
                            q.id, (SELECT instance_id FROM instance_identity), q.name, q.state, q.availability,
                            q.availability_code, q.lifecycle_generation, q.config_generation,
                            q.delivery_paused, q.delivery_delay_seconds, q.retention_seconds, q.max_message_bytes,
                            q.max_batch_messages, q.max_batch_bytes, q.max_backlog_bytes,
                            q.created_at_ms, q.updated_at_ms, q.deleted_at_ms,
                            d.state,
                            EXISTS(SELECT 1 FROM queue_referrers r
                              WHERE r.queue_id = b.queue_id
                                AND r.referrer_kind = 'producer_binding'
                                AND r.referrer_id = b.id)
                     FROM queue_producer_bindings b
                     JOIN worker_versions d ON d.id = b.version_id
                     JOIN workers w ON w.id = d.worker_id
                     JOIN queues q ON q.id = b.queue_id
                     WHERE b.id = ?1 AND b.version_id = ?2",
                    params![binding_id, version_id],
                    |row| {
                        let binding = map_binding_offset(row, 0)?;
                        let queue = map_queue_offset(row, 8)?;
                        let version_state: String = row.get(26)?;
                        let referrer: bool = row.get(27)?;
                        Ok((binding, queue, version_state, referrer))
                    },
                )
                .optional()
                .map_err(|_| invariant())?;
            let Some((binding, queue, version_state, referrer)) = row else {
                return Err(not_found());
            };
            let instance_id = queue.instance_id;
            if binding.descriptor_sha256 != *descriptor_sha256
                || binding.capability_version != QUEUE_PRODUCER_CAPABILITY_VERSION
                || version_state != VersionState::Ready.as_str()
                || binding.queue_id != queue.id
                || binding.queue_lifecycle_generation != queue.lifecycle_generation
                || !referrer
            {
                return Err(invariant());
            }
            if queue.state != QueueState::Ready {
                return Err(not_ready());
            }
            if queue.availability != QueueAvailability::Healthy {
                return Err(
                    if queue.availability_code.as_deref() == Some("QUEUE_CONFIG_PENDING") {
                        PlatformError::new(ErrorCode::QueueConfigPending, "Queue config is pending")
                    } else {
                        PlatformError::new(
                            ErrorCode::QueueStorageUnavailable,
                            "Queue is unavailable",
                        )
                    },
                );
            }
            Ok(AuthorizedQueueBinding {
                binding,
                queue,
                instance_id,
            })
        })
    }
}
