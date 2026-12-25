use super::*;
use crate::python_artifact::{
    PreparedPythonIdentity, PythonPreparedStatus, PythonRuntimePin, publish_prepared_python,
};
use open_compute_core::{CompatibilityFeatureV1, RuntimeCompatibilityV1, SecretBytes};
use open_compute_storage::worker_repository::{
    DeploymentSource, LOADER_SCHEMA_VERSION, VersionSnapshot,
};

fn test_compatibility_catalog(
    binary_maximum_date: &str,
    experimental_enabled: bool,
) -> RuntimeCompatibilityV1 {
    RuntimeCompatibilityV1 {
        validation: "workerd_code_version".to_owned(),
        binary_maximum_date: binary_maximum_date.to_owned(),
        future_dates_allowed: false,
        experimental_enabled,
        features: vec![
            CompatibilityFeatureV1 {
                field: "nodejsCompat".to_owned(),
                enable_flag: Some("nodejs_compat".to_owned()),
                disable_flag: Some("no_nodejs_compat".to_owned()),
                default_on_date: None,
                enabled_for_all_dates: false,
                experimental: false,
                python_snapshot_release: false,
                implied_by: Vec::new(),
            },
            CompatibilityFeatureV1 {
                field: "experimentalFeature".to_owned(),
                enable_flag: Some("experimental_flag".to_owned()),
                disable_flag: None,
                default_on_date: None,
                enabled_for_all_dates: false,
                experimental: true,
                python_snapshot_release: false,
                implied_by: Vec::new(),
            },
        ],
        catalog_sha256: "a".repeat(64),
    }
}

fn rewrite_version_loader_and_digest(
    db_path: &std::path::Path,
    version_id: VersionId,
    loader_schema_version: u32,
    worker_code_sha256: [u8; 32],
) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch("DROP TRIGGER version_immutable_guard;")
        .unwrap();
    conn.execute(
        "UPDATE worker_versions
         SET loader_schema_version = ?2, worker_code_sha256 = ?3
         WHERE id = ?1",
        rusqlite::params![
            version_id.to_string(),
            i64::from(loader_schema_version),
            worker_code_sha256.as_slice()
        ],
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER version_immutable_guard
         BEFORE UPDATE OF content_kind, artifact_sha256, artifact_size,
           artifact_schema_version, main_module, worker_code_sha256,
           loader_schema_version, compatibility_date, compatibility_flags_json
         ON worker_versions
         WHEN OLD.state != 'staging'
         BEGIN
           SELECT RAISE(ABORT, 'immutable version');
         END;",
    )
    .unwrap();
}

fn build_descriptor_for_snapshot(
    snapshot: &VersionSnapshot,
    bundle: &CanonicalBundle,
) -> WorkerCodeDescriptor {
    let vars = snapshot
        .vars
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::from_slice(v).unwrap()))
        .collect();
    let secrets = snapshot
        .secrets
        .values()
        .map(|secret| SecretDescriptor {
            name: secret.name.clone(),
            revision_id: secret.revision_id.clone(),
            ciphertext_sha256: ciphertext_sha256(
                &secret.envelope.nonce,
                &secret.envelope.ciphertext,
            ),
        })
        .collect();
    WorkerCodeDescriptor::new(
        snapshot.instance_id,
        snapshot.worker.id,
        snapshot.version.id,
        snapshot.version.created_at_ms,
        snapshot.version.compatibility_date.clone(),
        snapshot.version.compatibility_flags.clone(),
        snapshot.version.resource_limits,
        Some((bundle.sha256(), bundle.manifest())),
        None,
        vars,
        secrets,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        CachePolicyDescriptorV1::default(),
        Vec::new(),
    )
    .unwrap()
}

