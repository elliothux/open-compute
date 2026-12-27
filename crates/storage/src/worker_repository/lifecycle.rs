use super::*;

impl<'a> WorkerRepository<'a> {
    /// Inspect aggregate deployment runtime admission without exposing tenant content.
    pub fn deployment_runtime_assessments(
        &self,
    ) -> Result<DeploymentRuntimeAssessmentSummary, PlatformError> {
        self.db.with_read(|connection| {
            let dispatchable: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM deployment_runtime_assessments WHERE state='dispatchable'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            let quarantined: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM deployment_runtime_assessments WHERE state='quarantined'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            let invalid_active: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM workers w
                     LEFT JOIN deployment_runtime_assessments a
                       ON a.deployment_id=w.active_deployment_id
                     WHERE w.active_deployment_id IS NOT NULL
                       AND (a.state IS NULL OR a.state!='dispatchable')",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            let last_quarantine_reason = connection
                .query_row(
                    "SELECT reason FROM deployment_runtime_assessments
                     WHERE state='quarantined' ORDER BY updated_at_ms DESC, deployment_id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| db_error())?;
            Ok(DeploymentRuntimeAssessmentSummary {
                dispatchable: u64::try_from(dispatchable).map_err(|_| invariant())?,
                quarantined: u64::try_from(quarantined).map_err(|_| invariant())?,
                active_runtime_dispatchable: invalid_active == 0,
                last_quarantine_reason,
            })
        })
    }

    /// Transition staging to validating.
    pub fn begin_validation(&self, version_id: VersionId) -> Result<(), PlatformError> {
        self.transition(
            version_id,
            VersionState::Staging,
            VersionState::Validating,
            0,
            None,
        )
    }

    /// Mark a validating version ready.
    pub fn mark_ready(&self, version_id: VersionId, now_ms: i64) -> Result<(), PlatformError> {
        self.transition(
            version_id,
            VersionState::Validating,
            VersionState::Ready,
            now_ms,
            None,
        )
    }

