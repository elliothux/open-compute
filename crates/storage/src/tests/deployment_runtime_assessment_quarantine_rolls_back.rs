use super::*;

#[test]
fn deployment_runtime_assessment_quarantine_rolls_back() {
    let (_tmp, root) = unique_root();
    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let request = open_compute_core::RequestId::generate();
    let (worker, _) = repo
        .create_worker(account, "runtime-rollback", request, 1, 1_000_000)
        .unwrap();
    let first = insert_ready(&repo, account, worker.id, [1; 32], request, 10);
    let second = insert_ready(&repo, account, worker.id, [2; 32], request, 20);
    let first_worker = repo
        .promote(account, worker.id, first, None, request, 30)
        .unwrap();
    let first_deployment = first_worker.active_deployment_id.unwrap();
    let second_worker = repo
        .promote(account, worker.id, second, Some(first), request, 40)
        .unwrap();
    let second_deployment = second_worker.active_deployment_id.unwrap();
    assert!(
        repo.quarantine_active_deployment(
            second_deployment,
            "RUNTIME_UNEXPECTED_EXIT",
            request,
            50,
        )
        .unwrap()
    );
    let rolled_back = repo.get_worker(account, worker.id).unwrap();
    assert_eq!(rolled_back.active_deployment_id, Some(first_deployment));
    assert_eq!(rolled_back.active_version_id, Some(first));
    assert_eq!(
        repo.promote(account, worker.id, second, Some(first), request, 55)
            .unwrap_err()
            .code(),
        ErrorCode::VersionNotReady
    );
    assert!(
        !repo
            .quarantine_active_deployment(second_deployment, "STALE", request, 60)
            .unwrap()
    );
}

#[test]
fn quarantine_skips_automatic_rollback_when_do_class_has_external_caller() {
    let (_tmp, root) = unique_root();
    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let request = open_compute_core::RequestId::generate();
    let (producer, _) = repo
        .create_worker(account, "do-producer", request, 1, 1_000_000)
        .unwrap();
    let first = insert_ready(&repo, account, producer.id, [1; 32], request, 10);
    let second = insert_ready(&repo, account, producer.id, [2; 32], request, 20);
    let _ = repo
        .promote(account, producer.id, first, None, request, 30)
        .unwrap();
    let second_worker = repo
        .promote(account, producer.id, second, Some(first), request, 40)
        .unwrap();
    let second_deployment = second_worker.active_deployment_id.unwrap();

    let (caller, _) = repo
        .create_worker(account, "do-caller", request, 41, 1_000_000)
        .unwrap();
    let caller_version = VersionId::generate();
    repo.insert_staging_version(
        &NewVersion {
            id: caller_version,
            instance_id: account,
            worker_id: caller.id,
            content_kind: crate::worker_repository::VersionContentKind::Worker,
            artifact_sha256: Some([3; 32]),
            artifact_size: Some(100),
            artifact_schema_version: Some(1),
            main_module: Some("index.js".to_owned()),
            worker_code_sha256: [3; 32],
            compatibility_date: "2026-09-08".into(),
            compatibility_flags: Vec::new(),
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: request,
            now_ms: 42,
        },
        &crate::worker_repository::NewVersionProducts::default(),
        1_000_000,
    )
    .unwrap();
    let ns_id = ResourceId::generate();
    let binding_id = open_compute_core::BindingId::generate();
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO resources(id,kind,name,state,availability,spec_generation,driver_schema_version,created_at_ms,updated_at_ms)
                 VALUES(?1,'do_namespace','counter-ns','creating','healthy',1,1,42,42)",
                [ns_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO do_namespaces(resource_id,owner_worker_id,class_name,do_storage_id,namespace_storage_key,schema_version,lifecycle_state,created_at_ms)
                 VALUES(?1,?2,'Counter',?3,?4,1,'active',42)",
                rusqlite::params![
                    ns_id,
                    producer.id,
                    producer.do_storage_id,
                    "ab".repeat(32),
                ],
            )
            .unwrap();
            tx.execute(
                "UPDATE resources SET state = 'ready' WHERE id = ?1",
                [ns_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO version_bindings(id,version_id,name,kind,resource_id,resource_spec_generation,capability_version,permissions_json,config_json,descriptor_sha256,created_at_ms)
                 VALUES(?1,?2,'COUNTER','do_namespace',?3,1,1,CAST('[]' AS BLOB),CAST('{}' AS BLOB),?4,42)",
                rusqlite::params![binding_id, caller_version, ns_id, [9_u8; 32].as_slice()],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    repo.begin_validation(caller_version).unwrap();
    repo.mark_ready(caller_version, 43).unwrap();

    assert!(
        repo.quarantine_active_deployment(
            second_deployment,
            "RUNTIME_UNEXPECTED_EXIT",
            request,
            50,
        )
        .unwrap()
    );
    let after = repo.get_worker(account, producer.id).unwrap();
    assert!(
        after.active_deployment_id.is_none(),
        "2-R2: quarantine rollback must leave producer unavailable when external callers retain a DO class"
    );
}
