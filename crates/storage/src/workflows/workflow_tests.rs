use super::*;
use crate::PlatformStorage;
use crate::worker_repository::EffectiveResourceLimits;
use crate::worker_repository::{NewVersion, WorkerRepository};
use open_compute_core::{DataConfig, RequestId, WorkflowsConfig, clock::SystemClock};

#[path = "migration_tests.rs"]
mod migration;

#[path = "atomicity_tests.rs"]
mod atomicity_tests;
#[path = "operation_tests.rs"]
mod operation_tests;
#[path = "reservation_tests.rs"]
mod reservation_tests;

fn setup() -> (tempfile::TempDir, PlatformStorage, VersionId) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    let config = DataConfig {
        path: root.clone(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5000,
        free_space_soft_bytes: 1024 * 1024 * 1024,
        free_space_hard_bytes: 256 * 1024 * 1024,
    };
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let worker = WorkerRepository::new(storage.db())
        .create_worker(
            account,
            "workflow-worker",
            RequestId::generate(),
            0,
            1_000_000,
        )
        .unwrap();
    let version = staging(&storage, worker.0.id);
    let workers = WorkerRepository::new(storage.db());
    workers.begin_validation(version).unwrap();
    workers.mark_ready(version, 1).unwrap();
    (tmp, storage, version)
}

fn staging(storage: &PlatformStorage, worker: open_compute_core::WorkerId) -> VersionId {
    let id = VersionId::generate();
    WorkerRepository::new(storage.db())
        .insert_staging_version(
            &NewVersion {
                id,
                instance_id: storage.identity().instance_id,
                worker_id: worker,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(100),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".into()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: Default::default(),
                secrets: Default::default(),
                request_id: RequestId::generate(),
                now_ms: 0,
            },
            &crate::worker_repository::NewVersionProducts::default(),
            1_000_000,
        )
        .unwrap();
    id
}

fn ready(storage: &PlatformStorage, version: VersionId) -> WorkflowDefinition {
    let account = storage.identity().instance_id;
    let repo = WorkflowRepository::new(storage.db());
    let definition = repo.create_definition(account, "orders", 0).unwrap();
    let version = repo
        .stage_version(account, definition.id, version, "Orders", 1)
        .unwrap();
    repo.finish_version(account, version.target.workflow_version_id, true, 2)
        .unwrap();
    repo.definition(account, definition.id).unwrap()
}

#[test]
fn workflow_definition_validation_scope_version_freeze_and_retirement() {
    let (_tmp, storage, version) = setup();
    let repo = WorkflowRepository::new(storage.db());
    let account = storage.identity().instance_id;
    assert_eq!(
        repo.create_definition(InstanceId::generate(), "none", 0)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNotFound
    );
    let definition = ready(&storage, version);
    assert_eq!(
        repo.create_definition(account, "orders", 0)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNameConflict
    );
    assert_eq!(
        repo.definition(InstanceId::generate(), definition.id)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNotFound
    );
    assert_eq!(
        repo.stage_version(account, definition.id, version, "__reserved", 1)
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowVersionNotReady
    );
    let before = repo
        .reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("first"),
            &WorkflowsConfig::default(),
            3,
        )
        .unwrap();
    repo.rename(account, definition.id, "renamed", 4).unwrap();
    let version2 = repo
        .stage_version(account, definition.id, version, "Second", 5)
        .unwrap();
    let version3 = repo
        .stage_version(account, definition.id, version, "Third", 6)
        .unwrap();
    repo.finish_version(account, version3.target.workflow_version_id, true, 7)
        .unwrap();
    repo.finish_version(account, version2.target.workflow_version_id, true, 8)
        .unwrap();
    let after = repo
        .reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("second"),
            &WorkflowsConfig::default(),
            9,
        )
        .unwrap();
    assert_eq!(
        after.identity.target.workflow_version_id,
        version3.target.workflow_version_id
    );
    assert_eq!(
        before.identity.target.workflow_version_id,
        definition.current_version_id.unwrap()
    );
    assert_eq!(
        repo.reservation(before.identity.instance_id)
            .unwrap()
            .unwrap()
            .identity
            .target
            .definition_name,
        "orders"
    );
    assert_eq!(after.identity.target.definition_name, "renamed");
    assert_eq!(repo.retire_unused_versions(100, 10).unwrap(), 1);
    assert_eq!(
        repo.delete(account, definition.id, 11).unwrap_err().code(),
        ErrorCode::WorkflowReferenced
    );
    repo.finalize_instance(&before.identity, 12).unwrap();
    repo.retain_instance(&before.identity, 13).unwrap();
    let purge = repo
        .prepare_instance_operation(
            &before.identity,
            WorkflowOperationId::generate(),
            WorkflowOperationKind::Purge,
            &WorkflowsConfig::default(),
            13,
        )
        .unwrap();
    repo.complete_instance_operation(&WorkflowAppliedOperation { operation: purge }, 13)
        .unwrap();
    assert!(!repo.instance_referrers_intact(&before.identity).unwrap());
    assert_eq!(repo.retire_unused_versions(100, 14).unwrap(), 1);
    assert_eq!(
        repo.version(account, before.identity.target.workflow_version_id)
            .unwrap()
            .state,
        VersionState::Tombstoned
    );
    repo.abandon_creation(&after.identity).unwrap();
    repo.delete(account, definition.id, 15).unwrap();
    repo.delete(account, definition.id, 16).unwrap();
    assert_eq!(
        repo.definition(account, definition.id).unwrap().state,
        ResourceState::Tombstoned
    );
    assert!(
        repo.definitions(
            account,
            None,
            None,
            CatalogSort::Name,
            CatalogDirection::Asc,
            None,
            10,
        )
        .unwrap()
        .items
        .is_empty()
    );
    assert!(
        repo.definitions(
            account,
            None,
            None,
            CatalogSort::Name,
            CatalogDirection::Asc,
            None,
            0,
        )
        .is_err()
    );
}