    /// Atomically publish a validated Version and its prepared Durable Object migration.
    pub fn mark_ready_with_durable_object_migration(
        &self,
        version_id: VersionId,
        worker_id: WorkerId,
        plan: &crate::durable_objects::DurableObjectMigrationPlan,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            mark_worker_ready_tx(tx, version_id, worker_id, Some(plan), now_ms)
        })
    }

    /// Atomically publish a validated Version, optional Durable Object migration, container
    /// namespace readiness check, and reserved Workflow versions in one transaction.
    ///
    /// If any Workflow acceptance precondition fails deterministically, all candidate Workflow
    /// versions are rejected/cleared/tombstoned and the Worker version is marked `rejected` in
    /// the same transaction. Any other error rolls back the entire transaction cleanly.
    pub fn mark_ready_with_publications(
        &self,
        instance_id: InstanceId,
        version_id: VersionId,
        worker_id: WorkerId,
        durable_object_migration: Option<&crate::durable_objects::DurableObjectMigrationPlan>,
        workflow_version_ids: &[open_compute_core::WorkflowVersionId],
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_live_worker(tx, instance_id, worker_id)?;
            let entries = if workflow_version_ids.is_empty() {
                Vec::new()
            } else {
                match crate::workflows::WorkflowRepository::check_versions_batch_tx(
                    tx,
                    instance_id,
                    workflow_version_ids,
                )? {
                    Ok(entries) => {
                        if entries
                            .iter()
                            .any(|(wf, _)| wf.target.worker_version_id != version_id)
                        {
                            return Err(invariant());
                        }
                        entries
                    }
                    Err((entries, failing_id, failing_code, err)) => {
                        if entries
                            .iter()
                            .any(|(wf, _)| wf.target.worker_version_id != version_id)
                        {
                            return Err(invariant());
                        }
                        crate::workflows::WorkflowRepository::reject_versions_batch_tx(
                            tx,
                            instance_id,
                            &entries,
                            failing_id,
                            failing_code,
                            now_ms,
                        )?;
                        let changed = tx
                            .execute(
                                "UPDATE worker_versions
                                 SET state = 'rejected', rejected_at_ms = ?1, rejection_code = ?2
                                 WHERE id = ?3 AND worker_id = ?4 AND state = 'validating'",
                                params![now_ms, err.code().as_str(), version_id, worker_id],
                            )
                            .map_err(|_| db_error())?;
                        if changed != 1 {
                            return Err(PlatformError::new(
                                ErrorCode::VersionNotReady,
                                "version state transition precondition failed",
                            ));
                        }
                        return Ok(Err(err));
                    }
                }
            };
            mark_worker_ready_tx(tx, version_id, worker_id, durable_object_migration, now_ms)?;
            if !entries.is_empty() {
                let _ = crate::workflows::WorkflowRepository::apply_validated_versions_batch_tx(
                    tx, &entries, now_ms,
                )?;
            }
            Ok(Ok(()))
        })?
    }

    /// Reject a staging or validating version with a stable safe code.
    pub fn mark_rejected(
        &self,
        version_id: VersionId,
        expected: VersionState,
        code: ErrorCode,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        if !matches!(expected, VersionState::Staging | VersionState::Validating) {
            return Err(invariant());
        }
        self.transition(
            version_id,
            expected,
            VersionState::Rejected,
            now_ms,
            Some(code.as_str()),
        )
    }

    fn transition(
        self,
        version_id: VersionId,
        expected: VersionState,
        target: VersionState,
        now_ms: i64,
        rejection_code: Option<&str>,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE worker_versions
                 SET state = ?1,
                     ready_at_ms = CASE WHEN ?1 = 'ready' THEN ?2 ELSE ready_at_ms END,
                     rejected_at_ms = CASE WHEN ?1 = 'rejected' THEN ?2 ELSE rejected_at_ms END,
                     rejection_code = CASE WHEN ?1 = 'rejected' THEN ?3 ELSE rejection_code END
                 WHERE id = ?4 AND state = ?5",
                    params![
                        target.as_str(),
                        now_ms,
                        rejection_code,
                        version_id,
                        expected.as_str()
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::VersionNotReady,
                    "version state transition precondition failed",
                ));
            }
            if target == VersionState::Ready {
                crate::containers::require_ready_container_namespaces(tx, version_id)?;
            }
            Ok(())
        })
    }

    /// Atomically promote a ready version, optionally using compare-and-swap.
    #[cfg(any(test, feature = "test-support"))]
    pub fn promote(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        target: VersionId,
        expected_active: Option<VersionId>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<WorkerRecord, PlatformError> {
        self.promote_checked(
            instance_id,
            worker_id,
            target,
            expected_active,
            None,
            request_id,
            now_ms,
        )
    }

    /// Promote only if both the optional active pointer and route generation still match.
    #[cfg(any(test, feature = "test-support"))]
    pub fn promote_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        target: VersionId,
        expected_active: Option<VersionId>,
        expected_route_generation: Option<u64>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<WorkerRecord, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.promote_worker_checked(
            instance_id,
            worker_id,
            target,
            expected_active,
            expected_route_generation,
            request_id,
            now_ms,
        )
    }

    /// Promote a version for any live Worker in the instance.
    #[cfg(any(test, feature = "test-support"))]
    pub fn promote_worker_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        target: VersionId,
        expected_active: Option<VersionId>,
        expected_route_generation: Option<u64>,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<WorkerRecord, PlatformError> {
        self.create_deployment_checked(
            instance_id,
            worker_id,
            target,
            expected_active,
            expected_route_generation,
            DeploymentSource::VersionsApi,
            &BTreeMap::new(),
            None,
            request_id,
            now_ms,
            open_compute_core::StartupId::generate(),
        )
        .map(|(worker, _)| worker)
    }

    /// Create one immutable 100-percent Deployment and atomically make it current.
    pub fn create_deployment_checked(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        target: VersionId,
        expected_active: Option<VersionId>,
        expected_route_generation: Option<u64>,
        source: DeploymentSource,
        annotations: &BTreeMap<String, String>,
        observability: Option<&WorkerObservabilityPatch>,
        request_id: RequestId,
        now_ms: i64,
        runtime_startup_id: open_compute_core::StartupId,
    ) -> Result<(WorkerRecord, DeploymentRecord), PlatformError> {
        let splits = [DeploymentSplit {
            version_id: target,
            weight_percent: 100,
        }];
        self.publish_deployment_checked(&PublishDeploymentInput {
            instance_id,
            worker_id,
            splits: &splits,
            expected_active,
            expected_route_generation,
            source,
            annotations,
            observability,
            request_id,
            now_ms,
            runtime_startup_id,
        })
    }

    /// Centralized atomic deployment publication inside one `BEGIN IMMEDIATE` transaction.
    ///
    /// Enforces split shape (non-empty, unique versions, positive weights summing to `100%`),
    /// version ownership and ready state, pure-static (`assets_only`) zero execution
    /// bindings/secrets, quarantine and container policy checks, and atomic active pointer flip.
    pub fn publish_deployment_checked(
        &self,
        input: &PublishDeploymentInput<'_>,
    ) -> Result<(WorkerRecord, DeploymentRecord), PlatformError> {
        self.publish_deployment_with_do_refs(input, None)
    }

    /// Centralized atomic deployment publication that also rechecks validated cross-script DO classes.
    pub fn publish_deployment_with_do_refs(
        &self,
        input: &PublishDeploymentInput<'_>,
        validated_referenced_do_classes: Option<&[(open_compute_core::ResourceId, String)]>,
    ) -> Result<(WorkerRecord, DeploymentRecord), PlatformError> {
        if let Some(patch) = input.observability {
            validate_sampling_rate(patch.head_sampling_rate)?;
            validate_sampling_rate(patch.logs_head_sampling_rate)?;
        }
        let deployment_id = DeploymentId::generate();
        self.db.with_immediate(|tx| {
            let current = require_live_worker(tx, input.instance_id, input.worker_id)?;
            validate_deployment_splits_tx(tx, input.worker_id, input.splits)?;
            if let Some(validated) = validated_referenced_do_classes {
                let retained = crate::durable_objects::externally_referenced_classes_for_owner_conn(
                    tx,
                    input.worker_id,
                )?;
                let validated_set: std::collections::HashSet<_> = validated.iter().collect();
                if retained.iter().any(|entry| !validated_set.contains(entry)) {
                    return Err(PlatformError::new(
                        ErrorCode::ResourceReferenced,
                        "externally referenced Durable Object classes changed during deployment admission",
                    ));
                }
            }
            if input.splits.len() != 1 {
                return Err(PlatformError::new(
                    ErrorCode::SchemaUnsupported,
                    "multi-version traffic splits require the R8.3 splits_json schema",
                ));
            }
            let target = input.splits[0].version_id;
            if input
                .expected_active
                .is_some_and(|expected| current.active_version_id != Some(expected))
                || input
                    .expected_route_generation
                    .is_some_and(|expected| current.route_generation != expected)
            {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deployment compare-and-swap precondition failed",
                ));
            }
            tx.execute(
                "INSERT INTO worker_deployments
                 (id, worker_id, version_id, source, annotations_json, created_at_ms, deleted_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                params![
                    deployment_id,
                    input.worker_id,
                    target,
                    input.source.as_str(),
                    serde_json::to_vec(input.annotations).map_err(|_| invariant())?,
                    input.now_ms,
                ],
            )
            .map_err(|_| db_error())?;
            tx.execute(
                "INSERT INTO deployment_runtime_assessments
                 (deployment_id, state, startup_id, reason, updated_at_ms)
                 VALUES (?1, 'dispatchable', ?2, NULL, ?3)",
                params![deployment_id, input.runtime_startup_id, input.now_ms,],
            )
            .map_err(|_| db_error())?;
            let changed = tx
                .execute(
                    "UPDATE workers SET active_deployment_id = ?1,
                         route_generation = route_generation + 1, updated_at_ms = ?2
                     WHERE id = ?3 AND (SELECT instance_id FROM instance_identity) = ?4 AND deleted_at_ms IS NULL
                       AND route_generation = ?5",
                    params![
                        deployment_id,
                        input.now_ms,
                        input.worker_id,
                        input.instance_id,
                        i64::try_from(current.route_generation).map_err(|_| invariant())?
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::IdempotencyConflict,
                    "Deployment compare-and-swap precondition failed",
                ));
            }
            if let Some(patch) = input.observability {
                let current = tx
                    .query_row(
                        "SELECT generation, enabled, head_sampling_rate, logs_enabled,
                                logs_head_sampling_rate, invocation_logs, persist, updated_at_ms
                         FROM worker_observability_settings WHERE worker_id = ?1",
                        [input.worker_id],
                        map_observability_settings,
                    )
                    .optional()
                    .map_err(|_| db_error())?
                    .ok_or_else(invariant)?;
                let generation = current.generation.checked_add(1).ok_or_else(invariant)?;
                let updated = tx
                    .execute(
                        "UPDATE worker_observability_settings SET generation=?1, enabled=?2,
                           head_sampling_rate=?3, logs_enabled=?4, logs_head_sampling_rate=?5,
                           invocation_logs=?6, persist=?7, updated_at_ms=?8
                         WHERE worker_id=?9 AND generation=?10",
                        params![
                            i64::try_from(generation).map_err(|_| invariant())?,
                            patch.enabled.unwrap_or(current.enabled),
                            patch.head_sampling_rate.or(current.head_sampling_rate),
                            patch.logs_enabled.unwrap_or(current.logs_enabled),
                            patch
                                .logs_head_sampling_rate
                                .or(current.logs_head_sampling_rate),
                            patch.invocation_logs.unwrap_or(current.invocation_logs),
                            patch.persist.unwrap_or(current.persist),
                            input.now_ms,
                            input.worker_id,
                            i64::try_from(current.generation).map_err(|_| invariant())?,
                        ],
                    )
                    .map_err(|_| db_error())?;
                if updated != 1 {
                    return Err(invariant());
                }
                audit(
                    tx,
                    "worker.observability.update",
                    "worker",
                    &input.worker_id.to_string(),
                    input.request_id,
                    format!(r#"{{"generation":{generation}}}"#).as_bytes(),
                    input.now_ms,
                )?;
            }
            crate::promotion::replace_products(tx, input.worker_id, Some(target), input.now_ms)?;
            audit(
                tx,
                "deployment.create",
                "deployment",
                &deployment_id.to_string(),
                input.request_id,
                br#"{"state":"active"}"#,
                input.now_ms,
            )?;
            Ok((
                read_worker_tx(tx, input.instance_id, input.worker_id)?,
                DeploymentRecord {
                    id: deployment_id,
                    worker_id: input.worker_id,
                    version_id: target,
                    source: input.source,
                    annotations: input.annotations.clone(),
                    created_at_ms: input.now_ms,
                    deleted_at_ms: None,
                },
            ))
        })
    }

    /// Quarantine one exactly attributed active deployment and atomically roll back.
    pub fn quarantine_active_deployment(
        &self,
        deployment_id: DeploymentId,
        reason: &str,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<bool, PlatformError> {
        if reason.is_empty() || reason.len() > 128 || reason.chars().any(char::is_control) {
            return Err(invariant());
        }
        self.db.with_immediate(|tx| {
            let current: Option<(String, String)> = tx
                .query_row(
                    "SELECT w.id, (SELECT instance_id FROM instance_identity) FROM workers w
                     JOIN worker_deployments d ON d.id=w.active_deployment_id
                     JOIN deployment_runtime_assessments a ON a.deployment_id=d.id
                     WHERE d.id=?1 AND d.deleted_at_ms IS NULL AND a.state='dispatchable'",
                    [deployment_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|_| db_error())?;
            let Some((worker_id_text, account_id_text)) = current else {
                return Ok(false);
            };
            let worker_id: WorkerId = worker_id_text.parse().map_err(|_| invariant())?;
            // Synchronous quarantine recovery cannot probe whether an older candidate exports
            // externally referenced DO classes; leave the producer unavailable instead of
            // silently rolling back to an incompatible deployment.
            let retained_do_classes =
                crate::durable_objects::externally_referenced_classes_for_owner_conn(
                    tx, worker_id,
                )?;
            let previous = if retained_do_classes.is_empty() {
                let candidate = tx
                    .query_row(
                        "SELECT d.id,d.version_id FROM worker_deployments d
                         JOIN deployment_runtime_assessments a ON a.deployment_id=d.id
                         JOIN worker_versions v ON v.id=d.version_id
                         WHERE d.worker_id=?1 AND d.id!=?2 AND d.deleted_at_ms IS NULL
                           AND a.state='dispatchable' AND v.state='ready'
                         ORDER BY d.created_at_ms DESC, d.id DESC LIMIT 1",
                        params![worker_id_text, deployment_id],
                        |row| Ok((row.get::<_, DeploymentId>(0)?, row.get::<_, VersionId>(1)?)),
                    )
                    .optional()
                    .map_err(|_| db_error())?;
                if let Some((deployment, version)) = candidate {
                    match crate::containers::require_container_policy_associations(tx, version) {
                        Ok(()) => Some(deployment),
                        Err(error) if error.code() == ErrorCode::ConfigInvalid => None,
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let updated = tx
                .execute(
                    "UPDATE deployment_runtime_assessments
                     SET state='quarantined', reason=?2, updated_at_ms=?3
                     WHERE deployment_id=?1 AND state='dispatchable'",
                    params![deployment_id, reason, now_ms],
                )
                .map_err(|_| db_error())?;
            if updated != 1 {
                return Ok(false);
            }
            let changed = tx
                .execute(
                    "UPDATE workers SET active_deployment_id=?1,
                       route_generation=route_generation+1, updated_at_ms=?2
                     WHERE id=?3 AND (SELECT instance_id FROM instance_identity)=?4 AND active_deployment_id=?5",
                    params![
                        previous,
                        now_ms,
                        worker_id_text,
                        account_id_text,
                        deployment_id,
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(invariant());
            }
            let target = previous.map(|id| tx.query_row("SELECT version_id FROM worker_deployments WHERE id=?1", [id], |row| row.get(0))).transpose().map_err(|_| db_error())?;
            crate::promotion::replace_products(tx, worker_id_text.parse().map_err(|_| invariant())?, target, now_ms)?;
            audit(
                tx,
                "deployment.quarantine",
                "deployment",
                &deployment_id.to_string(),
                request_id,
                br#"{"state":"quarantined"}"#,
                now_ms,
            )?;
            Ok(true)
        })
    }
}

fn mark_worker_ready_tx(
    tx: &Transaction<'_>,
    version_id: VersionId,
    worker_id: WorkerId,
    durable_object_migration: Option<&crate::durable_objects::DurableObjectMigrationPlan>,
    now_ms: i64,
) -> Result<(), PlatformError> {
    let changed = tx
        .execute(
            "UPDATE worker_versions SET state = 'ready', ready_at_ms = ?1
             WHERE id = ?2 AND worker_id = ?3 AND state = 'validating'",
            params![now_ms, version_id, worker_id],
        )
        .map_err(|_| db_error())?;
    if changed != 1 {
        return Err(PlatformError::new(
            ErrorCode::VersionNotReady,
            "version state transition precondition failed",
        ));
    }
    if let Some(plan) = durable_object_migration {
        crate::durable_objects::publish_worker_migration_tx(
            tx, worker_id, version_id, plan, now_ms,
        )?;
    }
    crate::containers::require_ready_container_namespaces(tx, version_id)
}

/// Centralized publish-time split and pure-static invariant validator executed inside `BEGIN IMMEDIATE`.
pub(crate) fn validate_deployment_splits_tx(
    tx: &Transaction<'_>,
    worker_id: WorkerId,
    splits: &[DeploymentSplit],
) -> Result<(), PlatformError> {
    if splits.is_empty() {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "deployment must contain at least one version split",
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(splits.len());
    let mut total_weight = 0_u16;
    for split in splits {
        if split.weight_percent == 0 || split.weight_percent > 100 {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "deployment split weight must be between 1 and 100",
            ));
        }
        if !seen.insert(split.version_id) {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "deployment splits cannot reference duplicate versions",
            ));
        }
        total_weight = total_weight.saturating_add(u16::from(split.weight_percent));
    }
    if total_weight != 100 {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "deployment split weights must sum to 100",
        ));
    }

    for split in splits {
        let row: Option<(
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<Vec<u8>>,
            Option<i64>,
            Option<i64>,
        )> = tx
            .query_row(
                "SELECT content_kind, state, deleted_at_ms, main_module,
                        artifact_sha256, artifact_size, artifact_schema_version
                 FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                params![split.version_id, worker_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| db_error())?;
        let Some((
            content_kind,
            state,
            deleted_at_ms,
            main_module,
            artifact_sha256,
            artifact_size,
            artifact_schema_version,
        )) = row
        else {
            return Err(version_not_found());
        };
        if state != "ready" || deleted_at_ms.is_some() {
            return Err(PlatformError::new(
                ErrorCode::VersionNotReady,
                "Deployment target is not a ready Version of this Worker",
            ));
        }
        if content_kind == VersionContentKind::AssetsOnly.as_str() {
            let has_bundle_fields = main_module.is_some()
                || artifact_sha256.is_some()
                || artifact_size.is_some()
                || artifact_schema_version.is_some();
            if has_bundle_fields {
                return Err(invariant());
            }
            verify_pure_static_version_tx(tx, split.version_id)?;
        }
        crate::containers::require_container_policy_associations(tx, split.version_id)?;
        let quarantined: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_deployments d
                   JOIN deployment_runtime_assessments a ON a.deployment_id=d.id
                   WHERE d.worker_id=?1 AND d.version_id=?2 AND a.state='quarantined')",
                params![worker_id, split.version_id],
                |row| row.get(0),
            )
            .map_err(|_| db_error())?;
        if quarantined {
            return Err(PlatformError::new(
                ErrorCode::VersionNotReady,
                "a quarantined Version cannot be activated again",
            ));
        }
    }
    Ok(())
}

