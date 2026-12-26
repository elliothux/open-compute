use super::*;
use crate::PlatformStorage;
use crate::catalog_page::CatalogCursorValue;
use crate::worker_repository::{
    EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind, WorkerRepository,
};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::DataConfig;
use std::collections::BTreeMap;

fn open_storage() -> (tempfile::TempDir, PlatformStorage) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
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
    (temp, storage)
}

#[test]
fn list_pagination_exact_id_and_invalid_cursor_are_exact() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let repo = QueueRepository::new(storage.db());
    let first_id = QueueId::generate();
    let second_id = QueueId::generate();
    repo.insert_creating(instance, first_id, "alpha", QueueConfig::default(), 1)
        .unwrap();
    repo.insert_creating(instance, second_id, "beta", QueueConfig::default(), 2)
        .unwrap();

    let page = repo
        .list(
            instance,
            None,
            None,
            CatalogSort::CreatedAt,
            CatalogDirection::Asc,
            None,
            1,
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(page.next_cursor.is_some());

    let search = first_id.to_string();
    let exact = repo
        .list(
            instance,
            Some(&search),
            None,
            CatalogSort::CreatedAt,
            CatalogDirection::Asc,
            None,
            10,
        )
        .unwrap();
    assert_eq!(exact.items.len(), 1);
    assert_eq!(exact.items[0].id, first_id);

    let mismatched = CatalogCursor {
        sort: CatalogSort::Name,
        direction: CatalogDirection::Asc,
        value: CatalogCursorValue::Text("alpha".into()),
        id: first_id.to_string(),
    };
    assert_eq!(
        repo.list(
            instance,
            None,
            None,
            CatalogSort::UpdatedAt,
            CatalogDirection::Desc,
            Some(mismatched),
            10,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ConfigInvalid
    );
}

#[test]
fn idempotency_conflicts_and_rename_conflict_fail_closed() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let repo = QueueRepository::new(storage.db());
    let q1 = QueueId::generate();
    let q2 = QueueId::generate();
    repo.insert_creating(instance, q1, "one", QueueConfig::default(), 1)
        .unwrap();
    repo.mark_ready(instance, q1, 2).unwrap();
    repo.insert_creating(instance, q2, "two", QueueConfig::default(), 3)
        .unwrap();
    repo.mark_ready(instance, q2, 4).unwrap();
    assert_eq!(
        repo.rename(instance, q2, "one", RequestId::generate(), 5)
            .unwrap_err()
            .code(),
        ErrorCode::QueueNameConflict
    );
    assert_eq!(
        repo.set_delivery_paused(instance, QueueId::generate(), true, 6)
            .unwrap_err()
            .code(),
        ErrorCode::QueueNotReady
    );

    let fp = [5_u8; 32];
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO control_idempotency
                 (scope, idempotency_key, fingerprint_key_id, request_fingerprint,
                  response_json, state, created_at_ms, expires_at_ms, queue_id)
                 VALUES
                 ('queue.create', 'bad-create', 'k1', ?1, NULL, 'failed', 1, 100, ?2),
                 ('queue.patch:x', 'null-run', 'k1', ?1, NULL, 'running', 1, 100, ?2),
                 ('queue.patch:x', 'bad-state', 'k1', ?1, NULL, 'failed', 1, 100, ?2)",
                params![fp.as_slice(), q1],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        repo.reserve_create(
            instance,
            QueueId::generate(),
            "three",
            QueueConfig::default(),
            "bad-create",
            "k1",
            &fp,
            2,
            100,
            10,
        )
        .unwrap_err()
        .code(),
        ErrorCode::QueueInvariantViolation
    );
    assert_eq!(
        repo.reserve_mutation(
            instance,
            "queue.patch:x",
            "null-run",
            "k1",
            &fp,
            q1,
            b"{}",
            2,
            100
        )
        .unwrap_err()
        .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        repo.reserve_mutation(
            instance,
            "queue.patch:x",
            "bad-state",
            "k1",
            &fp,
            q1,
            b"{}",
            2,
            100,
        )
        .unwrap_err()
        .code(),
        ErrorCode::QueueInvariantViolation
    );
}