#[test]
fn workflow_creation_identity_quota_grace_and_referrer_guards() {
    let (_tmp, storage, version) = setup();
    let repo = WorkflowRepository::new(storage.db());
    let account = storage.identity().instance_id;
    let definition = ready(&storage, version);
    let limits = WorkflowsConfig {
        max_instances: 1,
        max_instances_per_definition: 1,
        max_active: 1,
        ..Default::default()
    };
    let reservation = repo
        .reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("one"),
            &limits,
            3,
        )
        .unwrap();
    let id = &reservation.identity;
    assert_eq!(
        repo.find_instance(definition.id, "one").unwrap().identity,
        *id
    );
    assert_eq!(
        repo.reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("one"),
            &limits,
            3
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowInstanceAlreadyExists
    );
    assert_eq!(
        repo.reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("two"),
            &limits,
            3
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowStateQuotaExceeded
    );
    assert_eq!(
        repo.find_instance(WorkflowId::generate(), "one")
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowInstanceNotFound
    );
    assert!(repo.instance_referrers_intact(id).unwrap());
    storage
        .db()
        .with_immediate(|tx| {
            assert!(
                tx.execute(
                    "DELETE FROM version_referrers WHERE kind='workflow_instance' AND ref_id=?1",
                    [id.instance_id]
                )
                .is_err()
            );
            assert!(
                tx.execute(
                    "UPDATE workflow_instance_referrers SET version_id=?2 WHERE instance_id=?1",
                    params![id.instance_id, WorkflowVersionId::generate()]
                )
                .is_err()
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(repo.live_reservations(None, 10).unwrap().len(), 1);
    assert!(
        repo.live_reservations(Some(id.instance_id), 10)
            .unwrap()
            .is_empty()
    );
    assert!(repo.abandon_creation(id).unwrap());
    let second = repo
        .reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            Some("one"),
            &limits,
            4,
        )
        .unwrap();
    repo.finalize_instance(&second.identity, 5).unwrap();
    repo.finalize_instance(&second.identity, 5).unwrap();
    assert!(!repo.abandon_creation(&second.identity).unwrap());
    repo.repair_instance_referrers(&second.identity).unwrap();
    repo.retain_instance(&second.identity, 6).unwrap();
    let purge = repo
        .prepare_instance_operation(
            &second.identity,
            WorkflowOperationId::generate(),
            WorkflowOperationKind::Purge,
            &limits,
            6,
        )
        .unwrap();
    repo.complete_instance_operation(&WorkflowAppliedOperation { operation: purge }, 6)
        .unwrap();
    assert!(repo.repair_instance_referrers(&second.identity).is_err());
    assert!(repo.live_reservations(None, 10).unwrap().is_empty());
    repo.mark_unavailable(account, definition.id, 7).unwrap();
    assert_eq!(
        repo.reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            None,
            &WorkflowsConfig::default(),
            8
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowNotReady
    );
}

#[test]
fn definition_by_name_finds_exact_match_beyond_first_100_catalog_entries() {
    let (_tmp, storage, _version) = setup();
    let account = storage.identity().instance_id;
    let repo = WorkflowRepository::new(storage.db());
    for index in 0..105_u32 {
        let name = format!("a{index:03}-orders");
        repo.create_definition(account, &name, i64::from(index) + 1)
            .unwrap();
    }
    let exact = repo.create_definition(account, "orders", 200).unwrap();
    let found = repo
        .definition_by_name(account, "orders")
        .unwrap()
        .expect("exact lookup must not truncate at 100");
    assert_eq!(found.id, exact.id);
    assert_eq!(found.name, "orders");
}

#[test]
fn cross_script_reference_blocks_workflow_class_name_switch() {
    let (_tmp, storage, producer_v1) = setup();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let repo = WorkflowRepository::new(storage.db());
    let def = repo.create_definition(account, "billing", 1).unwrap();
    let wf_v1 = repo
        .stage_version(account, def.id, producer_v1, "BillingV1", 2)
        .unwrap();
    repo.finish_version(account, wf_v1.target.workflow_version_id, true, 3)
        .unwrap();

    let (caller, _) = workers
        .create_worker(account, "wf-caller", RequestId::generate(), 4, 1_000_000)
        .unwrap();
    let caller_v1 = staging(&storage, caller.id);
    let binding = repo
        .prepare_binding(
            account,
            caller_v1,
            "BILLING",
            def.id,
            "BillingV1",
            None,
            None,
            Vec::new(),
            5,
        )
        .unwrap();
    storage
        .db()
        .with_immediate(|tx| {
            bindings::insert_workflow_bindings(tx, caller_v1, std::slice::from_ref(&binding))
        })
        .unwrap();

    let producer_worker_id = wf_v1.target.worker_id;
    let producer_v2 = staging(&storage, producer_worker_id);
    workers.begin_validation(producer_v2).unwrap();
    workers.mark_ready(producer_v2, 6).unwrap();
    let wf_v2 = repo
        .stage_version(account, def.id, producer_v2, "BillingV2", 7)
        .unwrap();
    assert_eq!(
        repo.finish_version(account, wf_v2.target.workflow_version_id, true, 8)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceReferenced
    );
}

#[test]
fn workflow_binding_namespace_hash_and_catalog_reachability() {
    let (_tmp, storage, version) = setup();
    let repo = WorkflowRepository::new(storage.db());
    let account = storage.identity().instance_id;
    let definition = ready(&storage, version);
    let target_worker = repo
        .version(account, definition.current_version_id.unwrap())
        .unwrap()
        .target
        .worker_id;
    let workers = WorkerRepository::new(storage.db());
    let caller_worker = workers
        .create_worker(
            account,
            "workflow-caller",
            RequestId::generate(),
            1,
            1_000_000,
        )
        .unwrap()
        .0;
    assert_ne!(caller_worker.id, target_worker);
    let caller = staging(&storage, caller_worker.id);
    let binding = repo
        .prepare_binding(
            account,
            caller,
            "ORDERS",
            definition.id,
            "Orders",
            None,
            None,
            Vec::new(),
            1,
        )
        .unwrap();
    assert_eq!(binding.descriptor.class_name, "Orders");
    let mut other_class = binding.descriptor.clone();
    other_class.class_name = "Other".into();
    assert_ne!(other_class.sha256().unwrap(), binding.descriptor_sha256);
    assert_eq!(
        repo.prepare_binding(
            account,
            caller,
            "OTHER_CLASS",
            definition.id,
            "Other",
            None,
            None,
            Vec::new(),
            1,
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowNotReady
    );
    assert!(
        repo.prepare_binding(
            account,
            caller,
            "__PRIVATE",
            definition.id,
            "Orders",
            None,
            None,
            Vec::new(),
            1
        )
        .is_err()
    );
    storage
        .db()
        .with_immediate(|tx| {
            bindings::insert_workflow_bindings(tx, caller, std::slice::from_ref(&binding))
        })
        .unwrap();
    assert_eq!(
        storage
            .db()
            .with_read(|conn| bindings::read_workflow_bindings(conn, caller))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo.delete(account, definition.id, 2).unwrap_err().code(),
        ErrorCode::WorkflowReferenced
    );
    assert!(
        repo.authorize_binding(
            binding.descriptor.binding_id,
            caller,
            &binding.descriptor_sha256
        )
        .is_err()
    );
    storage
        .db()
        .with_immediate(|tx| {
            assert!(
                tx.execute(
                    "INSERT INTO version_vars VALUES(?1,'ORDERS',X'6E756C6C')",
                    [caller]
                )
                .is_err()
            );
            assert!(
                tx.execute(
                    "UPDATE workflow_bindings SET name='OTHER' WHERE id=?1",
                    [binding.descriptor.binding_id]
                )
                .is_err()
            );
            Ok(())
        })
        .unwrap();
    workers.begin_validation(caller).unwrap();
    workers.mark_ready(caller, 2).unwrap();
    repo.authorize_binding(
        binding.descriptor.binding_id,
        caller,
        &binding.descriptor_sha256,
    )
    .unwrap();
    assert_eq!(
        repo.authorize_binding(binding.descriptor.binding_id, caller, &[9; 32])
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowBindingStale
    );
    assert_eq!(
        repo.authorize_binding(
            binding.descriptor.binding_id,
            version,
            &binding.descriptor_sha256
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowBindingStale
    );
    repo.rename(account, definition.id, "same-binding", 3)
        .unwrap();
    repo.authorize_binding(
        binding.descriptor.binding_id,
        caller,
        &binding.descriptor_sha256,
    )
    .unwrap();
    workers
        .delete_worker(
            account,
            caller_worker.id,
            &[caller],
            RequestId::generate(),
            4,
        )
        .unwrap();
    assert_eq!(
        repo.authorize_binding(
            binding.descriptor.binding_id,
            caller,
            &binding.descriptor_sha256
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowBindingStale
    );
    repo.verify_catalog().unwrap();
    repo.delete(account, definition.id, 5).unwrap();
    repo.verify_catalog().unwrap();
    storage.db().migrate(&SystemClock).unwrap();
}

#[test]
fn workflow_rejection_does_not_replace_current_version_or_enable_unvalidated_definition() {
    let (_tmp, storage, version) = setup();
    let repo = WorkflowRepository::new(storage.db());
    let account = storage.identity().instance_id;
    let definition = repo.create_definition(account, "bad", 0).unwrap();
    let version = repo
        .stage_version(account, definition.id, version, "Missing", 1)
        .unwrap();
    assert_eq!(
        repo.delete(account, definition.id, 1).unwrap_err().code(),
        ErrorCode::WorkflowReferenced
    );
    repo.finish_version(account, version.target.workflow_version_id, false, 2)
        .unwrap();
    assert_eq!(
        repo.reserve_instance(
            account,
            definition.id,
            WorkflowOperationId::generate(),
            None,
            &WorkflowsConfig::default(),
            3
        )
        .unwrap_err()
        .code(),
        ErrorCode::WorkflowNotReady
    );
    assert!(
        repo.finish_version(account, version.target.workflow_version_id, true, 3)
            .is_err()
    );
    assert_eq!(repo.retire_unused_versions(1, 4).unwrap(), 1);
    repo.delete(account, definition.id, 5).unwrap();
}

#[test]
fn deleting_workflow_owner_leaves_an_inactive_valid_definition() {
    let (_temp, storage, version) = setup();
    let repository = WorkflowRepository::new(storage.db());
    let account = storage.identity().instance_id;
    let definition = ready(&storage, version);
    let target = repository
        .version(account, definition.current_version_id.unwrap())
        .unwrap()
        .target;
    WorkerRepository::new(storage.db())
        .delete_worker(
            account,
            target.worker_id,
            &[version],
            RequestId::generate(),
            4,
        )
        .unwrap();
    let inactive = repository.definition(account, definition.id).unwrap();
    assert_eq!(inactive.availability, ResourceAvailability::Unavailable);
    assert_eq!(
        inactive.availability_code.as_deref(),
        Some("WORKER_DELETED")
    );
    assert_eq!(
        repository
            .reserve_instance(
                account,
                definition.id,
                WorkflowOperationId::generate(),
                Some("new"),
                &WorkflowsConfig::default(),
                5
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNotReady
    );
    repository.verify_catalog().unwrap();
    storage.db().migrate(&SystemClock).unwrap();
    let replacement = WorkerRepository::new(storage.db())
        .create_worker(
            account,
            "replacement-workflow-owner",
            RequestId::generate(),
            5,
            1_000_000,
        )
        .unwrap()
        .0;
    let replacement_version = staging(&storage, replacement.id);
    let workers = WorkerRepository::new(storage.db());
    workers.begin_validation(replacement_version).unwrap();
    workers.mark_ready(replacement_version, 6).unwrap();
    let rebound = repository
        .stage_version(account, definition.id, replacement_version, "Orders", 7)
        .unwrap();
    repository
        .finish_version(account, rebound.target.workflow_version_id, true, 8)
        .unwrap();
    repository.verify_catalog().unwrap();
    assert_eq!(
        repository
            .definition(account, definition.id)
            .unwrap()
            .availability,
        ResourceAvailability::Healthy
    );
    repository
        .begin_definition_delete(account, &definition.name, 9)
        .unwrap();
    workers
        .delete_worker(
            account,
            replacement.id,
            &[replacement_version],
            RequestId::generate(),
            10,
        )
        .unwrap();
    repository.verify_catalog().unwrap();
    storage.db().migrate(&SystemClock).unwrap();
    repository.delete(account, definition.id, 11).unwrap();
    repository.verify_catalog().unwrap();
}

#[test]
fn cross_script_workflow_binding_blocks_non_force_delete_and_fails_closed_after_force_delete() {
    use crate::worker_repository::NewVersionProducts;
    use std::collections::BTreeMap;

    let (_temp, storage, _) = setup();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let repository = WorkflowRepository::new(storage.db());

    let producer = workers
        .create_worker(account, "wf-producer", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let caller = workers
        .create_worker(account, "wf-caller", RequestId::generate(), 2, 1_000_000)
        .unwrap()
        .0;
    let producer_v1 = staging(&storage, producer.id);
    workers.begin_validation(producer_v1).unwrap();
    workers.mark_ready(producer_v1, 3).unwrap();
    let definition = repository
        .create_definition(account, "cross-orders", 4)
        .unwrap();
    let wf_v1 = repository
        .stage_version(account, definition.id, producer_v1, "OrderFlow", 5)
        .unwrap();
    repository
        .finish_version(account, wf_v1.target.workflow_version_id, true, 6)
        .unwrap();

    // Caller binds the producer's ready Workflow definition cross-script (no reservation).
    let caller_v1 = VersionId::generate();
    let binding = repository
        .prepare_binding(
            account,
            caller_v1,
            "ORDERS",
            definition.id,
            "OrderFlow",
            None,
            None,
            Vec::new(),
            7,
        )
        .unwrap();
    workers
        .insert_staging_version(
            &NewVersion {
                id: caller_v1,
                instance_id: account,
                worker_id: caller.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([11; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [12; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 8,
            },
            &NewVersionProducts {
                workflow_bindings: std::slice::from_ref(&binding),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(caller_v1).unwrap();
    workers.mark_ready(caller_v1, 9).unwrap();

    // Cross-script binding authorizes cleanly while producer is live.
    let (resolved_instance, authorized) = repository
        .authorize_binding(
            binding.descriptor.binding_id,
            caller_v1,
            &binding.descriptor_sha256,
        )
        .unwrap();
    assert_eq!(resolved_instance, account);
    assert_eq!(authorized.descriptor.definition_id, definition.id);

    // Non-force delete of producer Worker is blocked by caller's cross-script Workflow binding.
    assert_eq!(
        workers
            .delete_worker(
                account,
                producer.id,
                &[producer_v1],
                RequestId::generate(),
                10
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowReferenced
    );

    // Force-delete of producer Worker succeeds and immediately fences caller authorization & new binds.
    let force_req = RequestId::generate();
    workers
        .begin_force_delete(account, producer.id, force_req, 11)
        .unwrap();
    workers
        .finish_force_delete(account, producer.id, &[producer_v1], force_req, 12)
        .unwrap();
    repository.verify_catalog().unwrap();
    assert_eq!(
        repository
            .authorize_binding(
                binding.descriptor.binding_id,
                caller_v1,
                &binding.descriptor_sha256,
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowBindingStale
    );
    assert_eq!(
        repository
            .prepare_binding(
                account,
                VersionId::generate(),
                "ORDERS",
                definition.id,
                "OrderFlow",
                None,
                None,
                Vec::new(),
                13,
            )
            .unwrap_err()
            .code(),
        ErrorCode::WorkflowNotReady
    );
}
