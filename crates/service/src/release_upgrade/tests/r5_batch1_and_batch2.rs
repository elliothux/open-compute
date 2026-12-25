//! Service-level tests for R5 Batch 1 (full-scope preflight across stopped/--no-restart/dry-run)
//! and Batch 2 (4-step plan/prepare/switch/recover, quiesced drift re-copy, crash recovery,
//! and post-write silent rollback refusal).

use super::*;
use crate::release_upgrade::state::{
    UpgradeOperationPhase, read_operation_record, write_operation_record,
};
use crate::release_upgrade::workflow::{
    PrepareOptions, run_upgrade_plan, run_upgrade_prepare, run_upgrade_recover, run_upgrade_switch,
};
use std::collections::HashMap;

#[cfg(unix)]
fn fake_binary_fail_only_for_config(version: &str, rejected_config: &Path) -> Vec<u8> {
    let rejected = rejected_config.to_string_lossy();
    format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ocd {version}'; exit 0; fi\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"{rejected}\" ]; then exit 1; fi\ndone\necho UPGRADE_PREFLIGHT_OK\nexit 0\n"
    )
    .into_bytes()
}

#[cfg(unix)]
#[tokio::test]
async fn upgrade_checks_all_registered_instances_when_daemon_stopped_no_restart_and_dry_run() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, original_binary) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt_path).unwrap();

    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let root_a = temp.path().join("inst-a");
    let root_b = temp.path().join("inst-b");
    fs::create_dir(&root_a).unwrap();
    fs::create_dir(&root_b).unwrap();
    let config_a = write_loadable_config(&root_a);
    let config_b = write_loadable_config(&root_b);
    let canon_a = canonical_path(&config_a);
    let canon_b = canonical_path(&config_b);
    registry
        .register(&canon_a, ServiceScope::User, SystemTime::now())
        .unwrap();
    registry
        .register(&canon_b, ServiceScope::User, SystemTime::now())
        .unwrap();
    let original_manifest =
        fs::read(registry.root_for(ServiceScope::User).join("ocd.toml")).unwrap();

    let target_version = env!("CARGO_PKG_VERSION");
    let staged_bytes = fake_binary_fail_only_for_config(target_version, &canon_b);
    let http = FixtureReleaseHttp::default();
    fixture_release(
        &http,
        "https://fixture.test/download",
        "https://fixture.test/api",
        target_version,
        host_target(),
        &staged_bytes,
    );

    // 1. Daemon stopped + normal upgrade -> MUST still preflight both instances and reject.
    // 2. Daemon stopped + --no-restart -> MUST still preflight both instances and reject.
    // 3. Daemon stopped + --dry-run -> MUST still preflight both instances and reject.
    for (dry_run, no_restart) in [(false, false), (false, true), (true, false)] {
        let manager = FakeServiceManager::default();
        manager
            .install(ServiceScope::User, None, &binary_path)
            .unwrap();
        let options = base_options(
            &temp,
            &binary_path,
            receipt_path.clone(),
            Some(target_version),
            dry_run,
            no_restart,
            "0.1.0",
        );
        let mut out = Vec::new();
        let err = run_upgrade(&options, &http, &registry, &manager, &mut out)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::MigrationFailed);
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("UPGRADE_PREFLIGHT_FAILED"));
        assert!(output.contains(&canon_b.to_string_lossy().into_owned()));
        assert_eq!(fs::read(&binary_path).unwrap(), original_binary);
        assert_eq!(fs::read(&receipt_path).unwrap(), original_receipt);
        assert_eq!(
            fs::read(registry.root_for(ServiceScope::User).join("ocd.toml")).unwrap(),
            original_manifest
        );
        // No leaked staging binary left behind after refusal.
        let leftover: Vec<_> = fs::read_dir(&options.staging_dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".ocd-upgrade-")
            })
            .collect();
        assert!(leftover.is_empty(), "staged binary leaked on refusal");
    }
}