#[test]
fn version_bindings_and_authorize_availability_guards() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let repo = QueueRepository::new(storage.db());
    let queue_id = QueueId::generate();
    let queue = repo
        .insert_creating(instance, queue_id, "jobs", QueueConfig::default(), 1)
        .unwrap();
    repo.mark_ready(instance, queue_id, 2).unwrap();

    let workers = WorkerRepository::new(storage.db());
    let request = RequestId::generate();
    let (worker, _) = workers
        .create_worker(instance, "producer", request, 3, 1_000_000)
        .unwrap();
    let version = VersionId::generate();
    let binding = NewQueueProducerBinding {
        id: BindingId::generate(),
        name: "JOBS".into(),
        queue_id,
        queue_lifecycle_generation: queue.lifecycle_generation,
        capability_version: QUEUE_PRODUCER_CAPABILITY_VERSION,
        descriptor_sha256: [8_u8; 32],
    };
    workers
        .insert_staging_version(
            &NewVersion {
                id: version,
                instance_id: instance,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some([1_u8; 32]),
                artifact_size: Some(12),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".into()),
                worker_code_sha256: [2_u8; 32],
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: BTreeMap::new(),
                secrets: BTreeMap::new(),
                request_id: request,
                now_ms: 4,
            },
            &NewVersionProducts {
                queue_bindings: std::slice::from_ref(&binding),
                ..NewVersionProducts::default()
            },
            1_000_000,
        )
        .unwrap();
    workers.begin_validation(version).unwrap();
    workers.mark_ready(version, 5).unwrap();
    let bound = repo.version_bindings(version).unwrap();
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].queue_id, queue_id);

    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "UPDATE queues SET state = 'ready', availability = 'degraded',
                        availability_code = 'QUEUE_STORAGE_UNAVAILABLE' WHERE id = ?1",
                [queue_id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        repo.authorize(binding.id, version, &binding.descriptor_sha256)
            .unwrap_err()
            .code(),
        ErrorCode::QueueStorageUnavailable
    );

    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch("DROP TRIGGER queues_delete_referrer_guard;")
                .unwrap();
            tx.execute(
                "UPDATE queues SET state = 'deleting', availability = 'degraded',
                        availability_code = 'QUEUE_DELETE_PENDING' WHERE id = ?1",
                [queue_id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        repo.authorize(binding.id, version, &binding.descriptor_sha256)
            .unwrap_err()
            .code(),
        ErrorCode::QueueNotReady
    );
}

