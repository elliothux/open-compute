use super::*;
use crate::assets::{
    AssetEntryV1, AssetManifestV1, AssetRoutingConfigV1, HtmlHandling, NotFoundHandling,
};
use crate::{ModuleInput, ModuleType};
use open_compute_artifacts::{
    ArtifactStore, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with,
};
use open_compute_core::{DataConfig, PlatformConfig, SystemClock};

fn version_assets(binding: Option<&str>, worker_first: RunWorkerFirst) -> VersionAssets {
    VersionAssets {
        manifest: AssetManifestV1 {
            schema_version: 1,
            entries: vec![AssetEntryV1 {
                path: "/index.html".to_owned(),
                sha256: hex::encode([1; 32]),
                size: 1,
                content_type: "text/html".to_owned(),
            }],
        },
        routing: AssetRoutingConfigV1 {
            schema_version: 1,
            binding: binding.map(str::to_owned),
            run_worker_first: worker_first,
            html_handling: HtmlHandling::AutoTrailingSlash,
            not_found_handling: NotFoundHandling::None,
            headers: Vec::new(),
            redirects: Vec::new(),
        },
    }
}

fn assets_only_request(assets: &VersionAssets) -> CreateVersionRequest {
    CreateVersionRequest {
        instance_id: InstanceId::generate(),
        worker_id: WorkerId::generate(),
        idempotency_key: "asset-test".to_owned(),
        content: VersionContent::AssetsOnly {
            assets: assets.clone(),
        },
        vars: BTreeMap::new(),
        secrets: BTreeMap::new(),
        bindings: BTreeMap::new(),
        services: BTreeMap::new(),
        runtime_features: VersionRuntimeFeatures {
            compatibility_date: "2026-09-08".to_owned(),
            ..Default::default()
        },
        queue_consumers: Vec::new(),
        crons: Vec::new(),
        deployment_source: None,
        observability: None,
        request_id: RequestId::generate(),
        now_ms: 1,
    }
}