#[tokio::test]
async fn four_step_upgrade_plan_prepare_switch_preserves_data_and_blocks_post_write_rollback() {
    let temp = TempDir::new().unwrap();
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let inst_dir = temp.path().join("inst");
    fs::create_dir(&inst_dir).unwrap();
    let config_path = write_loadable_config(&inst_dir);
    let canon_config = canonical_path(&config_path);
    let record = registry
        .register(&canon_config, ServiceScope::User, SystemTime::now())
        .unwrap();

    // Step 1: Read-only plan (JSON & text) succeeds without touching data.
    let mut plan_out = Vec::new();
    let plan = run_upgrade_plan(
        None,
        temp.path(),
        &registry,
        ServiceScope::User,
        true,
        &mut plan_out,
    )
    .await
    .unwrap();
    assert_eq!(plan.instances.len(), 1);
    assert!(plan.is_in_place_compatible());
    assert!(serde_json::from_slice::<serde_json::Value>(&plan_out).is_ok());

    // Step 2: Prepare in isolated staging directory produces verified operation_id.
    let manager = FakeServiceManager::default();
    let staging_parent = canonical_path(temp.path()).join("custom-staging");
    let mut prepare_out = Vec::new();
    let op = run_upgrade_prepare(
        &PrepareOptions {
            config_path: None,
            startup_cwd: temp.path().to_path_buf(),
            staging_dir: Some(staging_parent.clone()),
            json: false,
            conversion_overrides: HashMap::new(),
        },
        &registry,
        ServiceScope::User,
        &manager,
        &mut prepare_out,
    )
    .await
    .unwrap();
    assert_eq!(op.phase, UpgradeOperationPhase::Prepared);
    assert_eq!(op.instances.len(), 1);
    assert_eq!(op.instances[0].instance_id, record.instance_id);
    assert!(
        String::from_utf8(prepare_out)
            .unwrap()
            .contains("UPGRADE_PREPARE_OK")
    );
    assert!(op.instances[0].staged_data_dir.is_dir());

    // Invalid or unknown operation_id is strictly rejected (never falls back to default instance).
    assert_eq!(
        run_upgrade_switch(
            "not-a-uuid",
            &registry,
            ServiceScope::User,
            &manager,
            &HashMap::new(),
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
    assert_eq!(
        run_upgrade_recover(
            &Uuid::now_v7().hyphenated().to_string(),
            &registry,
            ServiceScope::User,
            &manager,
            false,
            &mut Vec::new(),
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );

    // Simulate online write occurring between `prepare` and `switch`: create a Worker in live root.
    let post_prepare_worker_id = {
        let loaded =
            crate::config_load::load_platform_config_from(&canon_config, temp.path()).unwrap();
        let storage = open_compute_storage::PlatformStorage::bootstrap(
            &loaded.config.data,
            &open_compute_core::SystemClock,
        )
        .unwrap();
        let repo = open_compute_storage::worker_repository::WorkerRepository::new(storage.db());
        let (worker, _) = repo
            .create_worker(
                storage.identity().instance_id,
                "post-prepare-worker",
                open_compute_core::RequestId::generate(),
                1,
                500,
            )
            .unwrap();
        worker.id
    };

    // Step 3: Switch detects drift under quiesced lock, performs final consistent copy,
    // swaps directories, retains old root, and keeps stopped daemon stopped.
    let mut switch_out = Vec::new();
    let switched = run_upgrade_switch(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        &HashMap::new(),
        false,
        &mut switch_out,
    )
    .await
    .unwrap();
    assert_eq!(switched.phase, UpgradeOperationPhase::Completed);
    assert!(switched.instances[0].switched);
    assert!(switched.instances[0].retained_old_data_dir.is_dir());
    assert!(
        manager.started().is_empty(),
        "stopped daemon must stay stopped"
    );

    // Verify the live switched root preserved the post-prepare Worker write.
    let loaded = crate::config_load::load_platform_config_from(&canon_config, temp.path()).unwrap();
    let reopened = open_compute_storage::PlatformStorage::bootstrap(
        &loaded.config.data,
        &open_compute_core::SystemClock,
    )
    .unwrap();
    let repo = open_compute_storage::worker_repository::WorkerRepository::new(reopened.db());
    let live_worker = repo
        .get_worker(reopened.identity().instance_id, post_prepare_worker_id)
        .unwrap();
    assert_eq!(live_worker.name, "post-prepare-worker");
    drop(reopened);

    // Step 4: Attempting `recover` AFTER Completed (target opened writes) MUST refuse silent rollback.
    let mut recover_out = Vec::new();
    let err = run_upgrade_recover(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        false,
        &mut recover_out,
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::ReleaseUnsupported);
    assert!(
        String::from_utf8(recover_out)
            .unwrap()
            .contains("UPGRADE_RECOVERY_FROZEN")
    );
}

#[tokio::test]
async fn mid_cutover_crash_recovery_restores_original_roots_idempotently() {
    let temp = TempDir::new().unwrap();
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let inst_dir = temp.path().join("inst");
    fs::create_dir(&inst_dir).unwrap();
    let config_path = write_loadable_config(&inst_dir);
    let canon_config = canonical_path(&config_path);
    registry
        .register(&canon_config, ServiceScope::User, SystemTime::now())
        .unwrap();

    let manager = FakeServiceManager::with_daemon(registry.root_for(ServiceScope::User));
    let dummy_bin = temp.path().join(binary_name());
    write_executable_file(&dummy_bin, &fake_binary("0.1.0"));
    manager
        .install(ServiceScope::User, None, &dummy_bin)
        .unwrap();
    manager.start(ServiceScope::User).unwrap();

    let op = run_upgrade_prepare(
        &PrepareOptions {
            config_path: None,
            startup_cwd: temp.path().to_path_buf(),
            staging_dir: None,
            json: false,
            conversion_overrides: HashMap::new(),
        },
        &registry,
        ServiceScope::User,
        &manager,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(op.daemon_was_active);

    // Simulate a process crash mid-cutover (Switching phase, after moving source -> retained and staged -> source,
    // while daemon was stopped during quiescing).
    manager.stop(ServiceScope::User).unwrap();
    let inst = &op.instances[0];
    let marker_file = inst
        .source_data_dir
        .join("operations")
        .join("source-marker.txt");
    fs::create_dir_all(marker_file.parent().unwrap()).unwrap();
    fs::write(&marker_file, b"original-source-marker").unwrap();

    fs::rename(&inst.source_data_dir, &inst.retained_old_data_dir).unwrap();
    fs::rename(&inst.staged_data_dir, &inst.source_data_dir).unwrap();
    assert!(!marker_file.exists());

    let ocd_root = registry.root_for(ServiceScope::User);
    let mut crashed = read_operation_record(ocd_root, &op.operation_id).unwrap();
    crashed.phase = UpgradeOperationPhase::Switching;
    crashed.instances[0].switched = true;
    write_operation_record(ocd_root, &crashed).unwrap();

    // First recovery restores the original root and restarts the previously running daemon.
    let mut first_out = Vec::new();
    let recovered = run_upgrade_recover(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        false,
        &mut first_out,
    )
    .unwrap();
    assert_eq!(recovered.phase, UpgradeOperationPhase::RolledBack);
    assert!(!recovered.instances[0].switched);
    assert_eq!(fs::read(&marker_file).unwrap(), b"original-source-marker");
    assert!(!inst.retained_old_data_dir.exists());
    assert!(manager.is_active(ServiceScope::User).unwrap());

    // Second recovery on the same operation_id is strictly idempotent.
    let mut second_out = Vec::new();
    let recovered_again = run_upgrade_recover(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        false,
        &mut second_out,
    )
    .unwrap();
    assert_eq!(recovered_again.phase, UpgradeOperationPhase::RolledBack);
    assert_eq!(fs::read(&marker_file).unwrap(), b"original-source-marker");
}

#[tokio::test]
async fn run_upgrade_prepare_automatically_converts_legacy_v13_worker_via_r6_snapshot() {
    use open_compute_artifacts::{ArtifactStore, ObjectBackend, R2_MAX_MULTIPART_OBJECT_BYTES};
    use open_compute_core::{DeploymentId, InstanceId, VersionId, WorkerId};
    use open_compute_storage::worker_repository::{
        EffectiveResourceLimits, LOADER_SCHEMA_VERSION, WorkerRepository,
    };
    use open_compute_workers::{
        BundleLimits, CachePolicyDescriptorV1, CanonicalBundle, LegacyDescriptorSource,
        LegacyLoaderFormat, ModuleInput, ModuleType, WorkerCodeDescriptor,
        system_worker_manifest_sha256,
    };
    use rusqlite::{Connection, params};
    use std::collections::BTreeMap;

    let temp = TempDir::new().unwrap();
    let root = canonical_path(temp.path());
    let data_dir = root.join("data");
    open_compute_storage::fs::ensure_dir_secure(&data_dir).unwrap();
    open_compute_storage::fs::ensure_dir_secure(&data_dir.join("keys")).unwrap();

    // Write config + tokens + master key (without bootstrapping V28 yet).
    let deployer = root.join("deployer.token");
    let read_only = root.join("read-only.token");
    let master = data_dir.join("keys/master.key");
    for (path, value) in [
        (&deployer, "deployer-secret-value\n"),
        (&read_only, "read-only-secret-value\n"),
    ] {
        fs::write(path, value).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(path).unwrap();
    }
    let config_path = root.join("compute.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[auth]
deployer_auth = {{ file = "{deployer}" }}
read_only_auth = {{ file = "{read_only}" }}

[data]
path = "{data}"
master_key_file = "{master}"

[storage]
backend = "local"
prefix = "system/"

[cache]
max_bytes = 1048576
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 65536
"#,
            deployer = toml_path(&deployer),
            read_only = toml_path(&read_only),
            data = toml_path(&data_dir),
            master = toml_path(&master),
        ),
    )
    .unwrap();
    let loaded = crate::config_load::load_platform_config_from(&config_path, &root).unwrap();
    let key = open_compute_storage::master_key::resolve(&loaded.config.data).unwrap();
    let instance_id = InstanceId::generate();

    // Initialize local object authority and upload a real canonical Worker bundle.
    let local_cfg = match &loaded.config.object_storage {
        open_compute_core::ObjectStorageConfig::Local(local) => local.clone(),
        open_compute_core::ObjectStorageConfig::S3(_) => unreachable!(),
    };
    let backend =
        ObjectBackend::open_local(&local_cfg, instance_id, R2_MAX_MULTIPART_OBJECT_BYTES).unwrap();
    let authority_hex = hex::encode(backend.authority_sha256());
    let artifacts = ArtifactStore::new(backend);
    let bundle = CanonicalBundle::build(
        "index.js",
        vec![ModuleInput {
            name: "index.js".to_owned(),
            module_type: ModuleType::EsModule,
            bytes: b"export default { fetch() { return new Response('v022-ok'); } };\n".to_vec(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    let artifact_bytes = bundle.bytes().to_vec();
    let bundle_hex = hex::encode(bundle.sha256());
    let stream = futures::stream::once(async {
        Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(artifact_bytes.clone()))
    });
    artifacts
        .put_verified(
            stream,
            &bundle_hex,
            u64::try_from(artifact_bytes.len()).unwrap(),
        )
        .await
        .unwrap();
    drop(artifacts);

    // Stage a legacy runtime manifest.json under <data>/runtime/packages/legacy-v022/...
    let legacy_manifest_dir = data_dir
        .join("runtime")
        .join("packages")
        .join("legacy-v022")
        .join("runtime")
        .join("dist");
    fs::create_dir_all(&legacy_manifest_dir).unwrap();
    let legacy_manifest_bytes = br#"{"schemaVersion":1,"files":{"loader.js":"abc"}}"#;
    fs::write(
        legacy_manifest_dir.join("manifest.json"),
        legacy_manifest_bytes,
    )
    .unwrap();
    let legacy_source_sha = system_worker_manifest_sha256(legacy_manifest_bytes);

    // Build a real V13 (v0.2.2) control DB (lacking V14/V16/V18 tables!) containing a legacy
    // Loader v1 tenant Worker whose worker_code_sha256 matches V1PreContainers.
    let worker_id = WorkerId::generate();
    let version_id = VersionId::generate();
    let deployment_id = DeploymentId::generate();
    let descriptor = WorkerCodeDescriptor::new(
        instance_id,
        worker_id,
        version_id,
        20,
        "2026-09-08".to_owned(),
        Vec::new(),
        EffectiveResourceLimits::standard_defaults(),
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
    let legacy_digest = descriptor
        .legacy_sha256(&LegacyDescriptorSource {
            format: LegacyLoaderFormat::V1PreContainers,
            system_worker_sources_sha256: legacy_source_sha,
        })
        .unwrap();
    let expected_decoupled_digest = descriptor.sha256().unwrap();

    // Seed V13 control.sqlite using the storage test helper.
    {
        let control_path = data_dir.join("control.sqlite");
        open_compute_storage::upgrade_migrate::seed_control_schema_version_for_test(
            &control_path,
            13,
        )
        .unwrap();
        let conn = Connection::open(&control_path).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute(
            "INSERT INTO instance_identity(instance_id, created_at_ms) VALUES(?1, 10)",
            [instance_id],
        )
        .unwrap();
        for (k, v) in [
            ("master_key_id", key.fingerprint()),
            ("artifact_schema_version", "1"),
            ("object_backend_kind", "local"),
            ("object_authority_sha256", authority_hex.as_str()),
            ("last_started_version", "0.2.2"),
        ] {
            conn.execute(
                "INSERT INTO platform_meta(key, value, updated_at_ms) VALUES(?1, ?2, 10)",
                params![k, v.as_bytes()],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO workers(id, name, do_storage_id, created_at_ms, updated_at_ms, ownership)
             VALUES(?1, 'legacy-app', ?1, 20, 20, 'tenant')",
            [worker_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_observability_settings
             (worker_id, generation, enabled, logs_enabled, invocation_logs, persist, updated_at_ms)
             VALUES(?1, 1, 0, 0, 0, 0, 20)",
            [worker_id],
        )
        .unwrap();
        let claim_id = format!("claim-{worker_id}");
        let route_id = format!("route-{worker_id}");
        conn.execute(
            "INSERT INTO hostname_claims(id, hostname_ascii, namespace, exposure, state, generation, created_at_ms, updated_at_ms)
             VALUES(?1, 'legacy-app.localhost', 'worker', 'local', 'active', 1, 20, 20)",
            [&claim_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_host_routes(id, claim_id, worker_id, namespace, exposure, path_prefix, state, generation, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, 'worker', 'local', '/', 'active', 1, 20, 20)",
            params![route_id, claim_id, worker_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_versions
             (id, worker_id, version_number, content_kind, state, artifact_sha256, artifact_size,
              artifact_schema_version, main_module, worker_code_sha256, loader_schema_version,
              compatibility_date, compatibility_flags_json, created_at_ms)
             VALUES(?1, ?2, 1, 'worker', 'staging', ?3, ?4, 1, 'index.js', ?5, 1,
                    '2026-09-08', X'5B5D', 20)",
            params![
                version_id,
                worker_id,
                bundle.sha256().as_slice(),
                i64::try_from(artifact_bytes.len()).unwrap(),
                legacy_digest.as_slice(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO version_object_refs(version_id, object_kind, sha256, size, created_at_ms)
             VALUES(?1, 'bundle', ?2, ?3, 20)",
            params![
                version_id,
                bundle.sha256().as_slice(),
                i64::try_from(artifact_bytes.len()).unwrap(),
            ],
        )
        .unwrap();
        let empty_cron_sha = Sha256::digest(br#"{"capabilityVersion":1,"declarations":[]}"#);
        conn.execute(
            "INSERT INTO version_cron_configs(version_id, capability_version, descriptor_sha256, created_at_ms)
             VALUES(?1, 1, ?2, 20)",
            params![version_id, empty_cron_sha.as_slice()],
        )
        .unwrap();
        conn.execute(
            "UPDATE worker_versions SET state='validating' WHERE id=?1",
            [version_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE worker_versions SET state='ready', ready_at_ms=25 WHERE id=?1",
            [version_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_deployments(id, worker_id, version_id, source, annotations_json, created_at_ms)
             VALUES(?1, ?2, ?3, 'versions_api', X'7B7D', 26)",
            params![deployment_id, worker_id, version_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deployment_runtime_assessments(deployment_id, state, startup_id, updated_at_ms)
             VALUES(?1, 'dispatchable', 'startup', 26)",
            [deployment_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE workers SET active_deployment_id=?1, route_generation=1 WHERE id=?2",
            params![deployment_id, worker_id],
        )
        .unwrap();
    }

    let registry =
        InstanceRegistry::with_roots(root.join("registry/system"), root.join("registry/user"));
    let manager = FakeServiceManager::default();

    // Run `prepare` with EMPTY conversion_overrides: MUST auto-discover manifest.json, snapshot
    // V13 control.sqlite (without V14/V16/V18 tables!), authenticate V1PreContainers digest via
    // R6 verify_and_plan_snapshot_conversion, and stage a verified V28 target root!
    let mut prepare_out = Vec::new();
    let op = run_upgrade_prepare(
        &PrepareOptions {
            config_path: Some(config_path.clone()),
            startup_cwd: root.clone(),
            staging_dir: Some(root.join("staging")),
            json: false,
            conversion_overrides: HashMap::new(),
        },
        &registry,
        ServiceScope::User,
        &manager,
        &mut prepare_out,
    )
    .await
    .unwrap();
    assert_eq!(op.instances[0].verification.source_control_version, 13);
    assert_eq!(op.instances[0].verification.converted_tenant_versions, 1);

    // Cut over with `switch` using the verified operation_id and verify preserved digest + schema 4.
    let switched = run_upgrade_switch(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        &HashMap::new(),
        false,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(switched.phase, UpgradeOperationPhase::Completed);

    let storage = open_compute_storage::PlatformStorage::bootstrap(
        &loaded.config.data,
        &open_compute_core::SystemClock,
    )
    .unwrap();
    let repo = WorkerRepository::new(storage.db());
    let snap = repo
        .version_snapshot(instance_id, worker_id, version_id, false)
        .unwrap();
    assert_eq!(
        i64::from(snap.version.loader_schema_version),
        LOADER_SCHEMA_VERSION
    );
    assert_eq!(snap.version.worker_code_sha256, expected_decoupled_digest);
    let preserved = repo.legacy_digest(version_id).unwrap().unwrap();
    assert_eq!(preserved.source_loader_schema_version, 1);
    assert_eq!(preserved.source_worker_code_sha256, legacy_digest);
}