#[test]
fn trigger_errors_map_to_expected_queue_codes() {
    let (_temp, storage) = open_storage();
    let instance = storage.identity().instance_id;
    let repo = QueueRepository::new(storage.db());
    let queue_id = QueueId::generate();
    repo.insert_creating(instance, queue_id, "jobs", QueueConfig::default(), 1)
        .unwrap();
    repo.mark_ready(instance, queue_id, 2).unwrap();
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER fail_idem_ins BEFORE INSERT ON control_idempotency
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;
                 CREATE TRIGGER fail_queue_ref BEFORE UPDATE ON queues
                 BEGIN SELECT RAISE(ABORT, 'referenced'); END;",
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    let fp = [3_u8; 32];
    assert_eq!(
        repo.reserve_create(
            instance,
            QueueId::generate(),
            "other",
            QueueConfig::default(),
            "k-create",
            "k1",
            &fp,
            3,
            100,
            10,
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );
    assert_eq!(
        repo.reserve_mutation(
            instance,
            "queue.patch:x",
            "k-mut",
            "k1",
            &fp,
            queue_id,
            b"{}",
            3,
            100
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );
    assert_eq!(
        repo.begin_delete(instance, queue_id, 1, 4)
            .unwrap_err()
            .code(),
        ErrorCode::QueueReferenced
    );
    storage
        .db()
        .with_immediate(|tx| {
            tx.execute_batch(
                "DROP TRIGGER fail_queue_ref;
                 CREATE TRIGGER fail_queue_upd BEFORE UPDATE ON queues
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(
        repo.rename(instance, queue_id, "renamed", RequestId::generate(), 5)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
    assert_eq!(
        repo.begin_delete(instance, queue_id, 1, 6)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
}

#[test]
fn missing_tables_and_empty_instance_map_to_queue_errors() {
    let temp = tempfile::tempdir().unwrap();
    let db = ControlDb::open(&temp.path().join("minimal.sqlite"), 100).unwrap();
    db.with_immediate(|tx| {
        tx.execute_batch("CREATE TABLE instance_identity (instance_id TEXT NOT NULL);")
            .unwrap();
        Ok(())
    })
    .unwrap();
    let repo = QueueRepository::new(&db);
    assert_eq!(
        repo.list_running_mutations(10).unwrap_err().code(),
        ErrorCode::QueueInvariantViolation
    );
    let instance = InstanceId::generate();
    db.with_immediate(|tx| {
        tx.execute(
            "INSERT INTO instance_identity (instance_id) VALUES (?1)",
            [instance],
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert_missing_queue_table_errors(repo, instance);
    db.with_immediate(|tx| {
        tx.execute_batch(
            "CREATE TABLE control_idempotency (
                scope TEXT, idempotency_key TEXT, request_fingerprint BLOB,
                response_json BLOB, state TEXT
            );",
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(
        repo.reserve_create(
            instance,
            QueueId::generate(),
            "q",
            QueueConfig::default(),
            "k",
            "k1",
            &[9_u8; 32],
            1,
            10,
            5,
        )
        .unwrap_err()
        .code(),
        ErrorCode::Internal
    );
}

fn assert_missing_queue_table_errors(repo: QueueRepository<'_>, instance: InstanceId) {
    let queue_id = QueueId::generate();
    let fp = [9_u8; 32];
    let mutation = RunningQueueMutation {
        instance_id: instance,
        scope: "queue.patch:x".into(),
        idempotency_key: "k".into(),
        request_fingerprint: fp,
        queue_id,
        intent_json: b"{}".to_vec(),
    };
    let queue = QueueRecord {
        id: queue_id,
        instance_id: instance,
        name: "q".into(),
        state: QueueState::Creating,
        availability: QueueAvailability::Degraded,
        availability_code: None,
        lifecycle_generation: 1,
        config_generation: 1,
        delivery_paused: false,
        config: QueueConfig::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        deleted_at_ms: None,
    };
    assert_missing_queue_read_errors(repo, instance, queue_id, &fp);
    assert_missing_queue_write_errors(repo, instance, queue_id, &fp, &mutation, &queue);
}

fn assert_missing_queue_read_errors(
    repo: QueueRepository<'_>,
    instance: InstanceId,
    queue_id: QueueId,
    fp: &[u8; 32],
) {
    let internal_codes = [
        repo.list(
            instance,
            None,
            None,
            CatalogSort::Name,
            CatalogDirection::Asc,
            None,
            10,
        )
        .unwrap_err()
        .code(),
        repo.list_instance(instance).unwrap_err().code(),
        repo.list_reconcile(10).unwrap_err().code(),
        repo.active_producer_names(instance, queue_id)
            .unwrap_err()
            .code(),
        repo.list_running_mutations(10).unwrap_err().code(),
    ];
    for code in internal_codes {
        assert_eq!(code, ErrorCode::Internal);
    }
    assert_eq!(
        repo.authorize(BindingId::generate(), VersionId::generate(), fp)
            .unwrap_err()
            .code(),
        ErrorCode::QueueInvariantViolation
    );
}

fn assert_missing_queue_write_errors(
    repo: QueueRepository<'_>,
    instance: InstanceId,
    queue_id: QueueId,
    fp: &[u8; 32],
    mutation: &RunningQueueMutation,
    queue: &QueueRecord,
) {
    let internal_codes = [
        repo.reserve_create(
            instance,
            queue_id,
            "q",
            QueueConfig::default(),
            "k",
            "k1",
            fp,
            1,
            10,
            5,
        )
        .unwrap_err()
        .code(),
        repo.set_delivery_paused(instance, queue_id, true, 1)
            .unwrap_err()
            .code(),
        repo.reserve_mutation(
            instance,
            "queue.patch:x",
            "k",
            "k1",
            fp,
            queue_id,
            b"{}",
            1,
            10,
        )
        .unwrap_err()
        .code(),
        repo.replace_mutation_intent(mutation, b"{}")
            .unwrap_err()
            .code(),
        repo.complete_reconciled_create(queue, b"{}")
            .unwrap_err()
            .code(),
        repo.mark_ready(instance, queue_id, 1).unwrap_err().code(),
        repo.write_config_pending(instance, queue_id, 1, QueueConfig::default(), 1)
            .unwrap_err()
            .code(),
        repo.mark_config_healthy(instance, queue_id, 1, RequestId::generate(), 1)
            .unwrap_err()
            .code(),
        repo.begin_delete(instance, queue_id, 1, 1)
            .unwrap_err()
            .code(),
        repo.mark_tombstoned(instance, queue_id, RequestId::generate(), 1)
            .unwrap_err()
            .code(),
    ];
    for code in internal_codes {
        assert_eq!(code, ErrorCode::Internal);
    }
}