#[tokio::test]
async fn platform_build_input_change_does_not_invalidate_deployed_worker() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let repo = WorkerRepository::new(storage.db());
    let worker = repo
        .create_worker(account, "decoupled-app", RequestId::generate(), 1, 100)
        .unwrap()
        .0;

    let controller = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    );
    let mut req = version_request(account, worker.id, "deploy-v1", "top-secret-token");
    req.runtime_features.compatibility_flags = vec!["nodejs_compat".to_owned()];
    let created = match controller.create_version(req).await.unwrap() {
        CreateVersionOutcome::Applied(result) => result,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    let original_version_id = created.version.id;
    let original_digest = created.version.worker_code_sha256;
    let original_deployments = repo.list_deployments(account, worker.id).unwrap().len();
    assert_eq!(original_deployments, 1);

    // Simulate a platform upgrade where ONLY bun.lock / manifest.json build inputs changed.
    let manifest_before =
        br#"{"schemaVersion":1,"inputs":{"bun.lock":"1111"},"sources":{"a.js":"aaaa"}}"#;
    let manifest_after =
        br#"{"schemaVersion":1,"inputs":{"bun.lock":"2222"},"sources":{"a.js":"aaaa"}}"#;
    assert_ne!(
        system_worker_manifest_sha256(manifest_before),
        system_worker_manifest_sha256(manifest_after)
    );

    // Restart storage and reload the existing Worker with zero conversion and zero redeploy.
    drop(storage);
    let reloaded =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let pin = python_runtime_pin();
    let catalog = test_compatibility_catalog("2026-12-01", false);
    let plan = verify_and_plan_db_version_conversion(
        reloaded.db(),
        &artifacts,
        Some(reloaded.crypto()),
        BundleLimits::default(),
        &pin,
        Some(&catalog),
        account,
        worker.id,
        original_version_id,
        &[],
    )
    .await
    .unwrap();
    assert!(!plan.needs_metadata_conversion);
    assert_eq!(plan.original_worker_code_sha256, original_digest);
    assert_eq!(plan.target_worker_code_sha256, original_digest);
    assert_eq!(plan.python_prepared, PythonPreparedStatus::NotPython);

    let source = RuntimeSource::new(
        reloaded.clone(),
        artifacts.clone(),
        BundleLimits::default(),
        pin,
    )
    .unwrap();
    let key = loader_key(account, worker.id, original_version_id);
    let snapshot = source
        .resolve(&key, &hex::encode(original_digest), RuntimeScope::Runtime)
        .await
        .unwrap();
    assert_eq!(snapshot.worker_code_sha256, hex::encode(original_digest));
    assert_eq!(
        snapshot.secrets.get("API_TOKEN").unwrap().expose(),
        "top-secret-token"
    );
    assert_eq!(
        WorkerRepository::new(reloaded.db())
            .list_deployments(account, worker.id)
            .unwrap()
            .len(),
        original_deployments
    );
}

