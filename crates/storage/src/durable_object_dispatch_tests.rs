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
