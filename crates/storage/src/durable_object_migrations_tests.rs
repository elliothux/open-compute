use super::*;
use crate::worker_repository::EffectiveResourceLimits;
use crate::worker_repository::{NewVersion, WorkerRepository};
use open_compute_core::config::DataConfig;
use open_compute_core::{ErrorCode, RequestId, SystemClock};
use std::collections::BTreeMap;
use std::path::Path;

fn storage_config(root: &Path) -> DataConfig {
    DataConfig {
        path: root.to_path_buf(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

fn insert_validating_version(
    storage: &PlatformStorage,
    instance_id: InstanceId,
    worker_id: WorkerId,
    now_ms: i64,
) -> VersionId {
    let version_id = VersionId::generate();
    let workers = WorkerRepository::new(storage.db());
    workers
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id,
                worker_id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([7; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [8; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms,
            },
            &crate::worker_repository::NewVersionProducts::default(),
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(version_id).unwrap();
    version_id
}

fn create_plan() -> DurableObjectMigrationPlan {
    DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    }
}

#[test]
fn migration_plan_fingerprint_rejects_every_ambiguous_declaration() {
    let valid = create_plan();
    assert_eq!(valid.fingerprint().unwrap(), valid.fingerprint().unwrap());
    let mut changed = valid.clone();
    changed.declarative = true;
    assert_ne!(valid.fingerprint().unwrap(), changed.fingerprint().unwrap());

    let invalid_plans = [
        DurableObjectMigrationPlan {
            new_tag: String::new(),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_tag: "x".repeat(129),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            old_tag: Some(String::new()),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            old_tag: Some("x".repeat(129)),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["Class".to_owned(); 65],
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            renamed_classes: vec![
                DurableObjectClassRename {
                    from: "Before".to_owned(),
                    to: "After".to_owned(),
                };
                65
            ],
            new_sqlite_classes: Vec::new(),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            deleted_classes: vec!["Class".to_owned(); 65],
            new_sqlite_classes: Vec::new(),
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["bad-name".to_owned()],
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["Duplicate".to_owned(), "Duplicate".to_owned()],
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: Vec::new(),
            renamed_classes: vec![DurableObjectClassRename {
                from: "Same".to_owned(),
                to: "Same".to_owned(),
            }],
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["Target".to_owned()],
            renamed_classes: vec![DurableObjectClassRename {
                from: "Source".to_owned(),
                to: "Target".to_owned(),
            }],
            ..valid.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: Vec::new(),
            deleted_classes: vec!["Deleted".to_owned(), "Deleted".to_owned()],
            ..valid
        },
    ];
    for plan in invalid_plans {
        assert!(plan.fingerprint().is_err());
    }
}

#[test]
fn worker_migrations_publish_rename_retire_and_rollback_namespaces() {
    let temp = tempfile::tempdir().unwrap();
    let storage =
        PlatformStorage::bootstrap(&storage_config(&temp.path().join("data")), &SystemClock)
            .unwrap();
    let account = storage.identity().instance_id;
    let (worker, _) = WorkerRepository::new(storage.db())
        .create_worker(account, "migration-worker", RequestId::generate(), 100, 100)
        .unwrap();
    let repository = DurableObjectRepository::new(&storage);
    let create = create_plan();
    assert_eq!(
        repository
            .prepare_worker_migration(account, worker.id, &create, 101)
            .unwrap(),
        DurableObjectMigrationPreparation::Pending
    );
    assert!(repository.list_namespaces(account).unwrap().is_empty());
    let pending = repository
        .namespace_for_worker_upload(account, worker.id, "Counter", Some("v1"))
        .unwrap();
    assert!(
        repository
            .namespace_for_worker_upload(account, worker.id, "Counter", None)
            .is_err()
    );
    let version_v1 = insert_validating_version(&storage, account, worker.id, 102);
    WorkerRepository::new(storage.db())
        .mark_ready_with_durable_object_migration(version_v1, worker.id, &create, 102)
        .unwrap();
    let head = repository
        .current_worker_migration(worker.id)
        .unwrap()
        .unwrap();
    assert_eq!(head.tag, "v1");
    assert_eq!(head.old_tag, None);
    assert_eq!(head.version_id, version_v1);
    assert_eq!(head.plan_sha256, create.fingerprint().unwrap());
    assert_eq!(repository.list_namespaces(account).unwrap().len(), 1);
    let illegal_rename = storage
        .db()
        .with_immediate(|tx| {
            Ok(tx
                .execute(
                    "UPDATE do_namespaces SET class_name = 'Corrupt' WHERE resource_id = ?1",
                    [pending.resource.id],
                )
                .is_err())
        })
        .unwrap();
    assert!(illegal_rename);

    let declarative = DurableObjectMigrationPlan {
        declarative: true,
        old_tag: Some("v1".to_owned()),
        new_tag: "exports-v2".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned(), "Another".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, worker.id, &declarative, 103)
        .unwrap();
    let version_v2 = insert_validating_version(&storage, account, worker.id, 104);
    WorkerRepository::new(storage.db())
        .mark_ready_with_durable_object_migration(version_v2, worker.id, &declarative, 104)
        .unwrap();
    assert_eq!(
        repository
            .current_worker_migration(worker.id)
            .unwrap()
            .unwrap()
            .old_tag
            .as_deref(),
        Some("v1")
    );
    assert_eq!(repository.list_namespaces(account).unwrap().len(), 2);

    let rename = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("exports-v2".to_owned()),
        new_tag: "v3".to_owned(),
        new_sqlite_classes: Vec::new(),
        renamed_classes: vec![DurableObjectClassRename {
            from: "Counter".to_owned(),
            to: "RenamedCounter".to_owned(),
        }],
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, worker.id, &rename, 105)
        .unwrap();
    let renamed = repository
        .namespace_for_worker_upload(account, worker.id, "RenamedCounter", Some("v3"))
        .unwrap();
    assert_eq!(renamed.resource.id, pending.resource.id);
    let version_v3 = insert_validating_version(&storage, account, worker.id, 106);
    WorkerRepository::new(storage.db())
        .mark_ready_with_durable_object_migration(version_v3, worker.id, &rename, 106)
        .unwrap();

    let failed = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v3".to_owned()),
        new_tag: "v4-failed".to_owned(),
        new_sqlite_classes: vec!["Temporary".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, worker.id, &failed, 107)
        .unwrap();
    repository
        .rollback_worker_migration(worker.id, "v4-failed", 108)
        .unwrap();
    assert!(
        repository
            .namespace_for_worker_upload(account, worker.id, "Temporary", Some("v4-failed"))
            .is_err()
    );

    let delete = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v3".to_owned()),
        new_tag: "v4".to_owned(),
        new_sqlite_classes: Vec::new(),
        renamed_classes: Vec::new(),
        deleted_classes: vec!["RenamedCounter".to_owned()],
    };
    repository
        .prepare_worker_migration(account, worker.id, &delete, 109)
        .unwrap();
    let version_v4 = insert_validating_version(&storage, account, worker.id, 110);
    WorkerRepository::new(storage.db())
        .mark_ready_with_durable_object_migration(version_v4, worker.id, &delete, 110)
        .unwrap();
    assert_eq!(repository.list_namespaces(account).unwrap().len(), 1);
    assert_eq!(
        repository
            .get_namespace(account, pending.resource.id)
            .unwrap()
            .namespace_storage_key,
        pending.namespace_storage_key
    );
}

#[test]
fn version_ready_and_migration_publish_are_atomic_across_failure_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let (worker, _) = WorkerRepository::new(storage.db())
        .create_worker(account, "atomic-migration", RequestId::generate(), 100, 100)
        .unwrap();
    let plan = create_plan();
    DurableObjectRepository::new(&storage)
        .prepare_worker_migration(account, worker.id, &plan, 101)
        .unwrap();
    let version = insert_validating_version(&storage, account, worker.id, 102);
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fail_do_migration_publish
                 BEFORE INSERT ON worker_do_migrations
                 BEGIN
                   SELECT RAISE(ABORT, 'forced Durable Object migration publish failure');
                 END;",
            )
            .map_err(|_| PlatformError::new(ErrorCode::Internal, "test trigger failed"))?;
            Ok(())
        })
        .unwrap();

    assert!(
        WorkerRepository::new(storage.db())
            .mark_ready_with_durable_object_migration(version, worker.id, &plan, 103)
            .is_err()
    );
    assert_eq!(
        WorkerRepository::new(storage.db())
            .get_worker_version(account, worker.id, version)
            .unwrap()
            .state,
        crate::worker_repository::VersionState::Validating
    );
    assert!(
        DurableObjectRepository::new(&storage)
            .current_worker_migration(worker.id)
            .unwrap()
            .is_none()
    );
    assert!(
        DurableObjectRepository::new(&storage)
            .list_namespaces(account)
            .unwrap()
            .is_empty()
    );
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch("DROP TRIGGER fail_do_migration_publish;")
                .map_err(|_| PlatformError::new(ErrorCode::Internal, "test trigger failed"))?;
            Ok(())
        })
        .unwrap();
    drop(storage);

    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    assert_eq!(
        WorkerRepository::new(storage.db())
            .get_worker_version(account, worker.id, version)
            .unwrap()
            .state,
        crate::worker_repository::VersionState::Validating
    );
    assert!(
        DurableObjectRepository::new(&storage)
            .current_worker_migration(worker.id)
            .unwrap()
            .is_none()
    );
    assert!(
        DurableObjectRepository::new(&storage)
            .namespace_for_worker_upload(account, worker.id, "Counter", Some("v1"))
            .is_ok()
    );
    WorkerRepository::new(storage.db())
        .mark_ready_with_durable_object_migration(version, worker.id, &plan, 104)
        .unwrap();
    drop(storage);

    let storage = PlatformStorage::bootstrap(&storage_config(&root), &SystemClock).unwrap();
    let ready = WorkerRepository::new(storage.db())
        .get_worker_version(account, worker.id, version)
        .unwrap();
    assert_eq!(ready.state, crate::worker_repository::VersionState::Ready);
    let repository = DurableObjectRepository::new(&storage);
    let head = repository
        .current_worker_migration(worker.id)
        .unwrap()
        .unwrap();
    assert_eq!(head.version_id, version);
    assert_eq!(head.plan_sha256, plan.fingerprint().unwrap());
    assert_eq!(repository.list_namespaces(account).unwrap().len(), 1);
    let history_is_immutable = storage
        .db()
        .with_immediate(|tx| {
            let update_rejected = tx
                .execute(
                    "UPDATE worker_do_migrations SET plan_sha256 = zeroblob(32)
                     WHERE worker_id = ?1 AND tag = ?2",
                    rusqlite::params![worker.id, plan.new_tag],
                )
                .is_err();
            let delete_rejected = tx
                .execute(
                    "DELETE FROM worker_do_migrations WHERE worker_id = ?1 AND tag = ?2",
                    rusqlite::params![worker.id, plan.new_tag],
                )
                .is_err();
            Ok(update_rejected && delete_rejected)
        })
        .unwrap();
    assert!(history_is_immutable);

    let second_version = insert_validating_version(&storage, account, worker.id, 105);
    let validating_version_cannot_publish = storage
        .db()
        .with_immediate(|tx| {
            Ok(tx
                .execute(
                    "INSERT INTO worker_do_migrations
                     (worker_id, tag, plan_sha256, version_id, created_at_ms)
                     VALUES (?1, 'invalid-v2', zeroblob(32), ?2, 105)",
                    rusqlite::params![worker.id, second_version],
                )
                .is_err())
        })
        .unwrap();
    assert!(validating_version_cannot_publish);
    assert_eq!(
        repository
            .validate_worker_migration_version(worker.id, second_version, &plan)
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        WorkerRepository::new(storage.db())
            .mark_ready_with_durable_object_migration(second_version, worker.id, &plan, 106)
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        WorkerRepository::new(storage.db())
            .get_worker_version(account, worker.id, second_version)
            .unwrap()
            .state,
        crate::worker_repository::VersionState::Validating
    );
    assert_eq!(
        repository
            .current_worker_migration(worker.id)
            .unwrap()
            .unwrap()
            .version_id,
        version
    );

    let conflicting_plan = DurableObjectMigrationPlan {
        new_sqlite_classes: vec!["Different".to_owned()],
        ..plan
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, worker.id, &conflicting_plan, 107)
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
}