#[tokio::test]
async fn real_loader_format_change_requires_verified_conversion_and_rejects_unconverted_load() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let repo = WorkerRepository::new(storage.db());
    let worker = repo
        .create_worker(account, "legacy-upgrade", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let controller = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    );
    let created = match controller
        .create_version(version_request(account, worker.id, "legacy-v1", "s3cr3t"))
        .await
        .unwrap()
    {
        CreateVersionOutcome::Applied(result) => result,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    let version_id = created.version.id;
    let decoupled_digest = created.version.worker_code_sha256;

    // Fetch canonical bundle and snapshot to synthesize exact legacy v1, v2, and v3 records.
    let raw_snapshot = repo
        .version_snapshot(account, worker.id, version_id, false)
        .unwrap();
    let artifact_ref = ArtifactRef::new(
        1,
        &hex::encode(raw_snapshot.version.artifact_sha256.unwrap()),
        raw_snapshot.version.artifact_size.unwrap(),
    )
    .unwrap();
    let bundle_bytes = artifacts.open(&artifact_ref).await.unwrap().to_vec();
    let bundle = CanonicalBundle::parse(bundle_bytes, BundleLimits::default()).unwrap();
    let descriptor = build_descriptor_for_snapshot(&raw_snapshot, &bundle);
    assert_eq!(descriptor.sha256().unwrap(), decoupled_digest);

    let pin = python_runtime_pin();
    let catalog = test_compatibility_catalog("2026-12-01", false);

    // 1. Legacy v1 (v0.2.2 pre-containers) verified through snapshot-only entrypoint without PlatformStorage.
    let v1_manifest = br#"{"schemaVersion":1,"inputs":{"bun.lock":"v022"},"sources":{}}"#;
    let v1_source = LegacyDescriptorSource::from_manifest_bytes(
        LegacyLoaderFormat::V1PreContainers,
        v1_manifest,
    );
    let v1_digest = descriptor.legacy_sha256(&v1_source).unwrap();
    let mut v1_snapshot = raw_snapshot.clone();
    v1_snapshot.version.loader_schema_version = 1;
    v1_snapshot.version.worker_code_sha256 = v1_digest;
    let v1_plan = verify_and_plan_snapshot_conversion(VersionConversionInput {
        snapshot: &v1_snapshot,
        artifact_bindings: &[],
        container_declarations: &[],
        cron_config: None,
        artifacts: &artifacts,
        crypto: Some(storage.crypto()),
        limits: BundleLimits::default(),
        python_runtime_pin: &pin,
        compatibility: Some(&catalog),
        legacy_sources: std::slice::from_ref(&v1_source),
    })
    .await
    .unwrap();
    assert!(v1_plan.needs_metadata_conversion);
    assert_eq!(v1_plan.original_loader_schema_version, 1);
    assert_eq!(v1_plan.original_worker_code_sha256, v1_digest);
    assert_eq!(v1_plan.target_worker_code_sha256, decoupled_digest);

    // 2. Legacy v2 (v0.4.0) stored in DB -> direct RuntimeSource::resolve rejects before switchover!
    let v2_manifest = br#"{"schemaVersion":1,"inputs":{"bun.lock":"v040"},"sources":{}}"#;
    let v2_source =
        LegacyDescriptorSource::from_manifest_bytes(LegacyLoaderFormat::V2Containers, v2_manifest);
    let v2_digest = descriptor.legacy_sha256(&v2_source).unwrap();
    let db_path = data.join("control.sqlite");
    rewrite_version_loader_and_digest(&db_path, version_id, 2, v2_digest);

    let source = RuntimeSource::new(
        storage.clone(),
        artifacts.clone(),
        BundleLimits::default(),
        pin.clone(),
    )
    .unwrap();
    let key = loader_key(account, worker.id, version_id);
    assert_eq!(
        source
            .resolve(&key, &hex::encode(v2_digest), RuntimeScope::Runtime)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::CompatibilityUnsupported
    );

    // 3. Offline conversion NEVER skips source digest comparison: wrong/empty legacy source fails!
    let wrong_source =
        LegacyDescriptorSource::new(LegacyLoaderFormat::V2Containers, "00".repeat(32)).unwrap();
    let mismatch = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &pin,
        Some(&catalog),
        account,
        worker.id,
        version_id,
        &[wrong_source],
    )
    .await
    .unwrap_err();
    assert!(matches!(
        mismatch,
        LegacyConversionError::LegacyDescriptorMismatch {
            loader_schema_version: 2
        }
    ));

    // 4. Authentic legacy v2 source verifies & yields decoupled target digest while preserving original digest.
    let v2_plan = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &pin,
        Some(&catalog),
        account,
        worker.id,
        version_id,
        &[v2_source],
    )
    .await
    .unwrap();
    assert!(v2_plan.needs_metadata_conversion);
    assert_eq!(v2_plan.original_loader_schema_version, 2);
    assert_eq!(v2_plan.original_worker_code_sha256, v2_digest);
    assert_eq!(
        v2_plan.target_loader_schema_version,
        u32::try_from(LOADER_SCHEMA_VERSION).unwrap()
    );
    assert_eq!(v2_plan.target_worker_code_sha256, decoupled_digest);

    // 5. Unknown future loader schema (99) is explicitly rejected before switchover.
    rewrite_version_loader_and_digest(&db_path, version_id, 99, decoupled_digest);
    assert_eq!(
        source
            .resolve(&key, &hex::encode(decoupled_digest), RuntimeScope::Runtime)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::CompatibilityUnsupported
    );
    let unsupported = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &pin,
        Some(&catalog),
        account,
        worker.id,
        version_id,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(
        unsupported,
        LegacyConversionError::UnsupportedLoaderSchema {
            loader_schema_version: 99
        }
    ));

    // 6. Apply verified one-shot metadata conversion -> RuntimeSource resolves cleanly with zero new deployments.
    rewrite_version_loader_and_digest(
        &db_path,
        version_id,
        v2_plan.target_loader_schema_version,
        v2_plan.target_worker_code_sha256,
    );
    let resolved = source
        .resolve(
            &key,
            &hex::encode(v2_plan.target_worker_code_sha256),
            RuntimeScope::Runtime,
        )
        .await
        .unwrap();
    assert_eq!(
        resolved.worker_code_sha256,
        hex::encode(v2_plan.target_worker_code_sha256)
    );
    assert_eq!(
        resolved.secrets.get("API_TOKEN").unwrap().expose(),
        "s3cr3t"
    );
    assert_eq!(repo.list_deployments(account, worker.id).unwrap().len(), 1);

    // 7. Runtime compatibility catalog rejects unsupported compatibility date or experimental flag.
    let older_catalog = test_compatibility_catalog("2026-01-01", false);
    let incompatible = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &pin,
        Some(&older_catalog),
        account,
        worker.id,
        version_id,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(
        incompatible,
        LegacyConversionError::RuntimeIncompatible(_)
    ));
    assert_eq!(incompatible.code(), ErrorCode::CompatibilityUnsupported);
}

