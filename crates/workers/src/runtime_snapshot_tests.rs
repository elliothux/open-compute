use super::*;

struct RecordsLoaderRevocation(std::sync::Mutex<Vec<String>>);

impl RuntimeValidator for RecordsLoaderRevocation {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(()) })
    }

    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<StartupId, open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(test_startup_id()) })
    }

    fn current_generation(&self) -> Option<StartupId> {
        Some(test_startup_id())
    }

    fn validate_entrypoint(
        &self,
        _candidate: ValidationCandidate,
        _entrypoint: String,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(()) })
    }

    fn revoke_worker_loader_prefix(
        &self,
        prefix: String,
        _expected_generation: StartupId,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async move {
            self.0.lock().unwrap().push(prefix);
            Ok(())
        })
    }
}

struct GenerationChangesAfterCommit {
    admitted: StartupId,
    current: StartupId,
    storage: Arc<PlatformStorage>,
    worker_id: WorkerId,
}

impl RuntimeValidator for GenerationChangesAfterCommit {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(()) })
    }

    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<StartupId, open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(self.admitted) })
    }

    fn current_generation(&self) -> Option<StartupId> {
        let committed = WorkerRepository::new(self.storage.db())
            .get_worker(self.storage.identity().instance_id, self.worker_id)
            .unwrap()
            .active_deployment_id
            .is_some();
        Some(if committed {
            self.current
        } else {
            self.admitted
        })
    }
}

#[tokio::test]
async fn deployment_is_quarantined_when_runtime_generation_changes_during_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Arc::new(
        PlatformStorage::bootstrap(&storage_config(&tmp.path().join("data")), &SystemClock)
            .unwrap(),
    );
    let account = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let (worker, _) = repo
        .create_worker(
            account,
            "generation-race",
            RequestId::generate(),
            1,
            1_000_000,
        )
        .unwrap();
    let mock = MockS3::spawn("open-compute").await;
    let controller = VersionController::new(
        &storage,
        artifact_store(&mock),
        Arc::new(GenerationChangesAfterCommit {
            admitted: StartupId::generate(),
            current: StartupId::generate(),
            storage: storage.clone(),
            worker_id: worker.id,
        }),
        BundleLimits::default(),
    );

    assert_eq!(
        controller
            .create_version(version_request(
                account,
                worker.id,
                "generation-race",
                "secret"
            ))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::RuntimeUnavailable
    );
    assert_eq!(
        repo.get_worker(account, worker.id)
            .unwrap()
            .active_deployment_id,
        None
    );
    let summary = repo.deployment_runtime_assessments().unwrap();
    assert_eq!(summary.dispatchable, 0);
    assert_eq!(summary.quarantined, 1);
    assert_eq!(
        summary.last_quarantine_reason.as_deref(),
        Some("RUNTIME_GENERATION_CHANGED")
    );
}