fn verify_pure_static_version_tx(
    tx: &Transaction<'_>,
    version_id: VersionId,
) -> Result<(), PlatformError> {
    let has_assets: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM version_assets WHERE version_id = ?1)",
            [version_id],
            |row| row.get(0),
        )
        .map_err(|_| db_error())?;
    if !has_assets {
        return Err(PlatformError::new(
            ErrorCode::VersionInvariantViolation,
            "pure-static version is missing immutable static asset metadata",
        ));
    }
    for query in [
        "SELECT EXISTS(SELECT 1 FROM version_secrets WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_vars WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_bindings WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_artifact_bindings WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM queue_producer_bindings WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM workflow_bindings WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_services WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_cache_policies WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_builtin_bindings WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_containers WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_queue_consumers WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_cron_declarations WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_cron_configs WHERE version_id = ?1)",
        "SELECT EXISTS(SELECT 1 FROM version_python_prepared WHERE version_id = ?1)",
    ] {
        let forbidden: bool = tx
            .query_row(query, [version_id], |row| row.get(0))
            .map_err(|_| db_error())?;
        if forbidden {
            return Err(PlatformError::new(
                ErrorCode::VersionInvariantViolation,
                "pure-static version cannot carry execution bindings or secrets",
            ));
        }
    }
    Ok(())
}