#[test]
fn different_workers_can_migrate_the_same_class_name_without_resource_collisions() {
    let temp = tempfile::tempdir().unwrap();
    let storage =
        PlatformStorage::bootstrap(&storage_config(&temp.path().join("data")), &SystemClock)
            .unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let repository = DurableObjectRepository::new(&storage);
    let mut namespaces = Vec::new();
    for name in ["first-worker", "second-worker"] {
        let (worker, _) = workers
            .create_worker(account, name, RequestId::generate(), 100, 100)
            .unwrap();
        let create = create_plan();
        repository
            .prepare_worker_migration(account, worker.id, &create, 101)
            .unwrap();
        let namespace = repository
            .namespace_for_worker_upload(account, worker.id, "Counter", Some("v1"))
            .unwrap();
        let version = insert_validating_version(&storage, account, worker.id, 102);
        workers
            .mark_ready_with_durable_object_migration(version, worker.id, &create, 102)
            .unwrap();
        let rename = DurableObjectMigrationPlan {
            declarative: false,
            old_tag: Some("v1".to_owned()),
            new_tag: "v2".to_owned(),
            new_sqlite_classes: Vec::new(),
            deleted_classes: Vec::new(),
            renamed_classes: vec![DurableObjectClassRename {
                from: "Counter".to_owned(),
                to: "Renamed".to_owned(),
            }],
        };
        repository
            .prepare_worker_migration(account, worker.id, &rename, 103)
            .unwrap();
        let renamed = repository
            .namespace_for_worker_upload(account, worker.id, "Renamed", Some("v2"))
            .unwrap();
        assert_eq!(renamed.resource.id, namespace.resource.id);
        assert_eq!(renamed.resource.name, namespace.resource.name);
        namespaces.push(namespace.resource.id);
    }
    assert_ne!(namespaces[0], namespaces[1]);
}