#[tokio::test]
async fn version_pipeline_uploads_validates_promotes_and_replays() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let (worker, _) = repo
        .create_worker(account, "pipeline", RequestId::generate(), 1, 1_000_000)
        .unwrap();
    let (target, _) = repo
        .create_worker(
            account,
            "pipeline-target",
            RequestId::generate(),
            2,
            1_000_000,
        )
        .unwrap();
    let mock = MockS3::spawn("open-compute").await;
    let revocations = Arc::new(RecordsLoaderRevocation(std::sync::Mutex::new(Vec::new())));
    let validator: Arc<dyn RuntimeValidator> = revocations.clone();
    let controller = VersionController::new(
        &storage,
        artifact_store(&mock),
        validator,
        BundleLimits::default(),
    );
    let mut request = version_request(account, worker.id, "deploy-key", "pipeline-secret-value");
    let artifact_namespace =
        open_compute_storage::cloudflare_artifacts::CloudflareArtifactsRepository::new(
            storage.db(),
        )
        .ensure_namespace(account, "pipeline-artifacts", None, 2)
        .unwrap();
    request.bindings.insert(
        "ARTIFACTS".to_owned(),
        VersionBindingInput {
            kind: BindingKind::ArtifactsNamespace,
            id: artifact_namespace.id,
            permissions: open_compute_core::CanonicalPermissions::default(),
            config: open_compute_core::CanonicalBindingConfig::default(),
        },
    );
    request.runtime_features.worker_loaders = vec!["LOADER".to_owned()];
    request.runtime_features.browsers = vec!["BROWSER".to_owned()];
    request.services.insert(
        "CATALOG".to_owned(),
        VersionServiceInput {
            target: open_compute_storage::services::ServiceTarget::Worker {
                worker_id: target.id,
            },
            entrypoint: Some("CatalogApi".to_owned()),
            props: Some(serde_json::json!({
                "constructor": {"enabled": true},
                "z": [1, {"__proto__": "ordinary JSON data"}],
            })),
        },
    );
    request.runtime_features.cache.entrypoints.insert(
        "CachedApi".to_owned(),
        VersionCachePolicyInput {
            enabled: true,
            cross_version_cache: false,
        },
    );
    let first = controller.create_version(request.clone()).await.unwrap();
    let (version_id, descriptor_hash) = match first {
        CreateVersionOutcome::Applied(result) => {
            assert!(result.deployment.is_some());
            assert_eq!(result.version.state, VersionState::Ready);
            (
                result.version.id,
                hex::encode(result.version.worker_code_sha256),
            )
        }
        CreateVersionOutcome::Replay(_) => panic!("first request cannot replay"),
    };
    assert_eq!(
        repo.get_worker(account, worker.id)
            .unwrap()
            .active_version_id,
        Some(version_id)
    );
    assert_eq!(
        revocations.0.lock().unwrap().as_slice(),
        &[worker_loader_generation_prefix(
            account,
            worker.id,
            worker.route_generation,
        )]
    );
    assert_eq!(mock.object_count(), 1);
    let replay = controller.create_version(request.clone()).await.unwrap();
    match replay {
        CreateVersionOutcome::Replay(bytes) => {
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains(&version_id.to_string()));
            assert!(!text.contains("pipeline-secret-value"));
        }
        CreateVersionOutcome::Applied(_) => panic!("idempotency replay created a version"),
    }
    assert_eq!(repo.list_versions(account, worker.id).unwrap().len(), 1);
    assert_eq!(mock.object_count(), 1);

    let source = RuntimeSource::new(
        storage.clone(),
        artifact_store(&mock),
        BundleLimits::default(),
        python_runtime_pin(),
    )
    .unwrap();
    let snapshot = source
        .resolve(
            &loader_key(account, worker.id, version_id),
            &descriptor_hash,
            RuntimeScope::Runtime,
        )
        .await
        .unwrap();
    assert!(format!("{source:?}").contains("RuntimeSource"));
    assert!(format!("{snapshot:?}").contains("RuntimeSnapshot"));
    assert!(format!("{:?}", snapshot.modules[0]).contains("RuntimeModule"));
    assert_eq!(snapshot.modules.len(), 1);
    assert_eq!(snapshot.vars["MODE"], "production");
    let observability = snapshot.observability.as_ref().unwrap();
    assert_eq!(observability.instance_id, account.to_string());
    assert_eq!(observability.worker_id, worker.id.to_string());
    assert_eq!(observability.version_id, version_id.to_string());
    assert_eq!(observability.script_name, worker.name);
    assert_eq!(observability.observability_generation, 1);
    assert!(observability.enabled && observability.logs_enabled && observability.persist);
    assert_eq!(snapshot.services.len(), 1);
    assert_eq!(snapshot.bindings.len(), 1);
    assert_eq!(
        snapshot.bindings[0].descriptor.kind,
        BindingKind::ArtifactsNamespace
    );
    assert_eq!(snapshot.services[0].descriptor.name, "CATALOG");
    assert_eq!(
        snapshot.services[0].descriptor.target,
        open_compute_storage::services::ServiceTarget::Worker {
            worker_id: target.id
        }
    );
    assert_eq!(
        snapshot.services[0].descriptor.entrypoint.as_deref(),
        Some("CatalogApi")
    );
    assert_eq!(
        snapshot.services[0].descriptor.props,
        request.services["CATALOG"].props
    );
    assert_eq!(
        snapshot.secrets["API_TOKEN"].expose(),
        "pipeline-secret-value"
    );
    assert!(!format!("{snapshot:?}").contains("pipeline-secret-value"));
    let namespace =
        worker_loader_namespace_key(account, worker.id, snapshot.route_generation, "LOADER");
    assert_eq!(
        snapshot.worker_loaders,
        vec![RuntimeWorkerLoaderBinding {
            name: "LOADER".to_owned(),
            namespace_key: namespace.clone(),
        }]
    );
    assert!(namespace.starts_with(&worker_loader_namespace_prefix(account, worker.id)));
    assert!(!namespace.starts_with(&worker_loader_namespace_prefix(
        InstanceId::generate(),
        worker.id
    )));
    assert!(!format!("{snapshot:?}").contains(&namespace));
    assert!(!format!("{:?}", snapshot.worker_loaders).contains(&namespace));
    let payload = RuntimeSource::internal_payload(&snapshot).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(payload.expose()).unwrap();
    assert_eq!(snapshot.browser_bindings.len(), 1);
    assert_eq!(snapshot.browser_bindings[0].name, "BROWSER");
    assert_eq!(snapshot.browser_bindings[0].descriptor_sha256.len(), 64);
    assert_eq!(
        wire["browserBindings"],
        serde_json::json!([{
            "name": "BROWSER", "descriptorSha256": snapshot.browser_bindings[0].descriptor_sha256
        }])
    );
    assert_eq!(
        wire["workerLoaders"],
        serde_json::json!([{ "name": "LOADER", "namespaceKey": namespace }])
    );
    assert!(
        std::str::from_utf8(payload.expose())
            .unwrap()
            .contains("pipeline-secret-value")
    );
    assert!(
        std::str::from_utf8(payload.expose())
            .unwrap()
            .contains("observabilityGeneration")
    );
    assert!(!format!("{payload:?}").contains("pipeline-secret-value"));
    assert_eq!(
        source
            .resolve(
                &loader_key(account, worker.id, version_id),
                "bad-descriptor",
                RuntimeScope::Runtime,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::VersionInvariantViolation
    );

    let cache = Arc::new(
        ArtifactCache::open(
            root.join("artifact-cache-test"),
            CacheConfig {
                max_bytes: 64 * 1024 * 1024,
                high_watermark_ratio: 0.9,
                low_watermark_ratio: 0.5,
                partial_grace_ms: 50,
                max_artifact_bytes: 32 * 1024 * 1024,
            },
            StartupId::generate(),
        )
        .unwrap(),
    );
    let cached_source = RuntimeSource::new(
        storage.clone(),
        artifact_store(&mock),
        BundleLimits::default(),
        python_runtime_pin(),
    )
    .unwrap()
    .with_cache(cache);
    let probe = cached_source
        .resolve(
            &loader_key(account, worker.id, version_id),
            &descriptor_hash,
            RuntimeScope::Probe,
        )
        .await
        .unwrap();
    assert!(probe.secrets.is_empty());
    assert!(probe.observability.is_none());
    assert_eq!(probe.modules, snapshot.modules);
    assert_eq!(
        source
            .resolve(
                &loader_key(account, worker.id, version_id),
                &descriptor_hash,
                RuntimeScope::Validation,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::VersionNotReady
    );

    let canonical_service_props =
        serde_json::to_vec(request.services["CATALOG"].props.as_ref().unwrap()).unwrap();
    let mut conflict = request;
    conflict.secrets.insert(
        "API_TOKEN".to_owned(),
        SecretString::new("different-secret"),
    );
    assert_eq!(
        controller
            .create_version(conflict)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(repo.version_referrers(version_id).unwrap().len(), 1);
    assert_eq!(
        repo.prune_expired_idempotency(10_000 + 24 * 60 * 60 * 1_000 + 1, 64)
            .unwrap(),
        1
    );
    assert!(repo.version_referrers(version_id).unwrap().is_empty());

    for entry in fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = fs::read(path).unwrap();
            assert!(
                !bytes
                    .windows(b"pipeline-secret-value".len())
                    .any(|window| { window == b"pipeline-secret-value" })
            );
        }
    }

    // Simulate out-of-band corruption by removing production guards. The
    // RuntimeSource descriptor checks must still fail closed.
    let conn = rusqlite::Connection::open(root.join("control.sqlite")).unwrap();
    conn.execute_batch("DROP TRIGGER version_services_update_guard;")
        .unwrap();
    conn.execute(
        "UPDATE version_services SET props_json = ?1 WHERE version_id = ?2 AND binding_name = 'CATALOG'",
        rusqlite::params![
            br#"{"z":[1,{"__proto__":"ordinary JSON data"}],"constructor":{"enabled":true}}"#,
            version_id
        ],
    )
    .unwrap();
    assert_eq!(
        source
            .resolve(
                &loader_key(account, worker.id, version_id),
                &descriptor_hash,
                RuntimeScope::Runtime,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::VersionInvariantViolation
    );
    conn.execute(
        "UPDATE version_services SET props_json = ?1 WHERE version_id = ?2 AND binding_name = 'CATALOG'",
        rusqlite::params![
            canonical_service_props,
            version_id
        ],
    )
    .unwrap();
    conn.execute_batch("DROP TRIGGER version_immutable_guard;")
        .unwrap();
    conn.execute(
        "UPDATE worker_versions SET worker_code_sha256 = zeroblob(32) WHERE id = ?1",
        [version_id],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        source
            .resolve(
                &loader_key(account, worker.id, version_id),
                &descriptor_hash,
                RuntimeScope::Runtime,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::VersionInvariantViolation
    );
}

#[tokio::test]
async fn d1_binding_payload_forwards_limits_without_changing_worker_code_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Arc::new(
        PlatformStorage::bootstrap(&storage_config(&tmp.path().join("data")), &SystemClock)
            .unwrap(),
    );
    let account = storage.identity().instance_id;
    let db_resource = open_compute_storage::resources::ResourceRepository::new(storage.db())
        .reserve_create(
            &open_compute_storage::resources::ReserveResourceCreate {
                instance_id: account,
                kind: BindingKind::D1Database,
                name: "limits-db",
                idempotency_key: "limits-db",
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &[9; 32],
                resource_id: open_compute_core::ResourceId::generate(),
                driver_schema_version: 1,
                request_id: RequestId::generate(),
                now_ms: 1,
                expires_at_ms: 1_000,
            },
            100,
        )
        .unwrap();
    let open_compute_storage::resources::ResourceCreateReservation::Reserved(db_record) =
        db_resource
    else {
        panic!("expected reserved D1 resource");
    };
    let db_quota = 128 * 1024 * 1024_u64;
    open_compute_storage::d1::D1DatabaseRepository::new(storage.db())
        .ensure_database(&db_record, "d1/test/limits-db/data.sqlite", 1, db_quota)
        .unwrap();
    open_compute_storage::resources::ResourceRepository::new(storage.db())
        .mark_ready(db_record.id, 2)
        .unwrap();

    let (worker, _) = WorkerRepository::new(storage.db())
        .create_worker(account, "d1-limits-worker", RequestId::generate(), 3, 100)
        .unwrap();
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let mut request = version_request(account, worker.id, "d1-limits-v1", "secret-val");
    request.now_ms = 4;
    request.bindings.insert(
        "DB".to_owned(),
        VersionBindingInput {
            kind: BindingKind::D1Database,
            id: db_record.id,
            permissions: open_compute_core::CanonicalPermissions {
                read: true,
                write: true,
            },
            config: open_compute_core::CanonicalBindingConfig::default(),
        },
    );
    let CreateVersionOutcome::Applied(created) = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    )
    .create_version(request)
    .await
    .unwrap() else {
        panic!("expected applied version");
    };
    let digest_hex = hex::encode(created.version.worker_code_sha256);
    let key = loader_key(account, worker.id, created.version.id);
    let pin = python_runtime_pin();

    let without_cfg = RuntimeSource::new(
        storage.clone(),
        artifacts.clone(),
        BundleLimits::default(),
        pin.clone(),
    )
    .unwrap()
    .resolve(&key, &digest_hex, RuntimeScope::Runtime)
    .await
    .unwrap();
    let d1_cfg = open_compute_core::D1Config {
        max_result_rows: 42,
        max_result_bytes: 65_536,
        ..Default::default()
    };
    let with_cfg = RuntimeSource::new(storage, artifacts, BundleLimits::default(), pin)
        .unwrap()
        .with_d1_limits(&d1_cfg)
        .resolve(&key, &digest_hex, RuntimeScope::Runtime)
        .await
        .unwrap();

    assert_eq!(without_cfg.worker_code_sha256, digest_hex);
    assert_eq!(with_cfg.worker_code_sha256, digest_hex);
    let payload = RuntimeSource::internal_payload(&with_cfg).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(payload.expose()).unwrap();
    assert_eq!(
        wire["bindings"][0]["limits"],
        serde_json::json!({
            "maxResultRows": 42,
            "maxResultBytes": 65536,
            "maxDatabaseBytes": db_quota,
        })
    );
}