#[tokio::test]
async fn corrupted_bundle_and_wrong_key_are_explicitly_reported() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let repo = WorkerRepository::new(storage.db());
    let worker = repo
        .create_worker(account, "corrupt-bundle", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let controller = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    );
    let created = match controller
        .create_version(version_request(account, worker.id, "corrupt-v1", "secret"))
        .await
        .unwrap()
    {
        CreateVersionOutcome::Applied(result) => result,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    let pin = python_runtime_pin();

    // Wrong master key fails explicitly with SecretKeyMismatch before cutover.
    let wrong_key = SecretBytes::new(vec![9u8; 32]);
    let wrong_crypto = open_compute_storage::crypto::SecretCrypto::new(
        &wrong_key,
        &hex::encode(sha2::Sha256::digest(wrong_key.expose())),
    )
    .unwrap();
    let key_error = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(&wrong_crypto),
        BundleLimits::default(),
        &pin,
        None,
        account,
        worker.id,
        created.version.id,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(
        key_error,
        LegacyConversionError::SecretKeyMismatch(_)
    ));

    // Corrupting the stored bundle in ArtifactStore fails explicitly as ArtifactCorrupt / ArtifactIntegrityError.
    let artifact_ref = ArtifactRef::new(
        1,
        &hex::encode(created.version.artifact_sha256.unwrap()),
        created.version.artifact_size.unwrap(),
    )
    .unwrap();
    mock.corrupt_body(&artifact_ref.physical_key("system/"));

    let source = RuntimeSource::new(
        storage.clone(),
        artifacts.clone(),
        BundleLimits::default(),
        pin.clone(),
    )
    .unwrap();
    let key = loader_key(account, worker.id, created.version.id);
    assert_eq!(
        source
            .resolve(
                &key,
                &hex::encode(created.version.worker_code_sha256),
                RuntimeScope::Runtime,
            )
            .await
            .unwrap_err()
            .code(),
        ErrorCode::ArtifactIntegrityError
    );

    let corrupt_err = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &pin,
        None,
        account,
        worker.id,
        created.version.id,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(
        corrupt_err,
        LegacyConversionError::ArtifactCorrupt(_)
    ));
    assert_eq!(corrupt_err.code(), ErrorCode::ArtifactIntegrityError);
}

