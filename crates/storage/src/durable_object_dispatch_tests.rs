use super::*;
use crate::worker_repository::EffectiveResourceLimits;

#[test]
fn authority_checks_active_version_and_resolves_current_route_epoch() {
    let (_temp, storage) = storage();
    let fixture = ready_fixture(&storage);
    let repo = DurableObjectRepository::new(&storage);
    let wrong = public_id(ResourceId::generate(), 4);
    assert_eq!(
        repo.authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            wrong,
            20,
            true,
        )
        .unwrap_err()
        .code(),
        ErrorCode::DoIdInvalid
    );
    let object = public_id(fixture.namespace, 5);
    let workers = WorkerRepository::new(storage.db());
    let advanced = workers
        .promote(
            fixture.account,
            fixture.worker,
            fixture.version,
            None,
            RequestId::generate(),
            21,
        )
        .unwrap();
    assert!(advanced.route_generation > fixture.route_generation);
    let dispatch = repo
        .authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            22,
            true,
        )
        .unwrap();
    assert_eq!(dispatch.route_generation, advanced.route_generation);
    let replacement = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: replacement,
                instance_id: fixture.account,
                worker_id: fixture.worker,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [10; 32],
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 23,
            },
            &crate::worker_repository::NewVersionProducts::default(),
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(replacement).unwrap();
    workers.mark_ready(replacement, 24).unwrap();
    workers
        .promote(
            fixture.account,
            fixture.worker,
            replacement,
            None,
            RequestId::generate(),
            25,
        )
        .unwrap();
    assert_eq!(
        repo.authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            26,
            true
        )
        .unwrap_err()
        .code(),
        ErrorCode::DoVersionStale
    );
    let rollback = workers
        .promote(
            fixture.account,
            fixture.worker,
            fixture.version,
            None,
            RequestId::generate(),
            27,
        )
        .unwrap();
    let resumed = repo
        .authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            28,
            true,
        )
        .unwrap();
    assert_eq!(resumed.route_generation, rollback.route_generation);
    assert!(resumed.route_generation > dispatch.route_generation);
    assert_eq!(resumed.object_generation, dispatch.object_generation);
    assert_eq!(resumed.host_key, dispatch.host_key);
    assert!(repo.has_live_objects(fixture.namespace).unwrap());
    assert_eq!(
        repo.list_objects(fixture.account, fixture.namespace)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn ready_object_dispatch_and_finish_use_readonly_fast_path_under_write_lock() {
    let (_temp, storage) = storage();
    let fixture = ready_fixture(&storage);
    let repo = DurableObjectRepository::new(&storage);
    let object = public_id(fixture.namespace, 19);

    let first = repo
        .authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            30,
            true,
        )
        .unwrap();
    let ready = repo
        .finish_object_create(fixture.namespace, object, first.object_generation, 31)
        .unwrap();
    assert_eq!(ready.state, DurableObjectState::Ready);

    // Hold the sole SQLite writer lock externally; any with_immediate call would block/fail.
    let blocker = rusqlite::Connection::open(storage.data_dir().control_db_path()).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();

    let dispatched = repo
        .authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            32,
            false,
        )
        .unwrap();
    assert_eq!(dispatched.object_generation, first.object_generation);
    assert_eq!(dispatched.host_key, first.host_key);

    let finished = repo
        .finish_object_create(fixture.namespace, object, first.object_generation, 33)
        .unwrap();
    assert_eq!(finished.state, DurableObjectState::Ready);
    assert_eq!(finished.updated_at_ms, 31);

    blocker.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn concurrent_first_create_delete_recreate_and_stale_generation_rejection() {
    let (_temp, storage) = storage();
    let fixture = ready_fixture(&storage);
    let object = public_id(fixture.namespace, 23);
    let barrier = std::sync::Barrier::new(2);

    let (first, second) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            let repo = DurableObjectRepository::new(&storage);
            barrier.wait();
            let dispatch = repo
                .authorize_dispatch(
                    fixture.binding,
                    fixture.version,
                    &fixture.descriptor,
                    object,
                    40,
                    true,
                )
                .unwrap();
            let finished = repo
                .finish_object_create(fixture.namespace, object, dispatch.object_generation, 41)
                .unwrap();
            (dispatch, finished)
        });
        let b = scope.spawn(|| {
            let repo = DurableObjectRepository::new(&storage);
            barrier.wait();
            let dispatch = repo
                .authorize_dispatch(
                    fixture.binding,
                    fixture.version,
                    &fixture.descriptor,
                    object,
                    40,
                    true,
                )
                .unwrap();
            let finished = repo
                .finish_object_create(fixture.namespace, object, dispatch.object_generation, 41)
                .unwrap();
            (dispatch, finished)
        });
        (a.join().unwrap(), b.join().unwrap())
    });

    assert_eq!(first.0.object_generation, 1);
    assert_eq!(second.0.object_generation, 1);
    assert_eq!(first.0.host_key, second.0.host_key);
    assert_eq!(first.1.state, DurableObjectState::Ready);
    assert_eq!(second.1.state, DurableObjectState::Ready);

    let repo = DurableObjectRepository::new(&storage);
    assert_eq!(
        repo.list_objects(fixture.account, fixture.namespace)
            .unwrap()
            .len(),
        1
    );

    // Delete and recreate with the exact same object identity -> generation advances to 2.
    repo.begin_object_delete(fixture.account, fixture.namespace, object, 42)
        .unwrap();
    assert_eq!(
        repo.finish_object_create(fixture.namespace, object, 1, 43)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    repo.finish_object_delete(fixture.namespace, object, 1, 44)
        .unwrap();
    assert_eq!(
        repo.finish_object_create(fixture.namespace, object, 1, 45)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );

    let recreated = repo
        .authorize_dispatch(
            fixture.binding,
            fixture.version,
            &fixture.descriptor,
            object,
            46,
            true,
        )
        .unwrap();
    assert_eq!(recreated.object_generation, 2);
    assert_ne!(recreated.host_key, first.0.host_key);
    assert_eq!(
        repo.finish_object_create(fixture.namespace, object, 1, 47)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    let ready_gen2 = repo
        .finish_object_create(fixture.namespace, object, 2, 48)
        .unwrap();
    assert_eq!(ready_gen2.state, DurableObjectState::Ready);
    assert_eq!(ready_gen2.generation, 2);
}

#[test]
fn cross_script_dispatch_tracks_owner_active_version_and_blocks_delete_or_hijack() {
    let (_temp, storage) = storage();
    let fixture = ready_fixture(&storage);
    let workers = WorkerRepository::new(storage.db());
    let repo = DurableObjectRepository::new(&storage);

    let caller = workers
        .create_worker(
            fixture.account,
            "do-caller",
            RequestId::generate(),
            30,
            1_000_000,
        )
        .unwrap()
        .0;
    let insert_caller_version =
        |code_sha: [u8; 32], now_ms: i64| -> (VersionId, BindingId, [u8; 32]) {
            let version_id = VersionId::generate();
            let binding_id = BindingId::generate();
            let descriptor = [code_sha[0]; 32];
            workers
                .insert_staging_version(
                    &NewVersion {
                        id: version_id,
                        instance_id: fixture.account,
                        worker_id: caller.id,
                        content_kind: crate::worker_repository::VersionContentKind::Worker,
                        artifact_sha256: Some(code_sha),
                        artifact_size: Some(1),
                        artifact_schema_version: Some(1),
                        main_module: Some("index.js".to_owned()),
                        worker_code_sha256: code_sha,
                        compatibility_date: "2026-09-08".into(),
                        compatibility_flags: Vec::new(),
                        resource_limits: EffectiveResourceLimits::standard_defaults(),
                        vars: BTreeMap::new(),
                        secrets: BTreeMap::new(),
                        request_id: RequestId::generate(),
                        now_ms,
                    },
                    &crate::worker_repository::NewVersionProducts {
                        bindings: &[NewVersionBinding {
                            id: binding_id,
                            name: "REMOTE_DO".to_owned(),
                            kind: BindingKind::DoNamespace,
                            resource_id: fixture.namespace,
                            resource_spec_generation: 1,
                            capability_version: 1,
                            permissions_json: br#"{"read":true,"write":true}"#.to_vec(),
                            config_json: br#"{}"#.to_vec(),
                            descriptor_sha256: descriptor,
                        }],
                        ..crate::worker_repository::NewVersionProducts::default()
                    },
                    1_000_000,
                )
                .unwrap();
            workers.begin_validation(version_id).unwrap();
            workers.mark_ready(version_id, now_ms + 1).unwrap();
            workers
                .promote(
                    fixture.account,
                    caller.id,
                    version_id,
                    None,
                    RequestId::generate(),
                    now_ms + 2,
                )
                .unwrap();
            (version_id, binding_id, descriptor)
        };

    let (caller_v1, caller_binding_v1, caller_desc_v1) = insert_caller_version([21; 32], 31);
    let object = public_id(fixture.namespace, 77);
    let dispatch_v1 = repo
        .authorize_dispatch(
            caller_binding_v1,
            caller_v1,
            &caller_desc_v1,
            object,
            35,
            true,
        )
        .unwrap();
    assert_eq!(dispatch_v1.worker_id, fixture.worker);
    assert_eq!(dispatch_v1.version_id, fixture.version);
    assert_eq!(dispatch_v1.route_generation, fixture.route_generation);
    assert_eq!(dispatch_v1.class_name, "Counter");
    repo.finish_object_create(fixture.namespace, object, dispatch_v1.object_generation, 36)
        .unwrap();

    // Upgrade owner Worker v1 -> v2; caller immediately dispatches to owner v2.
    let owner_v2 = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: owner_v2,
                instance_id: fixture.account,
                worker_id: fixture.worker,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([22; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [42; 32],
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 37,
            },
            &crate::worker_repository::NewVersionProducts::default(),
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(owner_v2).unwrap();
    workers.mark_ready(owner_v2, 38).unwrap();
    let owner_promoted = workers
        .promote(
            fixture.account,
            fixture.worker,
            owner_v2,
            None,
            RequestId::generate(),
            39,
        )
        .unwrap();
    let dispatch_v2 = repo
        .authorize_dispatch(
            caller_binding_v1,
            caller_v1,
            &caller_desc_v1,
            object,
            40,
            false,
        )
        .unwrap();
    assert_eq!(dispatch_v2.worker_id, fixture.worker);
    assert_eq!(dispatch_v2.version_id, owner_v2);
    assert_eq!(dispatch_v2.worker_code_sha256, hex::encode([42; 32]));
    assert_eq!(
        dispatch_v2.route_generation,
        owner_promoted.route_generation
    );
    assert_eq!(dispatch_v2.host_key, dispatch_v1.host_key);

    // Caller upgrade and rollback both continue resolving to owner's active v2.
    let (caller_v2, caller_binding_v2, caller_desc_v2) = insert_caller_version([23; 32], 41);
    let dispatch_from_caller_v2 = repo
        .authorize_dispatch(
            caller_binding_v2,
            caller_v2,
            &caller_desc_v2,
            object,
            45,
            false,
        )
        .unwrap();
    assert_eq!(dispatch_from_caller_v2.version_id, owner_v2);
    workers
        .promote(
            fixture.account,
            caller.id,
            caller_v1,
            None,
            RequestId::generate(),
            46,
        )
        .unwrap();
    let dispatch_after_rollback = repo
        .authorize_dispatch(
            caller_binding_v1,
            caller_v1,
            &caller_desc_v1,
            object,
            47,
            false,
        )
        .unwrap();
    assert_eq!(dispatch_after_rollback.version_id, owner_v2);

    // Non-force delete of owner Worker is blocked while caller retains the cross-script DO binding.
    let owner_versions = vec![fixture.version, owner_v2];
    assert_eq!(
        workers
            .delete_worker(
                fixture.account,
                fixture.worker,
                &owner_versions,
                RequestId::generate(),
                48,
            )
            .unwrap_err()
            .code(),
        ErrorCode::ResourceReferenced
    );

    // Force-delete owner Worker; caller's cross-script dispatch fails closed.
    let force_req = RequestId::generate();
    workers
        .begin_force_delete(fixture.account, fixture.worker, force_req, 49)
        .unwrap();
    workers
        .finish_force_delete(
            fixture.account,
            fixture.worker,
            &owner_versions,
            force_req,
            50,
        )
        .unwrap();
    assert_eq!(
        repo.authorize_dispatch(
            caller_binding_v1,
            caller_v1,
            &caller_desc_v1,
            object,
            51,
            false,
        )
        .unwrap_err()
        .code(),
        ErrorCode::DoNamespaceNotFound
    );

    // Recreating a same-name owner Worker creates a new Worker/namespace ID and never hijacks old bindings.
    let owner_name = workers
        .get_worker(fixture.account, fixture.worker)
        .unwrap()
        .name;
    let recreated = workers
        .create_worker(
            fixture.account,
            &owner_name,
            RequestId::generate(),
            52,
            1_000_000,
        )
        .unwrap()
        .0;
    assert_ne!(recreated.id, fixture.worker);
    assert_ne!(
        recreated.do_storage_id,
        workers
            .get_worker(fixture.account, fixture.worker)
            .unwrap()
            .do_storage_id
    );
    let plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "recreated-v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repo.prepare_worker_migration(fixture.account, recreated.id, &plan, 53)
        .unwrap();
    let recreated_ns = repo
        .namespace_for_worker_upload(
            fixture.account,
            recreated.id,
            "Counter",
            Some("recreated-v1"),
        )
        .unwrap();
    assert_ne!(recreated_ns.resource.id, fixture.namespace);
    assert_eq!(
        repo.authorize_dispatch(
            caller_binding_v1,
            caller_v1,
            &caller_desc_v1,
            object,
            54,
            false,
        )
        .unwrap_err()
        .code(),
        ErrorCode::DoNamespaceNotFound
    );
}