fn worker_request(
    account_id: InstanceId,
    worker_id: WorkerId,
    source: &[u8],
) -> CreateVersionRequest {
    let bundle = CanonicalBundle::build(
        "index.js",
        vec![ModuleInput {
            name: "index.js".to_owned(),
            module_type: ModuleType::EsModule,
            bytes: source.to_vec(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    CreateVersionRequest {
        instance_id: account_id,
        worker_id,
        idempotency_key: "migration-replay".to_owned(),
        content: VersionContent::Worker {
            bundle: bundle.into_bytes().into(),
            assets: None,
        },
        vars: BTreeMap::new(),
        secrets: BTreeMap::new(),
        bindings: BTreeMap::new(),
        services: BTreeMap::new(),
        runtime_features: VersionRuntimeFeatures {
            compatibility_date: "2026-09-08".to_owned(),
            ..Default::default()
        },
        queue_consumers: Vec::new(),
        crons: Vec::new(),
        deployment_source: None,
        observability: None,
        request_id: RequestId::generate(),
        now_ms: 1,
    }
}

struct WorkflowValidator {
    workflow_error: Option<ErrorCode>,
}

impl RuntimeValidator for WorkflowValidator {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<StartupId, PlatformError>> + Send + '_>> {
        Box::pin(async { "018f47a2-3b4c-7def-8abc-0123456789ab".parse() })
    }

    fn current_generation(&self) -> Option<StartupId> {
        "018f47a2-3b4c-7def-8abc-0123456789ab".parse().ok()
    }

    fn validate_workflow(
        &self,
        _target: WorkflowTarget,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        let error = self.workflow_error;
        Box::pin(async move {
            error.map_or(Ok(()), |code| {
                Err(PlatformError::new(code, "workflow validation test failure"))
            })
        })
    }
}

#[tokio::test]
async fn default_entrypoint_validation_and_internal_error_are_stable() {
    let validator: Arc<dyn RuntimeValidator> = Arc::new(|_: ValidationCandidate| async { Ok(()) });
    let candidate = ValidationCandidate {
        instance_id: InstanceId::generate(),
        worker_id: WorkerId::generate(),
        version_id: VersionId::generate(),
        worker_code_sha256: [3; 32],
    };
    assert_eq!(
        validator
            .validate_entrypoint(candidate.clone(), "named".to_owned())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::EntrypointNotFound
    );
    assert_eq!(invariant().code(), ErrorCode::VersionInvariantViolation);
    assert_eq!(
        validator
            .validate_durable_object_class(candidate, "Counter".to_owned())
            .await
            .unwrap_err()
            .code(),
        ErrorCode::DoClassNotFound
    );
}

#[test]
fn assets_only_content_rejects_execution_and_binding_collisions() {
    let assets = version_assets(Some("ASSETS"), RunWorkerFirst::All(false));
    let prepared = PreparedAssets::prepare(assets.clone()).unwrap();
    let content = PreparedContent::AssetsOnly {
        assets: prepared.clone(),
    };
    let request = assets_only_request(&assets);
    assert!(validate_asset_content(&request, &content, &BTreeMap::new()).is_ok());
    assert_eq!(content.kind(), VersionContentKind::AssetsOnly);
    assert!(content.bundle().is_none());
    assert_eq!(
        content.assets().unwrap().manifest.manifest(),
        &assets.manifest
    );
    assert_eq!(content.assets().unwrap().routing.routing(), &assets.routing);
    assert!(content.admission_bytes().unwrap() > 64 * 1024);

    let mut vars = BTreeMap::new();
    vars.insert("ASSETS".to_owned(), serde_json::json!(true));
    assert_eq!(
        validate_asset_content(&request, &content, &vars)
            .unwrap_err()
            .code(),
        ErrorCode::BindingTypeMismatch
    );

    let mut request = assets_only_request(&version_assets(None, RunWorkerFirst::All(false)));
    let content = PreparedContent::AssetsOnly {
        assets: PreparedAssets::prepare(version_assets(None, RunWorkerFirst::All(false))).unwrap(),
    };
    request
        .secrets
        .insert("SECRET".to_owned(), SecretString::new("value"));
    assert_eq!(
        validate_asset_content(&request, &content, &BTreeMap::new())
            .unwrap_err()
            .code(),
        ErrorCode::AssetConfigUnsupported
    );

    let request = assets_only_request(&version_assets(None, RunWorkerFirst::All(true)));
    let content = PreparedContent::AssetsOnly {
        assets: PreparedAssets::prepare(version_assets(None, RunWorkerFirst::All(true))).unwrap(),
    };
    assert_eq!(
        validate_asset_content(&request, &content, &BTreeMap::new())
            .unwrap_err()
            .code(),
        ErrorCode::AssetConfigUnsupported
    );
}

#[test]
fn asset_store_errors_are_sanitized_by_product_semantics() {
    for (input, expected) in [
        (
            ErrorCode::ArtifactIntegrityError,
            ErrorCode::AssetIntegrityError,
        ),
        (ErrorCode::CacheEntryCorrupt, ErrorCode::AssetIntegrityError),
        (ErrorCode::LimitInvalid, ErrorCode::AssetLimitExceeded),
        (
            ErrorCode::ArtifactUnavailable,
            ErrorCode::AssetStorageUnavailable,
        ),
    ] {
        assert_eq!(
            map_asset_store_error(&PlatformError::new(input, "unsafe upstream detail")).code(),
            expected
        );
    }
}

#[test]
fn staged_prepared_bundle_preserves_manifest_digest_size_and_admission() {
    let canonical = CanonicalBundle::build(
        "index.js",
        vec![ModuleInput {
            name: "index.js".to_owned(),
            module_type: ModuleType::EsModule,
            bytes: b"export default { fetch() { return new Response('ok') } }".to_vec(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bundle.ocb");
    std::fs::write(&path, canonical.bytes()).unwrap();
    let staged = StagedBundle::open(path, BundleLimits::default()).unwrap();
    let prepared = PreparedBundle::prepare(
        &VersionBundle::Staged(staged.clone()),
        BundleLimits::default(),
    )
    .unwrap();

    assert_eq!(prepared.manifest(), staged.manifest());
    assert_eq!(prepared.sha256(), staged.sha256());
    assert_eq!(prepared.size().unwrap(), staged.size());
    assert_eq!(prepared.admission_bytes().unwrap(), 64 * 1024);
}

#[test]
fn runtime_features_prepare_every_builtin_and_preserve_compatibility_for_workerd() {
    let features = VersionRuntimeFeatures {
        compatibility_date: "2026-09-08".to_owned(),
        compatibility_flags: vec!["nodejs_compat".to_owned()],
        worker_loaders: vec!["LOADER".to_owned()],
        browsers: vec!["BROWSER".to_owned()],
        cache: VersionCacheInput {
            default: VersionCachePolicyInput {
                enabled: true,
                cross_version_cache: false,
            },
            entrypoints: BTreeMap::from([(
                "named".to_owned(),
                VersionCachePolicyInput {
                    enabled: true,
                    cross_version_cache: true,
                },
            )]),
        },
        ai: Some(VersionAiInput {
            binding: "AI".to_owned(),
        }),
        images: Some(VersionImagesInput {
            binding: "IMAGES".to_owned(),
        }),
        version_metadata: Some(VersionVersionMetadataInput {
            binding: "VERSION".to_owned(),
            tag: Some("release-1".to_owned()),
        }),
        module_bindings: BTreeMap::from([
            (
                "WASM".to_owned(),
                VersionModuleBindingInput {
                    module: "module.wasm".to_owned(),
                    kind: ModuleBindingKind::WasmModule,
                },
            ),
            (
                "TEXT".to_owned(),
                VersionModuleBindingInput {
                    module: "message.txt".to_owned(),
                    kind: ModuleBindingKind::TextBlob,
                },
            ),
            (
                "DATA".to_owned(),
                VersionModuleBindingInput {
                    module: "data.bin".to_owned(),
                    kind: ModuleBindingKind::DataBlob,
                },
            ),
        ]),
        ..VersionRuntimeFeatures::default()
    };
    assert_eq!(
        validate_compatibility(&features).unwrap(),
        ["nodejs_compat"]
    );
    let (cache, cache_rows, descriptors, rows) = prepare_runtime_features(&features).unwrap();
    assert!(cache.enabled);
    assert_eq!(cache_rows.len(), 2);
    assert_eq!(descriptors.len(), 8);
    assert_eq!(rows.len(), 8);
    assert!(
        descriptors
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name)
    );
    assert!(rows.iter().all(|row| row.descriptor_sha256 != [0; 32]));
    assert!(rows.iter().any(|row| row.kind == BuiltinBindingKind::Ai));
    assert!(
        rows.iter()
            .any(|row| row.kind == BuiltinBindingKind::Browser && row.name == "BROWSER")
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == BuiltinBindingKind::WasmModule)
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == BuiltinBindingKind::TextBlob)
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == BuiltinBindingKind::DataBlob)
    );

    let mut unsupported_date = features.clone();
    unsupported_date.compatibility_date = "2025-01-01".to_owned();
    assert_eq!(
        validate_compatibility(&unsupported_date).unwrap(),
        ["nodejs_compat"]
    );
    let mut unsupported_flag = features;
    unsupported_flag.compatibility_flags = vec!["unsupported".to_owned(), "unsupported".to_owned()];
    assert_eq!(
        validate_compatibility(&unsupported_flag).unwrap(),
        ["unsupported", "unsupported"]
    );
    unsupported_flag.compatibility_date = "x".repeat(33);
    assert_eq!(
        validate_compatibility(&unsupported_flag)
            .unwrap_err()
            .code(),
        ErrorCode::CompatibilityUnsupported
    );
}

#[test]
fn migration_replay_identity_includes_version_content_and_exact_plan() {
    let account_id = InstanceId::generate();
    let worker_id = WorkerId::generate();
    let first = worker_request(account_id, worker_id, b"export default { fetch() {} }");
    let changed = worker_request(
        account_id,
        worker_id,
        b"export default { fetch() { return new Response('changed') } }",
    );
    let first_content = PreparedContent::prepare(&first.content, BundleLimits::default()).unwrap();
    let changed_content =
        PreparedContent::prepare(&changed.content, BundleLimits::default()).unwrap();
    let plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    let version_id = VersionId::generate();
    let first_fingerprint = request_fingerprint(
        &first,
        &first_content,
        &BTreeMap::new(),
        Some(version_id),
        Some(&plan),
    )
    .unwrap();
    assert_ne!(
        first_fingerprint,
        request_fingerprint(
            &changed,
            &changed_content,
            &BTreeMap::new(),
            Some(version_id),
            Some(&plan),
        )
        .unwrap()
    );
    assert_ne!(
        first_fingerprint,
        request_fingerprint(
            &first,
            &first_content,
            &BTreeMap::new(),
            Some(VersionId::generate()),
            Some(&plan),
        )
        .unwrap()
    );
    let changed_plan = DurableObjectMigrationPlan {
        new_sqlite_classes: vec!["Different".to_owned()],
        ..plan
    };
    assert_ne!(
        first_fingerprint,
        request_fingerprint(
            &first,
            &first_content,
            &BTreeMap::new(),
            Some(version_id),
            Some(&changed_plan),
        )
        .unwrap()
    );
}

#[tokio::test]
async fn binding_preparation_rejects_stale_or_cross_authority_inputs() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("data");
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: root.clone(),
            master_key_file: root.join("keys/master.key"),
            master_key_env: None,
            sqlite_busy_timeout_ms: 5_000,
            free_space_soft_bytes: 1_073_741_824,
            free_space_hard_bytes: 268_435_456,
        },
        &SystemClock,
    )
    .unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let worker = workers
        .create_worker(
            account,
            "binding-owner",
            RequestId::generate(),
            1,
            1_000_000,
        )
        .unwrap()
        .0;
    let mock = MockS3::spawn("open-compute").await;
    let (data_path, key_path) = if cfg!(windows) {
        (r"C:\open-compute", r"C:\open-compute\keys\master.key")
    } else {
        (
            "/var/lib/open-compute",
            "/var/lib/open-compute/keys/master.key",
        )
    };
    let s3 = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_path}'