#[test]
fn failed_namespace_assignment_and_rollback_preserve_worker_scoped_resources() {
    let temp = tempfile::tempdir().unwrap();
    let config = storage_config(&temp.path().join("data"));
    let hardening = open_compute_core::config::HardeningConfig {
        emergency_reserve_bytes: 1,
        max_resources_per_kind: 5,
        ..open_compute_core::config::HardeningConfig::default()
    };
    let storage =
        PlatformStorage::bootstrap_with_hardening(&config, &hardening, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let repository = DurableObjectRepository::new(&storage);
    let worker = |name| {
        workers
            .create_worker(account, name, RequestId::generate(), 100, 100)
            .unwrap()
            .0
            .id
    };
    let owner = worker("rollback-owner");
    let neighbor = worker("rollback-neighbor");
    let create = DurableObjectMigrationPlan {
        new_sqlite_classes: vec!["Counter".into(), "Occupied".into(), "Retired".into()],
        ..create_plan()
    };
    repository
        .prepare_worker_migration(account, owner, &create, 101)
        .unwrap();
    let lookup =
        |worker, class, tag| repository.namespace_for_worker_upload(account, worker, class, tag);
    let counter = lookup(owner, "Counter", Some("v1")).unwrap();
    let retired = lookup(owner, "Retired", Some("v1")).unwrap();
    let v1 = insert_validating_version(&storage, account, owner, 102);
    workers
        .mark_ready_with_durable_object_migration(v1, owner, &create, 102)
        .unwrap();
    let retire = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v1".into()),
        new_tag: "v2".into(),
        new_sqlite_classes: vec![],
        renamed_classes: vec![],
        deleted_classes: vec!["Retired".into()],
    };
    repository
        .prepare_worker_migration(account, owner, &retire, 103)
        .unwrap();
    let v2 = insert_validating_version(&storage, account, owner, 104);
    workers
        .mark_ready_with_durable_object_migration(v2, owner, &retire, 104)
        .unwrap();
    let mut next = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v2".into()),
        new_tag: "v3".into(),
        new_sqlite_classes: vec!["Retired".into(), "Fresh".into()],
        renamed_classes: vec![DurableObjectClassRename {
            from: "Counter".into(),
            to: "Occupied".into(),
        }],
        deleted_classes: vec![],
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner, &next, 105)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceNameConflict
    );
    assert!(lookup(owner, "Fresh", Some("v3")).is_err());
    assert!(lookup(owner, "Retired", Some("v3")).is_err());
    assert_eq!(
        lookup(owner, "Counter", None).unwrap().resource.id,
        counter.resource.id
    );

    let neighbor_plan = DurableObjectMigrationPlan {
        new_tag: "v3".into(),
        new_sqlite_classes: vec!["Fresh".into()],
        ..create_plan()
    };
    repository
        .prepare_worker_migration(account, neighbor, &neighbor_plan, 106)
        .unwrap();
    let neighbor_fresh = lookup(neighbor, "Fresh", Some("v3")).unwrap().resource.id;

    next.renamed_classes[0].to = "Renamed".into();
    let missing_delete = DurableObjectMigrationPlan {
        deleted_classes: vec!["Missing".into()],
        ..next.clone()
    };
    let over_quota = DurableObjectMigrationPlan {
        new_sqlite_classes: vec!["Retired".into(), "Fresh".into(), "Excess".into()],
        ..next.clone()
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner, &over_quota, 107)
            .unwrap_err()
            .code(),
        ErrorCode::QuotaExceeded
    );
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner, &missing_delete, 107)
            .unwrap_err()
            .code(),
        ErrorCode::DoNamespaceNotFound
    );
    assert!(lookup(owner, "Fresh", Some("v3")).is_err());
    assert!(lookup(owner, "Retired", Some("v3")).is_err());
    assert_eq!(
        lookup(owner, "Counter", None).unwrap().resource.id,
        counter.resource.id
    );

    for now in [107, 108] {
        repository
            .prepare_worker_migration(account, owner, &next, now)
            .unwrap();
    }
    assert_eq!(
        lookup(owner, "Retired", Some("v3")).unwrap().resource.id,
        retired.resource.id
    );
    let fresh = lookup(owner, "Fresh", Some("v3")).unwrap().resource.id;
    assert_ne!(fresh, neighbor_fresh);
    assert_eq!(
        lookup(owner, "Renamed", Some("v3")).unwrap().resource.id,
        counter.resource.id
    );

    let v3 = insert_validating_version(&storage, account, owner, 109);
    for wrong_plan in [
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["Retired".into()],
            ..next.clone()
        },
        DurableObjectMigrationPlan {
            new_sqlite_classes: vec!["Retired".into(), "Fresh".into(), "Missing".into()],
            ..next.clone()
        },
        missing_delete,
    ] {
        assert_eq!(
            workers
                .mark_ready_with_durable_object_migration(v3, owner, &wrong_plan, 110)
                .unwrap_err()
                .code(),
            ErrorCode::ResourceInvariantViolation
        );
    }
    assert_eq!(
        lookup(owner, "Fresh", Some("v3")).unwrap().resource.id,
        fresh
    );
    repository
        .rollback_worker_migration(owner, "v3", 111)
        .unwrap();
    drop(storage);

    let hardening = open_compute_core::config::HardeningConfig {
        emergency_reserve_bytes: 1,
        max_resources_per_kind: 5,
        ..open_compute_core::config::HardeningConfig::default()
    };
    let storage =
        PlatformStorage::bootstrap_with_hardening(&config, &hardening, &SystemClock).unwrap();
    let workers = WorkerRepository::new(storage.db());
    let repository = DurableObjectRepository::new(&storage);
    assert_eq!(
        workers
            .get_worker_version(account, owner, v3)
            .unwrap()
            .state,
        crate::worker_repository::VersionState::Validating
    );
    assert_eq!(
        repository
            .current_worker_migration(owner)
            .unwrap()
            .unwrap()
            .version_id,
        v2
    );
    let reused_tag = DurableObjectMigrationPlan {
        old_tag: Some("v2".into()),
        ..create
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner, &reused_tag, 112)
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        repository
            .validate_worker_migration_version(owner, v3, &reused_tag)
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    let restored = repository
        .namespace_for_worker_upload(account, owner, "Counter", None)
        .unwrap();
    assert_eq!(restored.resource.id, counter.resource.id);
    assert_eq!(
        restored.namespace_storage_key,
        counter.namespace_storage_key
    );
    let states = storage
        .db()
        .with_read(|conn| {
            let state = |id| {
                conn.query_row(
                    "SELECT r.state, n.lifecycle_state FROM resources r
                 LEFT JOIN do_namespaces n ON n.resource_id = r.id WHERE r.id = ?1",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .unwrap()
            };
            Ok([
                state(retired.resource.id),
                state(fresh),
                state(neighbor_fresh),
            ])
        })
        .unwrap();
    assert_eq!(
        states
            .each_ref()
            .map(|(resource, namespace)| (resource.as_str(), namespace.as_deref())),
        [
            ("ready", Some("retired")),
            ("tombstoned", None),
            ("ready", Some("pending"))
        ]
    );
    assert_eq!(
        repository
            .namespace_for_worker_upload(account, neighbor, "Fresh", Some("v3"))
            .unwrap()
            .resource
            .id,
        neighbor_fresh
    );
}

