use super::*;

impl<'a> WorkerRepository<'a> {
    /// List force deletions that must complete before runtime admission starts.
    pub fn force_delete_intents(&self) -> Result<Vec<WorkerDeleteIntent>, PlatformError> {
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT worker_id, request_id
                     FROM worker_delete_intents ORDER BY created_at_ms, worker_id",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, WorkerId>(0)?, row.get::<_, RequestId>(1)?))
                })
                .map_err(|_| db_error())?;
            let mut intents = Vec::new();
            for row in rows {
                let (worker_id, request_id) = row.map_err(|_| db_error())?;
                intents.push(WorkerDeleteIntent {
                    worker_id,
                    request_id,
                });
            }
            Ok(intents)
        })
    }

    /// Persist a crash-recoverable force-delete fence before runtime rotation.
    pub fn begin_force_delete(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            require_live_worker(tx, instance_id, worker_id)?;
            tx.execute(
                "INSERT INTO worker_delete_intents(worker_id, request_id, created_at_ms)
                 VALUES(?1, ?2, ?3)
                 ON CONFLICT(worker_id) DO NOTHING",
                params![worker_id, request_id, now_ms],
            )
            .map_err(|_| db_error())?;
            Ok(())
        })
    }

    /// Read an immutable version with vars and secret ciphertext in one snapshot.
    pub fn version_snapshot(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
        allow_validating: bool,
    ) -> Result<VersionSnapshot, PlatformError> {
        self.db.with_read(|conn| {
            let worker = conn
                .query_row(
                    "SELECT id, (SELECT instance_id FROM instance_identity), name,
                        (SELECT version_id FROM worker_deployments WHERE id=workers.active_deployment_id),
                        do_storage_id, route_generation, created_at_ms, updated_at_ms, deleted_at_ms,
                        ownership, active_deployment_id
                 FROM workers WHERE id = ?1 AND (SELECT instance_id FROM instance_identity) = ?2",
                    params![worker_id, instance_id],
                    map_worker,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(worker_not_found)?;
            if worker.deleted_at_ms.is_some() {
                return Err(PlatformError::new(
                    ErrorCode::WorkerDeleted,
                    "Worker is tombstoned",
                ));
            }
            let version = conn
                .query_row(
                    "SELECT id, worker_id, version_number, content_kind, state, artifact_sha256,
                        artifact_size, artifact_schema_version, main_module,
                        worker_code_sha256, loader_schema_version, created_at_ms,
                        ready_at_ms, rejected_at_ms, rejection_code, deleted_at_ms,
                        compatibility_date, compatibility_flags_json,
                        resource_limits_json
                 FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                    params![version_id, worker_id],
                    map_version,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(version_not_found)?;
            if version.state != VersionState::Ready
                && !(allow_validating && version.state == VersionState::Validating)
            {
                return Err(PlatformError::new(
                    ErrorCode::VersionNotReady,
                    "version is not available to RuntimeSource",
                ));
            }
            let vars = read_vars(conn, version_id)?;
            let secrets = read_secrets(conn, version_id)?;
            let python_prepared = python_prepared::read_python_prepared_conn(conn, version_id)?;
            let python = version.main_module.as_deref().is_some_and(|name| name.ends_with(".py"));
            if (!python && python_prepared.is_some())
                || (python && version.state == VersionState::Ready && python_prepared.is_none())
            {
                return Err(invariant());
            }
            let bindings = crate::bindings::read_version_bindings_conn(conn, version_id)?;
            let queue_bindings = crate::queues::read_version_bindings_conn(conn, version_id)?;
            Ok(VersionSnapshot {
                instance_id,
                worker,
                assets: crate::assets::read_assets_conn(conn, version_id)?,
                version,
                python_prepared,
                annotations: read_version_annotations(conn, version_id)?,
                vars,
                secrets,
                bindings,
                queue_bindings,
                workflow_bindings: crate::workflows::bindings::read_workflow_bindings(
                    conn, version_id,
                )?,
                services: crate::services::read_version_services_conn(conn, version_id)?,
                cache_policies: crate::runtime_features::read_cache_policies_conn(
                    conn, version_id,
                )?,
                builtin_bindings: crate::runtime_features::read_builtin_bindings_conn(
                    conn, version_id,
                )?,
            })
        })
    }
}

/// Read an immutable retained version snapshot from a historical (V13..V28) read-only connection.
///
/// Tolerates tables added after V13 (such as `version_python_prepared`) being absent on older schemas.
pub(crate) fn version_snapshot_historical_conn(
    conn: &rusqlite::Connection,
    instance_id: InstanceId,
    worker_id: WorkerId,
    version_id: VersionId,
) -> Result<VersionSnapshot, PlatformError> {
    let worker = conn
        .query_row(
            "SELECT id, (SELECT instance_id FROM instance_identity), name,
                (SELECT version_id FROM worker_deployments WHERE id=workers.active_deployment_id),
                do_storage_id, route_generation, created_at_ms, updated_at_ms, deleted_at_ms,
                ownership, active_deployment_id
             FROM workers WHERE id = ?1 AND (SELECT instance_id FROM instance_identity) = ?2",
            params![worker_id, instance_id],
            map_worker,
        )
        .optional()
        .map_err(|_| db_error())?
        .ok_or_else(worker_not_found)?;
    if worker.deleted_at_ms.is_some() {
        return Err(PlatformError::new(
            ErrorCode::WorkerDeleted,
            "Worker is tombstoned",
        ));
    }
    let version = conn
        .query_row(
            "SELECT id, worker_id, version_number, content_kind, state, artifact_sha256,
                artifact_size, artifact_schema_version, main_module,
                worker_code_sha256, loader_schema_version, created_at_ms,
                ready_at_ms, rejected_at_ms, rejection_code, deleted_at_ms,
                compatibility_date, compatibility_flags_json,
                resource_limits_json
             FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
            params![version_id, worker_id],
            map_version,
        )
        .optional()
        .map_err(|_| db_error())?
        .ok_or_else(version_not_found)?;
    if !matches!(
        version.state,
        VersionState::Staging | VersionState::Validating | VersionState::Ready
    ) {
        return Err(PlatformError::new(
            ErrorCode::VersionNotReady,
            "version is not available for conversion",
        ));
    }
    let vars = read_vars(conn, version_id)?;
    let secrets = read_secrets(conn, version_id)?;
    let python_prepared =
        if crate::schema_migrations::table_exists(conn, "version_python_prepared")? {
            python_prepared::read_python_prepared_conn(conn, version_id)?
        } else {
            None
        };
    let bindings = crate::bindings::read_version_bindings_conn(conn, version_id)?;
    let queue_bindings = crate::queues::read_version_bindings_conn(conn, version_id)?;
    Ok(VersionSnapshot {
        instance_id,
        worker,
        assets: crate::assets::read_assets_conn(conn, version_id)?,
        version,
        python_prepared,
        annotations: read_version_annotations(conn, version_id)?,
        vars,
        secrets,
        bindings,
        queue_bindings,
        workflow_bindings: crate::workflows::bindings::read_workflow_bindings(conn, version_id)?,
        services: crate::services::read_version_services_conn(conn, version_id)?,
        cache_policies: crate::runtime_features::read_cache_policies_conn(conn, version_id)?,
        builtin_bindings: crate::runtime_features::read_builtin_bindings_conn(conn, version_id)?,
    })
}

impl WorkerRepository<'_> {
    /// List all versions, newest first.
    pub fn list_versions(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<VersionRecord>, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, worker_id, version_number, content_kind, state, artifact_sha256,
                        artifact_size, artifact_schema_version, main_module,
                        worker_code_sha256, loader_schema_version, created_at_ms,
                        ready_at_ms, rejected_at_ms, rejection_code, deleted_at_ms,
                        compatibility_date, compatibility_flags_json,
                        resource_limits_json
                 FROM worker_versions WHERE worker_id = ?1
                 ORDER BY version_number DESC",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map([worker_id], map_version)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Read immutable closed Cloudflare annotations for one instance-scoped Version.
    pub fn version_annotations(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<BTreeMap<String, String>, PlatformError> {
        self.get_worker_version(instance_id, worker_id, version_id)?;
        self.db
            .with_read(|conn| read_version_annotations(conn, version_id))
    }

    /// Read one version while enforcing the instance and Worker boundary.
    pub fn get_version(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<VersionRecord, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.get_worker_version(instance_id, worker_id, version_id)
    }

    /// Authorize a ready tenant version whose owning Worker is still live.
    pub fn authorize_runtime_version(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<VersionRecord, PlatformError> {
        self.db.with_read(|conn| {
            conn.query_row(
                "SELECT d.id, d.worker_id, d.version_number, d.content_kind, d.state,
                        d.artifact_sha256, d.artifact_size, d.artifact_schema_version,
                        d.main_module, d.worker_code_sha256, d.loader_schema_version,
                        d.created_at_ms, d.ready_at_ms, d.rejected_at_ms, d.rejection_code,
                        d.deleted_at_ms, d.compatibility_date, d.compatibility_flags_json,
                        d.resource_limits_json
                 FROM worker_versions d
                 JOIN workers w ON w.id = d.worker_id
                 WHERE d.id = ?1 AND d.worker_id = ?2 AND (SELECT instance_id FROM instance_identity) = ?3
                   AND w.ownership = 'tenant' AND w.deleted_at_ms IS NULL
                   AND d.state = 'ready' AND d.deleted_at_ms IS NULL",
                params![
                    version_id,
                    worker_id,
                    instance_id
                ],
                map_version,
            )
            .optional()
            .map_err(|_| db_error())?
            .ok_or_else(version_not_found)
        })
    }

    /// Read one version for any Worker in the instance.
    pub fn get_worker_version(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<VersionRecord, PlatformError> {
        self.get_worker(instance_id, worker_id)?;
        self.db.with_read(|conn| {
            conn.query_row(
                "SELECT id, worker_id, version_number, content_kind, state, artifact_sha256,
                        artifact_size, artifact_schema_version, main_module,
                        worker_code_sha256, loader_schema_version, created_at_ms,
                        ready_at_ms, rejected_at_ms, rejection_code, deleted_at_ms,
                        compatibility_date, compatibility_flags_json,
                        resource_limits_json
                 FROM worker_versions WHERE id = ?1 AND worker_id = ?2",
                params![version_id, worker_id],
                map_version,
            )
            .optional()
            .map_err(|_| db_error())?
            .ok_or_else(version_not_found)
        })
    }

    /// List immutable Deployment history newest first.
    pub fn list_deployments(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<DeploymentRecord>, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.db.with_read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT id,worker_id,version_id,source,annotations_json,created_at_ms,deleted_at_ms
                     FROM worker_deployments WHERE worker_id=?1 AND deleted_at_ms IS NULL
                     ORDER BY created_at_ms DESC,id DESC",
                )
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([worker_id], map_deployment)
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Read one immutable Deployment.
    pub fn get_deployment(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        deployment_id: DeploymentId,
    ) -> Result<DeploymentRecord, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.get_worker_deployment(instance_id, worker_id, deployment_id)
    }

    /// Read one immutable Deployment for any live Worker.
    pub fn get_worker_deployment(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        deployment_id: DeploymentId,
    ) -> Result<DeploymentRecord, PlatformError> {
        self.get_worker(instance_id, worker_id)?;
        self.db.with_read(|conn| {
            conn.query_row(
                "SELECT id,worker_id,version_id,source,annotations_json,created_at_ms,deleted_at_ms
                 FROM worker_deployments WHERE id=?1 AND worker_id=?2 AND deleted_at_ms IS NULL",
                params![deployment_id, worker_id],
                map_deployment,
            )
            .optional()
            .map_err(|_| db_error())?
            .ok_or_else(version_not_found)
        })
    }

    /// Tombstone a non-current Deployment without changing Version history.
    pub fn delete_deployment(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        deployment_id: DeploymentId,
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.db.with_immediate(|tx| {
            let changed = tx
                .execute(
                    "UPDATE worker_deployments SET deleted_at_ms=?1
                     WHERE id=?2 AND worker_id=?3 AND deleted_at_ms IS NULL
                       AND NOT EXISTS(SELECT 1 FROM workers WHERE active_deployment_id=?2)",
                    params![now_ms, deployment_id, worker_id],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(PlatformError::new(
                    ErrorCode::VersionActive,
                    "Deployment is current, missing, or already deleted",
                ));
            }
            audit(
                tx,
                "deployment.delete",
                "deployment",
                &deployment_id.to_string(),
                request_id,
                br#"{"state":"deleted"}"#,
                now_ms,
            )
        })
    }

    /// Resolve one active canonical hostname for the ingress transport that received the
    /// request, and freeze its active version.
    pub fn resolve_route(
        &self,
        hostname_ascii: &str,
        path: &str,
        transport: IngressTransport,
    ) -> Result<RouteSnapshot, PlatformError> {
        self.db.with_read(|conn| {
            let route = conn
                .query_row(
                    "SELECT r.id, (SELECT instance_id FROM instance_identity), r.worker_id, c.hostname_ascii,
                            r.path_prefix, r.entrypoint, r.generation, r.created_at_ms,
                            r.exposure, r.transport, r.external_scheme, r.external_port
                     FROM hostname_claims c
                     JOIN worker_host_routes r ON r.claim_id = c.id
                     WHERE c.hostname_ascii = ?1
                       AND c.namespace = 'worker' AND r.transport = ?3
                       AND r.namespace = c.namespace AND r.exposure = c.exposure
                       AND c.state = 'active' AND r.state = 'active'
                       AND ?2 LIKE r.path_prefix || '%'
                     LIMIT 1",
                    params![hostname_ascii, path, transport.as_str()],
                    map_route,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(route_not_found)?;
            let worker = conn
                .query_row(
                    "SELECT id, (SELECT instance_id FROM instance_identity), name,
                        (SELECT version_id FROM worker_deployments WHERE id=workers.active_deployment_id),
                        do_storage_id, route_generation, created_at_ms, updated_at_ms, deleted_at_ms,
                        ownership, active_deployment_id
                 FROM workers WHERE id = ?1 AND (SELECT instance_id FROM instance_identity) = ?2 AND deleted_at_ms IS NULL",
                    params![route.worker_id, route.instance_id],
                    map_worker,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(route_not_found)?;
            let active_deployment = worker.active_deployment_id.ok_or_else(route_not_found)?;
            let deployment = conn
                .query_row(
                    "SELECT id,worker_id,version_id,source,annotations_json,created_at_ms,deleted_at_ms
                     FROM worker_deployments WHERE id=?1 AND worker_id=?2 AND deleted_at_ms IS NULL",
                    params![active_deployment, worker.id],
                    map_deployment,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(route_not_found)?;
            let active = deployment.version_id;
            let version = conn
                .query_row(
                    "SELECT id, worker_id, version_number, content_kind, state, artifact_sha256,
                        artifact_size, artifact_schema_version, main_module,
                        worker_code_sha256, loader_schema_version, created_at_ms,
                        ready_at_ms, rejected_at_ms, rejection_code, deleted_at_ms,
                        compatibility_date, compatibility_flags_json,
                        resource_limits_json
                 FROM worker_versions WHERE id = ?1 AND worker_id = ?2 AND state = 'ready'",
                    params![active, worker.id],
                    map_version,
                )
                .optional()
                .map_err(|_| db_error())?
                .ok_or_else(route_not_found)?;
            Ok(RouteSnapshot {
                route,
                worker,
                deployment,
                assets: crate::assets::read_assets_conn(conn, active)?,
                version,
            })
        })
    }

    /// List active routes owned by one live Worker visible to tenant APIs.
    pub fn list_routes(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<RouteRecord>, PlatformError> {
        self.get_tenant_worker(instance_id, worker_id)?;
        self.list_worker_routes(instance_id, worker_id)
    }

    /// List active routes for any live Worker in the instance.
    pub fn list_worker_routes(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
    ) -> Result<Vec<RouteRecord>, PlatformError> {
        self.get_worker(instance_id, worker_id)?;
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT r.id, (SELECT instance_id FROM instance_identity), r.worker_id, c.hostname_ascii,
                            r.path_prefix, r.entrypoint, r.generation, r.created_at_ms,
                            r.exposure, r.transport, r.external_scheme, r.external_port
                     FROM worker_host_routes r
                     JOIN hostname_claims c ON c.id = r.claim_id
                     WHERE (SELECT instance_id FROM instance_identity) = ?1 AND r.worker_id = ?2
                       AND r.state = 'active' AND c.state = 'active'
                     ORDER BY c.hostname_ascii, r.id",
                )
                .map_err(|_| db_error())?;
            let rows = stmt
                .query_map(
                    params![instance_id, worker_id],
                    map_route,
                )
                .map_err(|_| db_error())?;
            collect_rows(rows)
        })
    }

    /// Atomically verify a pre-fenced version set, disable routes, and tombstone a Worker.
    pub fn delete_worker(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        expected_versions: &[VersionId],
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.delete_worker_inner(
            instance_id,
            worker_id,
            expected_versions,
            request_id,
            now_ms,
            false,
        )
    }

    /// Complete a previously admitted force delete, including inbound Service references.
    pub fn finish_force_delete(
        &self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        expected_versions: &[VersionId],
        request_id: RequestId,
        now_ms: i64,
    ) -> Result<(), PlatformError> {
        self.delete_worker_inner(
            instance_id,
            worker_id,
            expected_versions,
            request_id,
            now_ms,
            true,
        )
    }

    fn delete_worker_inner(
        self,
        instance_id: InstanceId,
        worker_id: WorkerId,
        expected_versions: &[VersionId],
        request_id: RequestId,
        now_ms: i64,
        force: bool,
    ) -> Result<(), PlatformError> {
        self.db.with_immediate(|tx| {
            let worker = require_live_worker(tx, instance_id, worker_id)?;
            let intent: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_delete_intents WHERE worker_id=?1)",
                    [worker_id],
                    |row| row.get(0),
                )
                .map_err(|_| db_error())?;
            if force != intent {
                return Err(PlatformError::new(
                    ErrorCode::VersionReferenced,
                    if force {
                        "force deletion intent is missing"
                    } else {
                        "force deletion is already in progress"
                    },
                ));
            }
            let actual_versions = {
                let mut statement = tx
                    .prepare(
                        "SELECT id FROM worker_versions
                         WHERE worker_id = ?1 AND deleted_at_ms IS NULL ORDER BY id",
                    )
                    .map_err(|_| db_error())?;
                let rows = statement
                    .query_map([worker_id], |row| row.get::<_, VersionId>(0))
                    .map_err(|_| db_error())?;
                let mut values = Vec::new();
                for row in rows {
                    values.push(row.map_err(|_| db_error())?);
                }
                values
            };
            let mut expected = expected_versions.to_vec();
            expected.sort_unstable_by_key(ToString::to_string);
            expected.dedup();
            if actual_versions != expected {
                return Err(PlatformError::new(
                    ErrorCode::VersionReferenced,
                    "Worker version set changed during deletion admission",
                ));
            }
            if !force {
                let inbound_service: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM version_services s
                            JOIN worker_versions d ON d.id = s.version_id
                            JOIN workers caller ON caller.id = d.worker_id
                            WHERE s.target_kind = 'worker' AND s.target_worker_id = ?1
                              AND caller.id != ?1
                              AND (SELECT instance_id FROM instance_identity) = ?2
                              AND caller.deleted_at_ms IS NULL
                              AND d.state IN ('staging', 'validating', 'ready')
                        )",
                        params![worker_id, instance_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| db_error())?;
                if inbound_service {
                    return Err(PlatformError::new(
                        ErrorCode::ServiceTargetReferenced,
                        "Worker is retained by another version Service declaration",
                    ));
                }
                let inbound_do: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM version_bindings b
                            JOIN do_namespaces n ON n.resource_id = b.resource_id
                            JOIN worker_versions d ON d.id = b.version_id
                            JOIN workers caller ON caller.id = d.worker_id
                            WHERE b.kind = 'do_namespace'
                              AND n.owner_worker_id = ?1
                              AND caller.id != ?1
                              AND (SELECT instance_id FROM instance_identity) = ?2
                              AND caller.deleted_at_ms IS NULL
                              AND d.deleted_at_ms IS NULL
                              AND d.state IN ('staging', 'validating', 'ready')
                        )",
                        params![worker_id, instance_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| db_error())?;
                if inbound_do {
                    return Err(PlatformError::new(
                        ErrorCode::ResourceReferenced,
                        "Worker Durable Object namespace is retained by another Worker version",
                    ));
                }
                let inbound_workflow: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM workflow_bindings b
                            JOIN workflow_definitions f ON f.id = b.definition_id
                            JOIN workflow_versions v ON v.id = f.current_version_id
                            JOIN worker_versions d ON d.id = b.version_id
                            JOIN workers caller ON caller.id = d.worker_id
                            WHERE v.worker_id = ?1
                              AND f.state != 'tombstoned'
                              AND caller.id != ?1
                              AND (SELECT instance_id FROM instance_identity) = ?2
                              AND caller.deleted_at_ms IS NULL
                              AND d.deleted_at_ms IS NULL
                              AND d.state IN ('staging', 'validating', 'ready')
                        )",
                        params![worker_id, instance_id],
                        |row| row.get(0),
                    )
                    .map_err(|_| db_error())?;
                if inbound_workflow {
                    return Err(PlatformError::new(
                        ErrorCode::WorkflowReferenced,
                        "Worker Workflow definition is retained by another Worker version",
                    ));
                }
            }
            let generation = worker
                .route_generation
                .checked_add(1)
                .ok_or_else(invariant)?;
            tx.execute(
                "UPDATE worker_host_routes SET state = 'tombstoned', generation = ?1,
                        updated_at_ms = ?2, deleted_at_ms = ?2
                 WHERE (SELECT instance_id FROM instance_identity) = ?3 AND worker_id = ?4 AND state = 'active'",
                params![
                    i64::try_from(generation).map_err(|_| invariant())?,
                    now_ms,
                    instance_id,
                    worker_id
                ],
            )
            .map_err(|_| db_error())?;
            tx.execute(
                "UPDATE hostname_claims SET state = 'tombstoned', generation = ?1,
                        updated_at_ms = ?2, deleted_at_ms = ?2
                 WHERE id IN (SELECT claim_id FROM worker_host_routes
                              WHERE (SELECT instance_id FROM instance_identity) = ?3 AND worker_id = ?4)
                   AND state = 'active'",
                params![
                    i64::try_from(generation).map_err(|_| invariant())?,
                    now_ms,
                    instance_id,
                    worker_id
                ],
            )
            .map_err(|_| db_error())?;
            let changed = tx
                .execute(
                    "UPDATE workers SET active_deployment_id = NULL,
                            route_generation = ?1, updated_at_ms = ?2, deleted_at_ms = ?2
                     WHERE id = ?3 AND (SELECT instance_id FROM instance_identity) = ?4 AND deleted_at_ms IS NULL",
                    params![
                        i64::try_from(generation).map_err(|_| invariant())?,
                        now_ms,
                        worker_id,
                        instance_id
                    ],
                )
                .map_err(|_| db_error())?;
            if changed != 1 {
                return Err(worker_not_found());
            }
            tx.execute(
                "UPDATE workflow_definitions SET availability='unavailable',availability_code='WORKER_DELETED',updated_at_ms=?2
                 WHERE state!='tombstoned' AND current_version_id IN
                   (SELECT id FROM workflow_versions WHERE worker_id=?1)",
                params![worker_id, now_ms],
            )
            .map_err(|_| db_error())?;
            tx.execute(
                "DELETE FROM resource_referrers
                 WHERE referrer_kind = 'version_binding'
                   AND referrer_id IN (
                     SELECT b.id FROM version_bindings b
                     JOIN worker_versions d ON d.id = b.version_id
                     WHERE d.worker_id = ?1
                   )",
                [worker_id],
            )
            .map_err(|_| db_error())?;
            tx.execute(
                "DELETE FROM queue_referrers
                 WHERE referrer_kind = 'producer_binding'
                   AND referrer_id IN (
                     SELECT b.id FROM queue_producer_bindings b
                     JOIN worker_versions d ON d.id = b.version_id
                     WHERE d.worker_id = ?1
                   )",
                [worker_id],
            )
            .map_err(|_| db_error())?;
            tx.execute(
                "DELETE FROM workflow_referrers
                 WHERE referrer_kind = 'binding'
                   AND referrer_id IN (
                     SELECT b.id FROM workflow_bindings b
                     JOIN worker_versions d ON d.id = b.version_id
                     WHERE d.worker_id = ?1
                   )",
                [worker_id],
            )
            .map_err(|_| db_error())?;
            if force {
                tx.execute(
                    "DELETE FROM worker_delete_intents WHERE worker_id=?1",
                    [worker_id],
                )
                .map_err(|_| db_error())?;
            }
            audit(
                tx,
                "worker.delete",
                "worker",
                &worker_id.to_string(),
                request_id,
                br#"{"state":"tombstoned"}"#,
                now_ms,
            )
        })
    }
}