#[tokio::test]
async fn inactive_retained_versions_verify_restart_and_rollback_without_new_deployments() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let repo = WorkerRepository::new(storage.db());
    let worker = repo
        .create_worker(account, "inactive-retained", RequestId::generate(), 1, 100)
        .unwrap()
        .0;
    let controller = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    );

    // Worker 1: create v1 (inactive after v2) and v2 (active), plus an unpromoted v3 (inactive).
    let v1 = match controller
        .create_version(version_request(account, worker.id, "v1", "secret-v1"))
        .await
        .unwrap()
    {
        CreateVersionOutcome::Applied(result) => result.version,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    let mut v2_req = version_request(account, worker.id, "v2", "secret-v2");
    v2_req.now_ms = 20_000;
    let v2 = match controller.create_version(v2_req).await.unwrap() {
        CreateVersionOutcome::Applied(result) => result.version,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    let mut v3_req = version_request(account, worker.id, "v3-unpromoted", "secret-v3");
    v3_req.deployment_source = None;
    v3_req.now_ms = 30_000;
    let v3 = match controller.create_version(v3_req).await.unwrap() {
        CreateVersionOutcome::Applied(result) => result.version,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };

    // Worker 2: ONLY an inactive/unpromoted Ready version (active_deployment_id is None).
    let inactive_only_worker = repo
        .create_worker(account, "inactive-only", RequestId::generate(), 2, 100)
        .unwrap()
        .0;
    let mut inactive_req =
        version_request(account, inactive_only_worker.id, "inactive-only-v1", "sec");
    inactive_req.deployment_source = None;
    let inactive_only_v1 = match controller.create_version(inactive_req).await.unwrap() {
        CreateVersionOutcome::Applied(result) => result.version,
        CreateVersionOutcome::Replay(_) => panic!("unexpected replay"),
    };
    assert_eq!(
        repo.get_worker(account, inactive_only_worker.id)
            .unwrap()
            .active_deployment_id,
        None
    );

    let deployments_before = repo.list_deployments(account, worker.id).unwrap();
    assert_eq!(deployments_before.len(), 2);
    assert_eq!(
        repo.list_deployments(account, inactive_only_worker.id)
            .unwrap()
            .len(),
        0
    );

    // Verify all retained versions (including inactive-only) after storage restart.
    drop(storage);
    let restarted =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let pin = python_runtime_pin();
    for (target_worker, version) in [
        (worker.id, &v1),
        (worker.id, &v2),
        (worker.id, &v3),
        (inactive_only_worker.id, &inactive_only_v1),
    ] {
        let plan = verify_and_plan_db_version_conversion(
            restarted.db(),
            &artifacts,
            Some(restarted.crypto()),
            BundleLimits::default(),
            &pin,
            None,
            account,
            target_worker,
            version.id,
            &[],
        )
        .await
        .unwrap();
        assert!(!plan.needs_metadata_conversion);
        assert_eq!(plan.version_id, version.id);
        assert_eq!(plan.target_worker_code_sha256, version.worker_code_sha256);
    }

    // Zero new deployments were created by verification or restart.
    let restarted_repo = WorkerRepository::new(restarted.db());
    assert_eq!(
        restarted_repo
            .list_deployments(account, worker.id)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        restarted_repo
            .list_deployments(account, inactive_only_worker.id)
            .unwrap()
            .len(),
        0
    );

    // Explicit rollback to v1 preserves v1's exact version_id and loads original secret after restart.
    let controller = VersionController::new(
        &restarted,
        artifacts.clone(),
        Arc::new(AcceptAllValidator),
        BundleLimits::default(),
    );
    let rollback = controller
        .promote(
            account,
            worker.id,
            v1.id,
            DeploymentSource::Rollback,
            &BTreeMap::new(),
            None,
            RequestId::generate(),
            40_000,
        )
        .await
        .unwrap();
    assert_eq!(rollback.version_id, v1.id);

    let source = RuntimeSource::new(
        restarted.clone(),
        artifacts.clone(),
        BundleLimits::default(),
        pin,
    )
    .unwrap();
    let rolled_back_snapshot = source
        .resolve(
            &loader_key(account, worker.id, v1.id),
            &hex::encode(v1.worker_code_sha256),
            RuntimeScope::Runtime,
        )
        .await
        .unwrap();
    assert_eq!(
        rolled_back_snapshot
            .secrets
            .get("API_TOKEN")
            .unwrap()
            .expose(),
        "secret-v1"
    );
}

#[tokio::test]
async fn python_prepared_artifact_invalidation_distinguishes_current_stale_and_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let storage =
        Arc::new(PlatformStorage::bootstrap(&storage_config(&data), &SystemClock).unwrap());
    let account = storage.identity().instance_id;
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let repo = WorkerRepository::new(storage.db());
    let worker = repo
        .create_worker(account, "py-upgrade", RequestId::generate(), 1, 100)
        .unwrap()
        .0;

    let bundle = CanonicalBundle::build(
        "main.py",
        vec![ModuleInput {
            name: "main.py".to_owned(),
            module_type: ModuleType::Python,
            bytes: b"from workers import Response\ndef on_fetch(request): return Response('ok')\n"
                .to_vec(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    let version_id = VersionId::generate();
    let descriptor = WorkerCodeDescriptor::new(
        account,
        worker.id,
        version_id,
        100,
        "2026-09-08".to_owned(),
        Vec::new(),
        open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(),
        Some((bundle.sha256(), bundle.manifest())),
        None,
        BTreeMap::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        CachePolicyDescriptorV1::default(),
        Vec::new(),
    )
    .unwrap();
    let digest = descriptor.sha256().unwrap();
    let bundle_size = bundle.bytes().len() as u64;
    artifacts
        .put_verified(
            futures::stream::once(async {
                Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(bundle.bytes().to_vec()))
            }),
            &hex::encode(bundle.sha256()),
            bundle_size,
        )
        .await
        .unwrap();
    let cron_descriptor = serde_json::json!({
        "capabilityVersion": 1,
        "declarations": [],
    });
    let cron = open_compute_storage::cron::NewCronConfig {
        capability_version: 1,
        descriptor_sha256: sha2::Sha256::digest(serde_json::to_vec(&cron_descriptor).unwrap())
            .into(),
        declarations: Vec::new(),
    };
    repo.insert_staging_version(
        &open_compute_storage::worker_repository::NewVersion {
            id: version_id,
            instance_id: account,
            worker_id: worker.id,
            content_kind: open_compute_storage::worker_repository::VersionContentKind::Worker,
            artifact_sha256: Some(bundle.sha256()),
            artifact_size: Some(bundle_size),
            artifact_schema_version: Some(bundle::WORKER_BUNDLE_SCHEMA_VERSION),
            main_module: Some("main.py".to_owned()),
            worker_code_sha256: digest,
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: Vec::new(),
            resource_limits:
                open_compute_storage::worker_repository::EffectiveResourceLimits::standard_defaults(
                ),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: RequestId::generate(),
            now_ms: 100,
        },
        &open_compute_storage::worker_repository::NewVersionProducts {
            cron: Some(&cron),
            ..Default::default()
        },
        100,
    )
    .unwrap();
    repo.begin_validation(version_id).unwrap();

    let original_pin = python_runtime_pin();
    let modules = vec![RuntimeModule {
        name: "main.py".to_owned(),
        module_type: ModuleType::Python,
        bytes: b"from workers import Response\ndef on_fetch(request): return Response('ok')\n"
            .to_vec(),
    }];
    let identity = PreparedPythonIdentity::from_verified_parts(
        account,
        worker.id,
        version_id,
        digest,
        "main.py",
        original_pin.clone(),
        &modules,
    )
    .unwrap();
    let published = publish_prepared_python(
        &storage,
        &artifacts,
        &identity,
        &SecretBytes::new(b"0123456789abcdef-native-py-snapshot".to_vec()),
        101,
        |commit| commit(),
    )
    .await
    .unwrap();
    repo.mark_ready(version_id, 102).unwrap();

    // 1. Same runtime pin -> Current (and verifies ciphertext opens cleanly).
    let current = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &original_pin,
        None,
        account,
        worker.id,
        version_id,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        current.python_prepared,
        PythonPreparedStatus::Current {
            prepared_identity_sha256: published.prepared_identity_sha256,
        }
    );

    // 2. Real runtime dependency change (workerd binary changed) -> NeedsOfflineRebuild (not corrupt!).
    let upgraded_pin = PythonRuntimePin {
        workerd_binary_sha256: "e".repeat(64),
        ..original_pin.clone()
    };
    let stale = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &upgraded_pin,
        None,
        account,
        worker.id,
        version_id,
        &[],
    )
    .await
    .unwrap();
    match stale.python_prepared {
        PythonPreparedStatus::NeedsOfflineRebuild {
            stored_pin,
            expected_identity,
        } => {
            assert_eq!(stored_pin.as_deref(), Some(&original_pin));
            assert_eq!(expected_identity.runtime.pin, upgraded_pin);
            assert_eq!(expected_identity.worker_code_sha256, hex::encode(digest));
        }
        other => panic!("expected NeedsOfflineRebuild, got {other:?}"),
    }

    // 3. Corrupted stored Python snapshot ciphertext -> ArtifactCorrupt when checked under current pin.
    let py_ref = ArtifactRef::new(
        1,
        &hex::encode(published.artifact_sha256),
        published.artifact_size,
    )
    .unwrap();
    mock.corrupt_body(&py_ref.physical_key("system/"));
    let corrupt = verify_and_plan_db_version_conversion(
        storage.db(),
        &artifacts,
        Some(storage.crypto()),
        BundleLimits::default(),
        &original_pin,
        None,
        account,
        worker.id,
        version_id,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(corrupt, LegacyConversionError::ArtifactCorrupt(_)));
}