#[test]
fn rollback_retires_referenced_pending_namespace_instead_of_tripping_referrer_guard() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let (worker, _) = workers
        .create_worker(
            account,
            "referenced-rollback",
            RequestId::generate(),
            100,
            100,
        )
        .unwrap();
    let repository = DurableObjectRepository::new(&storage);
    let plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1-rejected".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, worker.id, &plan, 101)
        .unwrap();
    let pending = repository
        .namespace_for_worker_upload(account, worker.id, "Counter", Some("v1-rejected"))
        .unwrap();

    let version_id = VersionId::generate();
    let binding = crate::bindings::NewVersionBinding {
        id: BindingId::generate(),
        name: "COUNTER".to_owned(),
        kind: BindingKind::DoNamespace,
        resource_id: pending.resource.id,
        resource_spec_generation: pending.resource.spec_generation,
        capability_version: 1,
        permissions_json: br#"{"read":true,"write":true}"#.to_vec(),
        config_json: b"{}".to_vec(),
        descriptor_sha256: [5; 32],
    };
    workers
        .insert_staging_version(
            &NewVersion {
                id: version_id,
                instance_id: account,
                worker_id: worker.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([7; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.py".to_owned()),
                worker_code_sha256: [8; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 102,
            },
            &crate::worker_repository::NewVersionProducts {
                bindings: &[binding],
                ..crate::worker_repository::NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(version_id).unwrap();
    workers
        .mark_rejected(
            version_id,
            crate::worker_repository::VersionState::Validating,
            ErrorCode::BundleRuntimeInvalid,
            103,
        )
        .unwrap();

    repository
        .rollback_worker_migration(worker.id, "v1-rejected", 104)
        .expect("rollback must not trip resource_delete_referrer_guard");
    assert!(
        repository
            .namespace_for_worker_upload(account, worker.id, "Counter", Some("v1-rejected"))
            .is_err()
    );
    assert!(repository.list_namespaces(account).unwrap().is_empty());

    let state: (String, String, Option<String>, Option<String>) = storage
        .db()
        .with_read(|conn| {
            conn.query_row(
                "SELECT r.state, n.lifecycle_state, n.migration_tag, n.previous_class_name
                 FROM resources r JOIN do_namespaces n ON n.resource_id = r.id
                 WHERE r.id = ?1",
                [pending.resource.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|_| db_error())
        })
        .unwrap();
    assert_eq!(
        state,
        ("ready".to_owned(), "retired".to_owned(), None, None)
    );

    // A later migration can re-prepare the same class name over the retired row.
    let retry = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v2-retry".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, worker.id, &retry, 105)
        .unwrap();
    let retried = repository
        .namespace_for_worker_upload(account, worker.id, "Counter", Some("v2-retry"))
        .unwrap();
    assert_eq!(retried.resource.id, pending.resource.id);
}

#[test]
fn cross_script_binding_blocks_durable_object_class_retirement() {
    use crate::bindings::NewVersionBinding;
    use crate::worker_repository::NewVersionProducts;

    let temp = tempfile::tempdir().unwrap();
    let storage = PlatformStorage::bootstrap(&storage_config(temp.path()), &SystemClock).unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let repository = DurableObjectRepository::new(&storage);

    let owner = workers
        .create_worker(account, "do-owner", RequestId::generate(), 1, 1_000_000)
        .unwrap()
        .0;
    let caller = workers
        .create_worker(account, "do-caller", RequestId::generate(), 2, 1_000_000)
        .unwrap()
        .0;

    let v1_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, owner.id, &v1_plan, 3)
        .unwrap();
    let namespace = repository
        .namespace_for_worker_upload(account, owner.id, "Counter", Some("v1"))
        .unwrap();
    let owner_v1 = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: owner_v1,
                instance_id: account,
                worker_id: owner.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([1; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [2; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 4,
            },
            &NewVersionProducts {
                durable_object_migration: Some(&v1_plan),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(owner_v1).unwrap();
    workers
        .mark_ready_with_durable_object_migration(owner_v1, owner.id, &v1_plan, 5)
        .unwrap();

    // Caller binds owner's active DO namespace cross-script.
    let caller_v1 = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: caller_v1,
                instance_id: account,
                worker_id: caller.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([3; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [4; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 6,
            },
            &NewVersionProducts {
                bindings: &[NewVersionBinding {
                    id: BindingId::generate(),
                    name: "COUNTER".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: namespace.resource.id,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: br#"{"read":true,"write":true}"#.to_vec(),
                    config_json: br#"{}"#.to_vec(),
                    descriptor_sha256: [5; 32],
                }],
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(caller_v1).unwrap();
    workers.mark_ready(caller_v1, 7).unwrap();

    // Owner cannot prepare a migration deleting Counter while caller retains a cross-script binding.
    let delete_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v1".to_owned()),
        new_tag: "v2-delete".to_owned(),
        new_sqlite_classes: Vec::new(),
        renamed_classes: Vec::new(),
        deleted_classes: vec!["Counter".to_owned()],
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner.id, &delete_plan, 8)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceReferenced
    );

    // Deleting the caller releases the cross-script reference and allows retiring Counter.
    workers
        .delete_worker(account, caller.id, &[caller_v1], RequestId::generate(), 9)
        .unwrap();
    repository
        .prepare_worker_migration(account, owner.id, &delete_plan, 10)
        .unwrap();
    let owner_v2 = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: owner_v2,
                instance_id: account,
                worker_id: owner.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([6; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [7; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 11,
            },
            &NewVersionProducts {
                durable_object_migration: Some(&delete_plan),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(owner_v2).unwrap();
    workers
        .mark_ready_with_durable_object_migration(owner_v2, owner.id, &delete_plan, 12)
        .unwrap();
    assert!(repository.list_namespaces(account).unwrap().is_empty());
}

#[test]
fn cross_script_reference_blocks_class_rename_preparation() {
    let temp = tempfile::tempdir().unwrap();
    let storage =
        PlatformStorage::bootstrap(&storage_config(&temp.path().join("data")), &SystemClock)
            .unwrap();
    let account = storage.identity().instance_id;
    let workers = WorkerRepository::new(storage.db());
    let (owner, _) = workers
        .create_worker(account, "do-owner-rename", RequestId::generate(), 1, 1)
        .unwrap();
    let (caller, _) = workers
        .create_worker(account, "do-caller-rename", RequestId::generate(), 2, 2)
        .unwrap();
    let repository = DurableObjectRepository::new(&storage);
    let create = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: None,
        new_tag: "v1".to_owned(),
        new_sqlite_classes: vec!["Counter".to_owned()],
        renamed_classes: Vec::new(),
        deleted_classes: Vec::new(),
    };
    repository
        .prepare_worker_migration(account, owner.id, &create, 3)
        .unwrap();
    let owner_v1 = insert_validating_version(&storage, account, owner.id, 4);
    workers
        .mark_ready_with_durable_object_migration(owner_v1, owner.id, &create, 4)
        .unwrap();
    let namespace = repository
        .namespace_for_worker_upload(account, owner.id, "Counter", None)
        .unwrap();
    let caller_v1 = VersionId::generate();
    workers
        .insert_staging_version(
            &NewVersion {
                id: caller_v1,
                instance_id: account,
                worker_id: caller.id,
                content_kind: crate::worker_repository::VersionContentKind::Worker,
                artifact_sha256: Some([3; 32]),
                artifact_size: Some(1),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: [4; 32],
                compatibility_date: "2026-09-08".to_owned(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: RequestId::generate(),
                now_ms: 5,
            },
            &crate::worker_repository::NewVersionProducts {
                bindings: &[crate::bindings::NewVersionBinding {
                    id: BindingId::generate(),
                    name: "COUNTER".to_owned(),
                    kind: BindingKind::DoNamespace,
                    resource_id: namespace.resource.id,
                    resource_spec_generation: 1,
                    capability_version: 1,
                    permissions_json: br#"{"read":true,"write":true}"#.to_vec(),
                    config_json: br#"{}"#.to_vec(),
                    descriptor_sha256: [5; 32],
                }],
                ..crate::worker_repository::NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(caller_v1).unwrap();
    workers.mark_ready(caller_v1, 6).unwrap();

    let rename_plan = DurableObjectMigrationPlan {
        declarative: false,
        old_tag: Some("v1".to_owned()),
        new_tag: "v2-rename".to_owned(),
        new_sqlite_classes: Vec::new(),
        renamed_classes: vec![DurableObjectClassRename {
            from: "Counter".to_owned(),
            to: "RenamedCounter".to_owned(),
        }],
        deleted_classes: Vec::new(),
    };
    assert_eq!(
        repository
            .prepare_worker_migration(account, owner.id, &rename_plan, 7)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceReferenced
    );
    // Namespace must stay active under the original class name for live callers.
    let still_active = repository
        .namespace_for_worker_upload(account, owner.id, "Counter", None)
        .unwrap();
    assert_eq!(still_active.resource.id, namespace.resource.id);
    assert_eq!(
        repository
            .externally_referenced_classes_for_owner(owner.id)
            .unwrap(),
        vec![(namespace.resource.id, "Counter".to_owned())]
    );
}