master_key_file = '{key_path}'

[storage]
backend = "s3"
endpoint = "{}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
"#,
        mock.endpoint
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .expect("S3 config")
    .clone();
    let credentials = resolve_s3_credentials_with(
        &s3,
        &MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let controller = VersionController::new(
        &storage,
        ArtifactStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap()),
        Arc::new(|_: ValidationCandidate| async { Ok(()) }),
        BundleLimits::default(),
    );
    let mut request = worker_request(account, worker.id, b"export default {};");
    let version = VersionId::generate();

    let assert_binding_error = |request: &CreateVersionRequest, expected| {
        let Err(error) = controller.prepare_bindings(request, version) else {
            panic!("invalid binding was accepted");
        };
        assert_eq!(error.code(), expected);
    };
    request.bindings.insert(
        "WORKFLOW".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::generate(),
            permissions: CanonicalPermissions {
                read: false,
                write: false,
            },
            config: CanonicalBindingConfig::default(),
        },
    );
    assert_binding_error(&request, ErrorCode::WorkflowBindingStale);
    request.bindings.get_mut("WORKFLOW").unwrap().permissions = CanonicalPermissions::default();
    assert_binding_error(&request, ErrorCode::WorkflowBindingStale);

    request.bindings.clear();
    request.bindings.insert(
        "QUEUE".to_owned(),
        VersionBindingInput {
            kind: BindingKind::QueueProducer,
            id: ResourceId::generate(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("Invalid".to_owned()),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    assert_binding_error(&request, ErrorCode::BindingTypeMismatch);

    request.bindings.clear();
    request.bindings.insert(
        "KV".to_owned(),
        VersionBindingInput {
            kind: BindingKind::KvNamespace,
            id: ResourceId::generate(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("Invalid".to_owned()),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    assert_binding_error(&request, ErrorCode::BindingTypeMismatch);

    let resources = ResourceRepository::new(storage.db());
    let fingerprint = [7; 32];
    let resource_id = ResourceId::generate();
    let reservation = open_compute_storage::resources::ReserveResourceCreate {
        instance_id: account,
        kind: BindingKind::KvNamespace,
        name: "binding-kv",
        idempotency_key: "binding-kv",
        fingerprint_key_id: "test-key",
        request_fingerprint: &fingerprint,
        resource_id,
        driver_schema_version: 1,
        request_id: RequestId::generate(),
        now_ms: 3,
        expires_at_ms: 10_000,
    };
    resources.reserve_create(&reservation, 1_000_000).unwrap();
    request.bindings.clear();
    request.bindings.insert(
        "KV".to_owned(),
        VersionBindingInput {
            kind: BindingKind::KvNamespace,
            id: resource_id,
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
        },
    );
    assert_binding_error(&request, ErrorCode::ResourceNotReady);
    resources.mark_ready(resource_id, 4).unwrap();
    request.bindings.get_mut("KV").unwrap().kind = BindingKind::R2Bucket;
    assert_binding_error(&request, ErrorCode::ResourceNotFound);

    let other_worker = workers
        .create_worker(
            account,
            "other-binding-owner",
            RequestId::generate(),
            5,
            1_000_000,
        )
        .unwrap()
        .0;
    let namespace_id = ResourceId::generate();
    let namespace = match resources
        .reserve_create(
            &open_compute_storage::resources::ReserveResourceCreate {
                instance_id: account,
                kind: BindingKind::DoNamespace,
                name: "cross-authority-do",
                idempotency_key: "cross-authority-do",
                fingerprint_key_id: "test-key",
                request_fingerprint: &[8; 32],
                resource_id: namespace_id,
                driver_schema_version:
                    open_compute_storage::durable_objects::DO_NAMESPACE_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 6,
                expires_at_ms: 10_000,
            },
            1_000_000,
        )
        .unwrap()
    {
        open_compute_storage::resources::ResourceCreateReservation::Reserved(value) => value,
        other => panic!("unexpected reservation: {other:?}"),
    };
    DurableObjectRepository::new(&storage)
        .ensure_namespace(&namespace, other_worker.id, "CrossAuthorityCounter")
        .unwrap();
    resources.mark_ready(namespace_id, 7).unwrap();
    request.bindings.clear();
    request.bindings.insert(
        "COUNTER".to_owned(),
        VersionBindingInput {
            kind: BindingKind::DoNamespace,
            id: namespace_id,
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
        },
    );
    let prepared = controller
        .prepare_bindings(&request, VersionId::generate())
        .expect("cross-script DO binding to active live owner should prepare");
    assert!(
        prepared.durable_object_classes.is_empty(),
        "caller must not be asked to export another Worker's DO class"
    );
    workers
        .delete_worker(account, other_worker.id, &[], RequestId::generate(), 8)
        .unwrap();
    assert_binding_error(&request, ErrorCode::DoNamespaceNotFound);

    let queue_id = QueueId::generate();
    QueueRepository::new(storage.db())
        .insert_creating(
            account,
            queue_id,
            "binding-queue",
            open_compute_storage::queues::QueueConfig::default(),
            5,
        )
        .unwrap();
    request.bindings.clear();
    request.bindings.insert(
        "QUEUE".to_owned(),
        VersionBindingInput {
            kind: BindingKind::QueueProducer,
            id: ResourceId::from_uuid(queue_id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
        },
    );
    assert_binding_error(&request, ErrorCode::QueueNotReady);

    request.bindings.clear();
    request.services.insert(
        "MISSING".to_owned(),
        VersionServiceInput {
            target: open_compute_storage::services::ServiceTarget::Worker {
                worker_id: WorkerId::generate(),
            },
            entrypoint: None,
            props: None,
        },
    );
    assert_binding_error(&request, ErrorCode::ServiceBindingDenied);
}

#[tokio::test]
async fn worker_validation_publishes_reserved_workflow_before_ready() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("data");
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: root.clone(),
            master_key_file: root.join("keys/master.key"),
            master_key_env: None,
            sqlite_busy_timeout_ms: 5_000,
            free_space_soft_bytes: 1_073_741_824,
            free_space_hard_bytes: 268_435_456,
        },
        &SystemClock,
    )
    .unwrap();
    let account = storage.identity().instance_id;
    let worker = WorkerRepository::new(storage.db())
        .create_worker(
            account,
            "workflow-owner",
            RequestId::generate(),
            1,
            1_000_000,
        )
        .unwrap()
        .0;
    let mut request = worker_request(account, worker.id, b"export default {};");
    request.now_ms = 2;
    let workflows = WorkflowRepository::new(storage.db());
    let reservation = workflows
        .reserve_definition(
            account,
            "orders",
            "OrderWorkflow",
            &request.request_id.to_string(),
            1,
        )
        .unwrap();
    request.bindings.insert(
        "ORDERS".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::from_uuid(reservation.definition.id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("OrderWorkflow".to_owned()),
                workflow_reservation_fence: Some(reservation.fence),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    let mock = MockS3::spawn("open-compute").await;
    let (data_path, key_path) = if cfg!(windows) {
        (r"C:\open-compute", r"C:\open-compute\keys\master.key")
    } else {
        (
            "/var/lib/open-compute",
            "/var/lib/open-compute/keys/master.key",
        )
    };
    let s3 = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_path}'
master_key_file = '{key_path}'

[storage]
backend = "s3"
endpoint = "{}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
"#,
        mock.endpoint
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .unwrap()
    .clone();
    let credentials = resolve_s3_credentials_with(
        &s3,
        &MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let result = VersionController::new(
        &storage,
        ArtifactStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap()),
        Arc::new(WorkflowValidator {
            workflow_error: None,
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![reservation.clone()])
    .create_version(request)
    .await
    .unwrap();
    let CreateVersionOutcome::Applied(result) = result else {
        panic!("new request unexpectedly replayed");
    };
    assert_eq!(result.version.state, VersionState::Ready);
    let definition = workflows
        .definition(account, reservation.definition.id)
        .unwrap();
    assert_eq!(definition.state, ResourceState::Ready);
    assert!(definition.current_version_id.is_some());
    assert!(
        format!(
            "{:?}",
            VersionController::new(
                &storage,
                ArtifactStore::new(
                    ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap()
                ),
                Arc::new(WorkflowValidator {
                    workflow_error: None
                }),
                BundleLimits::default(),
            )
        )
        .contains("VersionController")
    );

    for (name, code, expected_state) in [
        (
            "rejected",
            ErrorCode::WorkflowVersionNotReady,
            VersionState::Rejected,
        ),
        (
            "transient",
            ErrorCode::PlatformUnavailable,
            VersionState::Rejected,
        ),
    ] {
        let worker = WorkerRepository::new(storage.db())
            .create_worker(account, name, RequestId::generate(), 3, 1_000_000)
            .unwrap()
            .0;
        let mut request = worker_request(account, worker.id, b"export default {};");
        request.idempotency_key = format!("{name}-workflow");
        request.now_ms = 4;
        let reservation = workflows
            .reserve_definition(
                account,
                &format!("{name}-workflow"),
                "OrderWorkflow",
                &request.request_id.to_string(),
                3,
            )
            .unwrap();
        request.bindings.insert(
            "ORDERS".to_owned(),
            VersionBindingInput {
                kind: BindingKind::Workflow,
                id: ResourceId::from_uuid(reservation.definition.id.as_uuid()).unwrap(),
                permissions: CanonicalPermissions::default(),
                config: CanonicalBindingConfig {
                    workflow_class_name: Some("OrderWorkflow".to_owned()),
                    workflow_reservation_fence: Some(reservation.fence),
                    ..CanonicalBindingConfig::default()
                },
            },
        );
        let error = VersionController::new(
            &storage,
            ArtifactStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap()),
            Arc::new(WorkflowValidator {
                workflow_error: Some(code),
            }),
            BundleLimits::default(),
        )
        .with_workflow_reservations(vec![reservation])
        .create_version(request)
        .await
        .unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(
            WorkerRepository::new(storage.db())
                .list_versions(account, worker.id)
                .unwrap()[0]
                .state,
            expected_state
        );
    }
}

#[tokio::test]
async fn multi_workflow_conflict_rejects_and_tombstones_siblings_and_reopens_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let (data_path, key_path) = if cfg!(windows) {
        (r"C:\open-compute", r"C:\open-compute\keys\master.key")
    } else {
        (
            "/var/lib/open-compute",
            "/var/lib/open-compute/keys/master.key",
        )
    };
    let s3 = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_path}'
master_key_file = '{key_path}'

[storage]
backend = "s3"
endpoint = "{}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
"#,
        mock.endpoint
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .unwrap()
    .clone();
    let credentials = resolve_s3_credentials_with(
        &s3,
        &MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let artifacts =
        ArtifactStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap());
    let workflows = WorkflowRepository::new(storage.db());

    // Owner A publishes workflow "taken".
    let owner_a = WorkerRepository::new(storage.db())
        .create_worker(account, "owner-a", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let mut req_a = worker_request(account, owner_a.id, b"export default {};");
    req_a.idempotency_key = "owner-a-init".to_owned();
    req_a.now_ms = 2;
    let res_taken_a = workflows
        .reserve_definition(
            account,
            "taken",
            "TakenFlow",
            &req_a.request_id.to_string(),
            1,
        )
        .unwrap();
    req_a.bindings.insert(
        "TAKEN".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::from_uuid(res_taken_a.definition.id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("TakenFlow".to_owned()),
                workflow_reservation_fence: Some(res_taken_a.fence),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(WorkflowValidator {
            workflow_error: None,
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![res_taken_a.clone()])
    .create_version(req_a)
    .await
    .unwrap();

    // Owner B reserves a clean new workflow "sibling" AND conflicting workflow "taken".
    let owner_b = WorkerRepository::new(storage.db())
        .create_worker(account, "owner-b", RequestId::generate(), 3, 1_000_000)
        .unwrap()
        .0;
    let mut req_b = worker_request(account, owner_b.id, b"export default {};");
    req_b.idempotency_key = "owner-b-batch".to_owned();
    req_b.now_ms = 4;
    let res_sibling = workflows
        .reserve_definition(
            account,
            "sibling",
            "SiblingFlow",
            &req_b.request_id.to_string(),
            3,
        )
        .unwrap();
    let res_taken_b = workflows
        .reserve_definition(
            account,
            "taken",
            "TakenFlow",
            &req_b.request_id.to_string(),
            3,
        )
        .unwrap();
    for (binding_name, res, class_name) in [
        ("SIBLING", &res_sibling, "SiblingFlow"),
        ("TAKEN", &res_taken_b, "TakenFlow"),
    ] {
        req_b.bindings.insert(
            binding_name.to_owned(),
            VersionBindingInput {
                kind: BindingKind::Workflow,
                id: ResourceId::from_uuid(res.definition.id.as_uuid()).unwrap(),
                permissions: CanonicalPermissions::default(),
                config: CanonicalBindingConfig {
                    workflow_class_name: Some(class_name.to_owned()),
                    workflow_reservation_fence: Some(res.fence),
                    ..CanonicalBindingConfig::default()
                },
            },
        );
    }
    let err = VersionController::new(
        &storage,
        artifacts,
        Arc::new(WorkflowValidator {
            workflow_error: None,
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![res_sibling.clone(), res_taken_b.clone()])
    .create_version(req_b)
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::WorkflowNameConflict);

    // Sibling must NOT be ready or validating, both reservations must be cleared, and owner-b is rejected.
    let sibling_def = workflows
        .definition(account, res_sibling.definition.id)
        .unwrap();
    assert!(sibling_def.current_version_id.is_none());
    assert!(sibling_def.reservation_owner.is_none());
    let taken_def = workflows
        .definition(account, res_taken_b.definition.id)
        .unwrap();
    assert!(taken_def.reservation_owner.is_none());
    assert_eq!(
        WorkerRepository::new(storage.db())
            .list_versions(account, owner_b.id)
            .unwrap()[0]
            .state,
        VersionState::Rejected
    );
    assert!(workflows.pending_versions(None, 100).unwrap().is_empty());
    drop(storage);

    // Immediate reopen runs full Workflow catalog integrity check (`verify_catalog`).
    let reopened = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    WorkflowRepository::new(reopened.db())
        .verify_catalog()
        .unwrap();
}

async fn workflow_test_artifacts(mock_endpoint: &str) -> ArtifactStore {
    let (data_path, key_path) = if cfg!(windows) {
        (r"C:\open-compute", r"C:\open-compute\keys\master.key")
    } else {
        (
            "/var/lib/open-compute",
            "/var/lib/open-compute/keys/master.key",
        )
    };
    let s3 = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_path}'
master_key_file = '{key_path}'

[storage]
backend = "s3"
endpoint = "{mock_endpoint}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
"#
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .unwrap()
    .clone();
    let credentials = resolve_s3_credentials_with(
        &s3,
        &MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    ArtifactStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap())
}

fn stage_validating_worker_and_workflow(
    storage: &PlatformStorage,
    account: InstanceId,
    worker_name: &str,
    workflow_name: &str,
    class_name: &str,
    now_ms: i64,
) -> (
    WorkerId,
    VersionId,
    WorkflowDefinitionReservation,
    open_compute_storage::workflows::WorkflowVersion,
) {
    let workers = WorkerRepository::new(storage.db());
    let workflows = WorkflowRepository::new(storage.db());
    let worker = workers
        .create_worker(
            account,
            worker_name,
            RequestId::generate(),
            now_ms,
            1_000_000,
        )
        .unwrap()
        .0;
    let request_id = RequestId::generate();
    let reservation = workflows
        .reserve_definition(
            account,
            workflow_name,
            class_name,
            &request_id.to_string(),
            now_ms,
        )
        .unwrap();
    let version_id = VersionId::generate();
    let version = workers
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id: account,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([0x11; 32]),
                artifact_size: Some(16),
                artifact_schema_version: Some(WORKER_BUNDLE_SCHEMA_VERSION),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [0x22; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id,
                now_ms: now_ms + 1,
            },
            &open_compute_storage::worker_repository::NewVersionProducts::default(),
            100,
        )
        .unwrap();
    workers.begin_validation(version.id).unwrap();
    let wf_version = workflows
        .stage_reserved_version(
            account,
            reservation.definition.id,
            version.id,
            class_name,
            &reservation,
            now_ms + 1,
        )
        .unwrap();
    (worker.id, version.id, reservation, wf_version)
}

#[tokio::test]
async fn scheduler_skips_and_finish_version_refuses_validating_workflow_on_non_ready_worker() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = workflow_test_artifacts(&mock.endpoint).await;
    let workflows = WorkflowRepository::new(storage.db());

    // Simulate persisted validating rows without controller cleanup (e.g. crash mid-validation).
    let (_, worker_version_id, res_a, wf_version) = stage_validating_worker_and_workflow(
        &storage,
        account,
        "pending-owner",
        "pending-flow-a",
        "PendingFlowA",
        1,
    );
    assert_eq!(wf_version.state, VersionState::Validating);
    assert_eq!(wf_version.target.worker_version_id, worker_version_id);

    // Scheduler pending_versions must skip validating Workflow backed by non-ready Worker.
    assert!(workflows.pending_versions(None, 100).unwrap().is_empty());

    // finish_version(accepted=true) must refuse without mutating Workflow version or definition.
    let finish_err = workflows
        .finish_version(account, wf_version.target.workflow_version_id, true, 10)
        .unwrap_err();
    assert_eq!(finish_err.code(), ErrorCode::WorkflowVersionNotReady);
    assert_eq!(
        workflows
            .version(account, wf_version.target.workflow_version_id)
            .unwrap()
            .state,
        VersionState::Validating
    );
    assert_eq!(
        workflows
            .definition(account, res_a.definition.id)
            .unwrap()
            .state,
        ResourceState::Creating
    );

    // Duplicate Workflow reservation entries in one publish are deduplicated cleanly.
    let dup_worker = WorkerRepository::new(storage.db())
        .create_worker(account, "dup-owner", RequestId::generate(), 11, 1_000_000)
        .unwrap()
        .0;
    let mut dup_req = worker_request(account, dup_worker.id, b"export default {};");
    dup_req.idempotency_key = "dup-workflow-alias".to_owned();
    dup_req.now_ms = 12;
    let res_dup = workflows
        .reserve_definition(
            account,
            "dup-flow",
            "DupFlow",
            &dup_req.request_id.to_string(),
            11,
        )
        .unwrap();
    for binding_name in ["DUP_ONE", "DUP_TWO"] {
        dup_req.bindings.insert(
            binding_name.to_owned(),
            VersionBindingInput {
                kind: BindingKind::Workflow,
                id: ResourceId::from_uuid(res_dup.definition.id.as_uuid()).unwrap(),
                permissions: CanonicalPermissions::default(),
                config: CanonicalBindingConfig {
                    workflow_class_name: Some("DupFlow".to_owned()),
                    workflow_reservation_fence: Some(res_dup.fence),
                    ..CanonicalBindingConfig::default()
                },
            },
        );
    }
    let outcome = VersionController::new(
        &storage,
        artifacts,
        Arc::new(WorkflowValidator {
            workflow_error: None,
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![res_dup.clone(), res_dup.clone()])
    .create_version(dup_req)
    .await
    .unwrap();
    assert!(matches!(outcome, CreateVersionOutcome::Applied(_)));
    assert_eq!(
        workflows
            .definition(account, res_dup.definition.id)
            .unwrap()
            .state,
        ResourceState::Ready
    );
}

#[tokio::test]
async fn live_transient_probe_failure_allows_immediate_retry_without_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = workflow_test_artifacts(&mock.endpoint).await;
    let workflows = WorkflowRepository::new(storage.db());

    let worker = WorkerRepository::new(storage.db())
        .create_worker(account, "live-retry", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let mut first_req = worker_request(account, worker.id, b"export default {};");
    first_req.idempotency_key = "live-retry-1".to_owned();
    first_req.now_ms = 2;
    let first_res = workflows
        .reserve_definition(
            account,
            "live-retry-flow",
            "OrderWorkflow",
            &first_req.request_id.to_string(),
            1,
        )
        .unwrap();
    first_req.bindings.insert(
        "ORDERS".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::from_uuid(first_res.definition.id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("OrderWorkflow".to_owned()),
                workflow_reservation_fence: Some(first_res.fence),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    let err = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(WorkflowValidator {
            workflow_error: Some(ErrorCode::PlatformUnavailable),
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![first_res.clone()])
    .create_version(first_req)
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PlatformUnavailable);
    assert_eq!(
        WorkerRepository::new(storage.db())
            .list_versions(account, worker.id)
            .unwrap()[0]
            .state,
        VersionState::Rejected
    );
    assert_eq!(
        workflows
            .versions(account, first_res.definition.id, 0, 10)
            .unwrap()[0]
            .state,
        VersionState::Tombstoned
    );
    assert!(
        workflows
            .definition(account, first_res.definition.id)
            .unwrap()
            .reservation_owner
            .is_none()
    );

    // Immediate retry with a new RequestId succeeds WITHOUT reopening storage.
    let mut second_req = worker_request(account, worker.id, b"export default {};");
    second_req.request_id = RequestId::generate();
    second_req.idempotency_key = "live-retry-2".to_owned();
    second_req.now_ms = 5;
    let second_res = workflows
        .reserve_definition(
            account,
            "live-retry-flow",
            "OrderWorkflow",
            &second_req.request_id.to_string(),
            4,
        )
        .unwrap();
    second_req.bindings.insert(
        "ORDERS".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::from_uuid(second_res.definition.id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("OrderWorkflow".to_owned()),
                workflow_reservation_fence: Some(second_res.fence),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    let outcome = VersionController::new(
        &storage,
        artifacts,
        Arc::new(WorkflowValidator {
            workflow_error: None,
        }),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![second_res.clone()])
    .create_version(second_req)
    .await
    .unwrap();
    let CreateVersionOutcome::Applied(applied) = outcome else {
        panic!("retry unexpectedly replayed");
    };
    assert_eq!(applied.version.state, VersionState::Ready);
    let definition = workflows
        .definition(account, second_res.definition.id)
        .unwrap();
    assert_eq!(definition.state, ResourceState::Ready);
    assert!(definition.current_version_id.is_some());
}

#[tokio::test]
async fn transient_probe_failure_reclaims_validating_worker_and_workflow_on_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;

    // Simulate a crash mid-validation where validating rows were persisted without cleanup.
    let (worker_id, _, reservation, wf_version) = stage_validating_worker_and_workflow(
        &storage,
        account,
        "transient-reopen",
        "transient-reopen-flow",
        "OrderWorkflow",
        1,
    );
    assert_eq!(wf_version.state, VersionState::Validating);
    assert_eq!(
        WorkerRepository::new(storage.db())
            .list_versions(account, worker_id)
            .unwrap()[0]
            .state,
        VersionState::Validating
    );
    drop(storage);

    let reopened = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let repo = WorkflowRepository::new(reopened.db());
    repo.verify_catalog().unwrap();
    assert!(repo.pending_versions(None, 100).unwrap().is_empty());
    assert_eq!(
        WorkerRepository::new(reopened.db())
            .list_versions(account, worker_id)
            .unwrap()[0]
            .state,
        VersionState::Rejected
    );
    assert_eq!(
        repo.versions(account, reservation.definition.id, 0, 10)
            .unwrap()[0]
            .state,
        VersionState::Tombstoned
    );
    assert!(
        repo.definition(account, reservation.definition.id)
            .unwrap()
            .reservation_owner
            .is_none()
    );
}

#[tokio::test]
async fn failed_do_migration_rolls_back_workflow_publication_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let (worker_id, version_id, reservation, wf_version) = stage_validating_worker_and_workflow(
        &storage,
        account,
        "rollback-owner",
        "rollback-flow",
        "OrderWorkflow",
        1,
    );
    let bad_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("missing-head-tag".to_owned()),
        new_tag: "v2".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    let err = WorkerRepository::new(storage.db())
        .mark_ready_with_publications(
            account,
            version_id,
            worker_id,
            Some(&bad_plan),
            &[wf_version.target.workflow_version_id],
            10,
        )
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::IdempotencyConflict);

    // Zero ready Workflows survive and Worker stays validating until reclaimed on reopen.
    let workflows = WorkflowRepository::new(storage.db());
    assert_eq!(
        WorkerRepository::new(storage.db())
            .list_versions(account, worker_id)
            .unwrap()[0]
            .state,
        VersionState::Validating
    );
    assert_eq!(
        workflows
            .version(account, wf_version.target.workflow_version_id)
            .unwrap()
            .state,
        VersionState::Validating
    );
    assert!(
        workflows
            .definition(account, reservation.definition.id)
            .unwrap()
            .current_version_id
            .is_none()
    );
    drop(storage);

    let reopened = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    WorkflowRepository::new(reopened.db())
        .verify_catalog()
        .unwrap();
    assert_eq!(
        WorkerRepository::new(reopened.db())
            .list_versions(account, worker_id)
            .unwrap()[0]
            .state,
        VersionState::Rejected
    );
    assert_eq!(
        WorkflowRepository::new(reopened.db())
            .version(account, wf_version.target.workflow_version_id)
            .unwrap()
            .state,
        VersionState::Tombstoned
    );
}

#[tokio::test]
async fn abandoned_unconsumed_reservation_is_reclaimed_on_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let workflows = WorkflowRepository::new(storage.db());

    let abandoned = workflows
        .reserve_definition(account, "abandoned-flow", "FirstClass", "req-first", 10)
        .unwrap();
    assert_eq!(
        workflows
            .reserve_definition(account, "abandoned-flow", "SecondClass", "req-second", 11)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNameConflict
    );
    drop(storage);

    let reopened = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let repo = WorkflowRepository::new(reopened.db());
    repo.verify_catalog().unwrap();
    assert_eq!(
        repo.definition(account, abandoned.definition.id)
            .unwrap()
            .state,
        ResourceState::Tombstoned
    );
    let retried = repo
        .reserve_definition(account, "abandoned-flow", "SecondClass", "req-second", 20)
        .unwrap();
    assert!(retried.created_definition);
    assert_eq!(retried.fence, 1);
    assert_eq!(
        retried.definition.reserved_class_name.as_deref(),
        Some("SecondClass")
    );
    repo.verify_catalog().unwrap();
}

struct HookWorkflowValidator<F>(std::sync::Mutex<Option<F>>);

impl<F: FnOnce(&WorkflowTarget) + Send + 'static> RuntimeValidator for HookWorkflowValidator<F> {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<StartupId, PlatformError>> + Send + '_>> {
        Box::pin(async { "018f47a2-3b4c-7def-8abc-0123456789ab".parse() })
    }
    fn current_generation(&self) -> Option<StartupId> {
        "018f47a2-3b4c-7def-8abc-0123456789ab".parse().ok()
    }
    fn validate_durable_object_class(
        &self,
        _candidate: ValidationCandidate,
        _class_name: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn validate_workflow(
        &self,
        target: WorkflowTarget,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        if let Some(hook) = self.0.lock().unwrap().take() {
            hook(&target);
        }
        Box::pin(async { Ok(()) })
    }
}

fn workflow_test_config(root: &std::path::Path) -> DataConfig {
    DataConfig {
        path: root.to_path_buf(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

fn workflow_bound_request(
    account: InstanceId,
    worker_id: WorkerId,
    workflows: WorkflowRepository<'_>,
    flow_name: &str,
    idem_key: &str,
    source: &[u8],
    now_ms: i64,
) -> (CreateVersionRequest, WorkflowDefinitionReservation) {
    let mut req = worker_request(account, worker_id, source);
    req.idempotency_key = idem_key.to_owned();
    req.now_ms = now_ms;
    let res = workflows
        .reserve_definition(
            account,
            flow_name,
            "OrderWorkflow",
            &req.request_id.to_string(),
            now_ms - 1,
        )
        .unwrap();
    req.bindings.insert(
        "ORDERS".to_owned(),
        VersionBindingInput {
            kind: BindingKind::Workflow,
            id: ResourceId::from_uuid(res.definition.id.as_uuid()).unwrap(),
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig {
                workflow_class_name: Some("OrderWorkflow".to_owned()),
                workflow_reservation_fence: Some(res.fence),
                ..CanonicalBindingConfig::default()
            },
        },
    );
    (req, res)
}

#[tokio::test]
async fn concurrent_worker_delete_before_publish_rejects_and_tombstones_workflow() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let cfg = workflow_test_config(&root);
    let storage = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = workflow_test_artifacts(&mock.endpoint).await;
    let workflows = WorkflowRepository::new(storage.db());
    let worker = WorkerRepository::new(storage.db())
        .create_worker(account, "del-race", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let (req, res) = workflow_bound_request(
        account,
        worker.id,
        workflows,
        "del-race-flow",
        "del-race-1",
        b"export default {};",
        2,
    );
    let db_path = root.join("control.sqlite");
    let err = VersionController::new(
        &storage,
        artifacts,
        Arc::new(HookWorkflowValidator(std::sync::Mutex::new(Some(
            move |target: &WorkflowTarget| {
                let db =
                    open_compute_storage::control_db::ControlDb::open(&db_path, 5_000).unwrap();
                WorkerRepository::new(&db)
                    .delete_worker(
                        target.instance_id,
                        target.worker_id,
                        &[target.worker_version_id],
                        RequestId::generate(),
                        5,
                    )
                    .unwrap();
            },
        )))),
        BundleLimits::default(),
    )
    .with_workflow_reservations(vec![res.clone()])
    .create_version(req)
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::WorkerDeleted);

    let wf_versions = workflows
        .versions(account, res.definition.id, 0, 10)
        .unwrap();
    assert_eq!(wf_versions.len(), 1);
    assert_eq!(wf_versions[0].state, VersionState::Tombstoned);
    let def = workflows.definition(account, res.definition.id).unwrap();
    assert!(def.current_version_id.is_none());
    assert!(def.reservation_owner.is_none());
    assert_ne!(
        def.availability,
        open_compute_core::ResourceAvailability::Healthy
    );
    assert_eq!(
        WorkerRepository::new(storage.db())
            .list_versions(account, worker.id)
            .unwrap()[0]
            .state,
        VersionState::Rejected
    );
    assert!(workflows.pending_versions(None, 100).unwrap().is_empty());
    drop(storage);

    let reopened = PlatformStorage::bootstrap(&cfg, &SystemClock).unwrap();
    WorkflowRepository::new(reopened.db())
        .verify_catalog()
        .unwrap();
}

#[tokio::test]
async fn do_migration_resource_referenced_cleans_up_workflow_and_allows_live_retry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = PlatformStorage::bootstrap(&workflow_test_config(&root), &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = workflow_test_artifacts(&mock.endpoint).await;
    let workers = WorkerRepository::new(storage.db());
    let workflows = WorkflowRepository::new(storage.db());
    let do_repo = DurableObjectRepository::new(&storage);
    let owner = workers
        .create_worker(account, "do-wf-owner", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let caller = workers
        .create_worker(account, "do-wf-caller", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;

    // Publish v1 with Counter DO and initial ready Workflow.
    let v1_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    do_repo
        .prepare_worker_migration(account, owner.id, &v1_plan, 2)
        .unwrap();
    let (v1_req, v1_res) = workflow_bound_request(
        account,
        owner.id,
        workflows,
        "do-wf-flow",
        "do-wf-v1",
        b"export default {};",
        3,
    );
    let no_hook = || {
        Arc::new(HookWorkflowValidator::<fn(&WorkflowTarget)>(
            std::sync::Mutex::new(None),
        ))
    };
    let CreateVersionOutcome::Applied(v1_applied) = VersionController::new(
        &storage,
        artifacts.clone(),
        no_hook(),
        BundleLimits::default(),
    )
    .with_durable_object_migration(v1_plan)
    .with_workflow_reservations(vec![v1_res.clone()])
    .create_version(v1_req)
    .await
    .unwrap() else {
        panic!("v1 unexpectedly replayed");
    };
    let ns_resource_id = do_repo
        .list_namespaces(account)
        .unwrap()
        .into_iter()
        .find(|n| n.owner_worker_id == owner.id && n.class_name == "Counter")
        .unwrap()
        .resource
        .id;
    let v1_wf_id = workflows
        .definition(account, v1_res.definition.id)
        .unwrap()
        .current_version_id
        .unwrap();

    // Stage v2 deleting Counter + replacement Workflow; hook binds Counter cross-script mid-flight.
    let delete_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v1".to_owned()),
        new_tag: "v2-delete".to_owned(),
        new_sqlite_classes: Vec::new(),
        renamed_classes: Vec::new(),
        deleted_classes: vec!["Counter".to_owned()],
    };
    do_repo
        .prepare_worker_migration(account, owner.id, &delete_plan, 10)
        .unwrap();
    let (v2_req, v2_res) = workflow_bound_request(
        account,
        owner.id,
        workflows,
        "do-wf-flow",
        "do-wf-v2-fail",
        b"export default { v: 2 };",
        11,
    );
    assert!(!v2_res.created_definition);
    let db_path = root.join("control.sqlite");
    let caller_id = caller.id;
    let err = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(HookWorkflowValidator(std::sync::Mutex::new(Some(
            move |target: &WorkflowTarget| {
                let db =
                    open_compute_storage::control_db::ControlDb::open(&db_path, 5_000).unwrap();
                let cw = WorkerRepository::new(&db);
                let cv = VersionId::generate();
                let binding = NewVersionBinding {
                    id: BindingId::generate(),
                    name: "COUNTER".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: ns_resource_id,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: br#"{"read":true,"write":true}"#.to_vec(),
                    config_json: br#"{}"#.to_vec(),
                    descriptor_sha256: [0x55; 32],
                };
                cw.insert_staging_version(
                    &NewVersion {
                        id: cv,
                        instance_id: target.instance_id,
                        worker_id: caller_id,
                        content_kind: VersionContentKind::Worker,
                        artifact_sha256: Some([0x33; 32]),
                        artifact_size: Some(1),
                        artifact_schema_version: Some(WORKER_BUNDLE_SCHEMA_VERSION),
                        main_module: Some("index.js".to_owned()),
                        worker_code_sha256: [0x44; 32],
                        compatibility_date: "2026-09-08".to_owned(),
                        compatibility_flags: Vec::new(),
                        resource_limits: EffectiveResourceLimits::standard_defaults(),
                        vars: BTreeMap::new(),
                        secrets: BTreeMap::new(),
                        request_id: RequestId::generate(),
                        now_ms: 12,
                    },
                    &open_compute_storage::worker_repository::NewVersionProducts {
                        bindings: &[binding],
                        ..Default::default()
                    },
                    1_000_000,
                )
                .unwrap();
                cw.begin_validation(cv).unwrap();
                cw.mark_ready(cv, 13).unwrap();
            },
        )))),
        BundleLimits::default(),
    )
    .with_durable_object_migration(delete_plan)
    .with_workflow_reservations(vec![v2_res])
    .create_version(v2_req)
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ResourceReferenced);

    let owner_versions = workers.list_versions(account, owner.id).unwrap();
    let failed_v2 = owner_versions
        .iter()
        .find(|v| v.id != v1_applied.version.id)
        .unwrap();
    assert_eq!(failed_v2.state, VersionState::Rejected);
    assert_eq!(
        failed_v2.rejection_code.as_deref(),
        Some("RESOURCE_REFERENCED")
    );
    let def_after = workflows.definition(account, v1_res.definition.id).unwrap();
    assert_eq!(def_after.state, ResourceState::Ready);
    assert_eq!(def_after.current_version_id, Some(v1_wf_id));
    assert!(def_after.reservation_owner.is_none());
    let wf_versions = workflows
        .versions(account, v1_res.definition.id, 0, 10)
        .unwrap();
    assert_eq!(wf_versions.len(), 2);
    assert!(
        wf_versions.iter().any(
            |v| v.target.workflow_version_id != v1_wf_id && v.state == VersionState::Tombstoned
        )
    );
    assert!(workflows.pending_versions(None, 100).unwrap().is_empty());

    // Immediate live retry with corrected migration and new RequestId succeeds without reopen.
    let retry_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v1".to_owned()),
        new_tag: "v2-keep".to_owned(),
        new_sqlite_classes: vec!["Helper".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    do_repo
        .prepare_worker_migration(account, owner.id, &retry_plan, 20)
        .unwrap();
    let (v3_req, v3_res) = workflow_bound_request(
        account,
        owner.id,
        workflows,
        "do-wf-flow",
        "do-wf-v2-retry",
        b"export default { v: 3 };",
        21,
    );
    let CreateVersionOutcome::Applied(v3_applied) =
        VersionController::new(&storage, artifacts, no_hook(), BundleLimits::default())
            .with_durable_object_migration(retry_plan)
            .with_workflow_reservations(vec![v3_res])
            .create_version(v3_req)
            .await
            .unwrap()
    else {
        panic!("retry unexpectedly replayed");
    };
    assert_eq!(v3_applied.version.state, VersionState::Ready);
    let final_def = workflows.definition(account, v1_res.definition.id).unwrap();
    assert_eq!(final_def.state, ResourceState::Ready);
    assert_ne!(final_def.current_version_id, Some(v1_wf_id));
    assert!(final_def.current_version_id.is_some());
    workflows.verify_catalog().unwrap();
}
