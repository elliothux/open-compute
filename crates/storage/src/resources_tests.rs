use super::*;
use crate::PlatformStorage;
use crate::inspect::inspect_resources;
use open_compute_core::SystemClock;
use open_compute_core::config::DataConfig;

fn storage() -> (tempfile::TempDir, PlatformStorage) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let config = DataConfig {
        path: root.clone(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    };
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    (temp, storage)
}

fn reserve<'a>(
    account_id: InstanceId,
    name: &'a str,
    key: &'a str,
    fingerprint: &'a [u8; 32],
    resource_id: ResourceId,
) -> ReserveResourceCreate<'a> {
    ReserveResourceCreate {
        instance_id: account_id,
        kind: BindingKind::KvNamespace,
        name,
        idempotency_key: key,
        fingerprint_key_id: "fingerprint-key",
        request_fingerprint: fingerprint,
        resource_id,
        driver_schema_version: 1,
        request_id: RequestId::generate(),
        now_ms: 10,
        expires_at_ms: 100,
    }
}

#[test]
fn create_replay_rename_health_delete_and_same_name_recreate() {
    let (_temp, storage) = storage();
    let account = storage.identity().instance_id;
    let repo = ResourceRepository::new(storage.db());
    let fingerprint = [7; 32];
    let first_id = ResourceId::generate();
    let input = reserve(account, "cache", "create-cache", &fingerprint, first_id);
    let first = match repo.reserve_create(&input, 1_000_000).unwrap() {
        ResourceCreateReservation::Reserved(record) => record,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(first.state, ResourceState::Creating);
    assert!(matches!(
        repo.reserve_create(&input, 1_000_000).unwrap(),
        ResourceCreateReservation::Continue(record) if record.id == first_id
    ));
    repo.mark_ready(first_id, 11).unwrap();
    let renamed = repo
        .rename(account, first_id, "renamed", RequestId::generate(), 12)
        .unwrap();
    assert_eq!(renamed.name, "renamed");
    assert_eq!(renamed.spec_generation, 1);
    assert_eq!(
        repo.set_availability(
            account,
            first_id,
            ResourceAvailability::Unavailable,
            Some("TEST_UNAVAILABLE"),
            13,
        )
        .unwrap()
        .state,
        ResourceState::Ready
    );
    repo.set_availability(account, first_id, ResourceAvailability::Healthy, None, 14)
        .unwrap();
    repo.begin_delete(account, first_id, 15).unwrap();
    repo.mark_tombstoned(account, first_id, RequestId::generate(), 16)
        .unwrap();
    assert_eq!(
        repo.get(account, first_id).unwrap().state,
        ResourceState::Tombstoned
    );

    let second_id = ResourceId::generate();
    let second_fingerprint = [8; 32];
    let second = reserve(
        account,
        "renamed",
        "create-cache-again",
        &second_fingerprint,
        second_id,
    );
    assert!(matches!(
        repo.reserve_create(&second, 1_000_000).unwrap(),
        ResourceCreateReservation::Reserved(record) if record.id == second_id
    ));
    assert_ne!(first_id, second_id);
}

#[test]
fn resource_repository_fails_closed_on_conflicts_scope_and_invalid_transitions() {
    let (_temp, storage) = storage();
    let account = storage.identity().instance_id;
    let repo = ResourceRepository::new(storage.db());
    let fingerprint = [1; 32];
    let id = ResourceId::generate();
    let input = reserve(account, "cache", "key", &fingerprint, id);
    repo.reserve_create(&input, 1_000_000).unwrap();
    assert_eq!(
        repo.reserve_create(
            &ReserveResourceCreate {
                instance_id: InstanceId::generate(),
                ..input.clone()
            },
            1_000_000,
        )
        .unwrap_err()
        .code(),
        ErrorCode::ResourceNotFound
    );
    assert_eq!(
        repo.reserve_create(
            &ReserveResourceCreate {
                request_fingerprint: &[2; 32],
                ..input.clone()
            },
            1_000_000
        )
        .unwrap_err()
        .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        repo.get(InstanceId::generate(), id).unwrap_err().code(),
        ErrorCode::ResourceNotFound
    );
    assert_eq!(
        repo.set_availability(account, id, ResourceAvailability::Unavailable, None, 11,)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
    repo.mark_ready(id, 12).unwrap();
    assert_eq!(repo.reconcile_candidates().unwrap().len(), 0);
    assert_eq!(
        repo.list(account, Some(BindingKind::KvNamespace))
            .unwrap()
            .len(),
        1
    );
    repo.complete_create(account, "key", &fingerprint, id, b"done")
        .unwrap();
    assert!(matches!(
        repo.reserve_create(&input, 1_000_000).unwrap(),
        ResourceCreateReservation::Complete(body) if body == b"done"
    ));
    assert_eq!(
        repo.complete_create(account, "key", &fingerprint, id, b"again")
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
}

#[test]
fn create_input_bounds_fail_before_persistence() {
    let (_temp, storage) = storage();
    let account = storage.identity().instance_id;
    let repo = ResourceRepository::new(storage.db());
    let fingerprint = [3; 32];

    for name in ["", "bad\nname"] {
        assert_eq!(
            repo.reserve_create(
                &reserve(
                    account,
                    name,
                    "valid-key",
                    &fingerprint,
                    ResourceId::generate(),
                ),
                1_000_000
            )
            .unwrap_err()
            .code(),
            ErrorCode::ResourceInvariantViolation
        );
    }
    for key in ["", "bad key"] {
        assert_eq!(
            repo.reserve_create(
                &reserve(
                    account,
                    "valid-name",
                    key,
                    &fingerprint,
                    ResourceId::generate(),
                ),
                1_000_000
            )
            .unwrap_err()
            .code(),
            ErrorCode::IdempotencyConflict
        );
    }
    let mut invalid_schema = reserve(
        account,
        "valid-name",
        "valid-key",
        &fingerprint,
        ResourceId::generate(),
    );
    invalid_schema.driver_schema_version = 0;
    assert_eq!(
        repo.reserve_create(&invalid_schema, 1_000_000)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
}

#[test]
fn read_only_inspection_lists_only_secret_free_resource_health() {
    let (_temp, storage) = storage();
    let account = storage.identity().instance_id;
    let id = ResourceId::generate();
    let fingerprint = [4; 32];
    let repo = ResourceRepository::new(storage.db());
    repo.reserve_create(
        &reserve(account, "inspect", "inspect", &fingerprint, id),
        1_000_000,
    )
    .unwrap();
    repo.mark_ready(id, 11).unwrap();
    repo.set_availability(
        account,
        id,
        ResourceAvailability::Unavailable,
        Some("FAKE_UNAVAILABLE"),
        12,
    )
    .unwrap();
    let path = storage.data_dir().control_db_path();
    drop(storage);
    let rows = inspect_resources(&path, 5_000, 10).unwrap();
    assert_eq!(
        rows,
        vec![crate::inspect::ResourceInspect {
            id,
            kind: BindingKind::KvNamespace,
            availability: ResourceAvailability::Unavailable,
            availability_code: Some("FAKE_UNAVAILABLE".to_owned()),
        }]
    );
}

#[test]
fn delete_reservations_replay_continue_complete_and_reject_conflicts() {
    let (_temp, storage) = storage();
    let account = storage.identity().instance_id;
    let repository = ResourceRepository::new(storage.db());
    let resource_id = ResourceId::generate();
    repository
        .reserve_create(
            &reserve(
                account,
                "delete-me",
                "create-delete-me",
                &[1; 32],
                resource_id,
            ),
            100,
        )
        .unwrap();
    repository.mark_ready(resource_id, 11).unwrap();
    let fingerprint = [7; 32];
    let input = ReserveResourceDelete {
        instance_id: account,
        resource_id,
        idempotency_key: "delete-resource",
        fingerprint_key_id: storage.crypto().fingerprint_key_id(),
        request_fingerprint: &fingerprint,
        now_ms: 12,
        expires_at_ms: 100,
    };
    assert!(matches!(
        repository.reserve_delete(&input).unwrap(),
        ResourceDeleteReservation::Reserved(record) if record.id == resource_id
    ));
    assert!(matches!(
        repository.reserve_delete(&input).unwrap(),
        ResourceDeleteReservation::Continue(record) if record.id == resource_id
    ));
    assert_eq!(
        repository
            .reserve_delete(&ReserveResourceDelete {
                request_fingerprint: &[8; 32],
                ..input.clone()
            })
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    repository
        .complete_delete(
            account,
            input.idempotency_key,
            &fingerprint,
            resource_id,
            b"deleted",
        )
        .unwrap();
    assert!(matches!(
        repository.reserve_delete(&input).unwrap(),
        ResourceDeleteReservation::Complete(body) if body == b"deleted"
    ));
    assert_eq!(
        repository
            .complete_delete(
                account,
                input.idempotency_key,
                &fingerprint,
                resource_id,
                b"again",
            )
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        repository
            .reserve_delete(&ReserveResourceDelete {
                idempotency_key: "",
                ..input.clone()
            })
            .unwrap_err()
            .code(),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        repository
            .reserve_delete(&ReserveResourceDelete {
                idempotency_key: "expired-delete",
                expires_at_ms: input.now_ms,
                ..input
            })
            .unwrap_err()
            .code(),
        ErrorCode::ResourceInvariantViolation
    );
}

#[test]
fn public_id_v29_backfill_unique_index_and_explain_query_plan() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("control.sqlite");
    let instance_id = InstanceId::generate();
    let kv_id = ResourceId::generate();
    let d1_id = ResourceId::generate();
    let do_id = ResourceId::generate();
    let r2_id = ResourceId::generate();

    // Build a pre-V29 (V28) database with existing resources across kinds.
    {
        let mut conn = rusqlite::Connection::open(&db_path).unwrap();
        crate::schema_migrations::apply_to_version(
            &mut conn,
            crate::schema_migrations::DatabaseKind::Control,
            28,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO instance_identity (instance_id, created_at_ms) VALUES (?1, 10)",
            [instance_id],
        )
        .unwrap();
        for (id, kind, name) in [
            (kv_id, "kv_namespace", "kv-pre-v29"),
            (d1_id, "d1_database", "d1-pre-v29"),
            (do_id, "do_namespace", "do-pre-v29"),
            (r2_id, "r2_bucket", "r2-pre-v29"),
        ] {
            conn.execute(
                "INSERT INTO resources
                 (id, kind, name, state, availability, availability_code,
                  spec_generation, driver_schema_version, created_at_ms, updated_at_ms, deleted_at_ms)
                 VALUES (?1, ?2, ?3, 'ready', 'healthy', NULL, 1, 1, 10, 10, NULL)",
                params![id, kind, name],
            )
            .unwrap();
        }
    }

    // Apply V29 migration + backfill via standard ControlDb startup.
    let db = ControlDb::open(&db_path, 5_000).unwrap();
    crate::migrations::apply(&db, &SystemClock).unwrap();
    let repo = ResourceRepository::new(&db);

    // Independently verify exact v4 SHA-256 derivation is preserved verbatim.
    let expected_v4 = |scope: &str, id: ResourceId| -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"open-compute/cloudflare-v4/v1\0");
        hasher.update(scope.as_bytes());
        hasher.update([0]);
        hasher.update(instance_id.as_uuid().as_bytes());
        hasher.update([0]);
        hasher.update(id.to_string().as_bytes());
        hex::encode(hasher.finalize())[..32].to_owned()
    };

    for (kind, scope, id) in [
        (BindingKind::KvNamespace, "kv-namespace", kv_id),
        (BindingKind::D1Database, "d1-database", d1_id),
        (BindingKind::DoNamespace, "durable-object-namespace", do_id),
    ] {
        let public = expected_v4(scope, id);
        assert_eq!(
            public_resource_id(instance_id, kind, id).as_deref(),
            Some(public.as_str())
        );
        let found = repo.get_by_public_id(instance_id, kind, &public).unwrap();
        assert_eq!(found.id, id);
        assert_eq!(found.kind, kind);
        // Wrong instance, wrong kind, and malformed public IDs return ResourceNotFound.
        assert_eq!(
            repo.get_by_public_id(InstanceId::generate(), kind, &public)
                .unwrap_err()
                .code(),
            ErrorCode::ResourceNotFound
        );
        assert_eq!(
            repo.get_by_public_id(instance_id, BindingKind::R2Bucket, &public)
                .unwrap_err()
                .code(),
            ErrorCode::ResourceNotFound
        );
        assert_eq!(
            repo.get_by_public_id(instance_id, kind, "not-a-valid-32-hex-id")
                .unwrap_err()
                .code(),
            ErrorCode::ResourceNotFound
        );
    }

    // Kinds without v4 public IDs keep NULL public_id.
    let r2_public: Option<String> = db
        .with_read(|conn| {
            conn.query_row(
                "SELECT public_id FROM resources WHERE id = ?1",
                [r2_id],
                |row| row.get(0),
            )
            .map_err(|_| db_error())
        })
        .unwrap();
    assert_eq!(r2_public, None);

    // Direct create populates public_id without writing control_idempotency, and fail_create_direct tombstones it.
    let direct_id = ResourceId::generate();
    let created = repo
        .reserve_create_direct(
            instance_id,
            BindingKind::KvNamespace,
            "direct-kv",
            direct_id,
            1,
            RequestId::generate(),
            20,
            100,
        )
        .unwrap();
    assert_eq!(created.id, direct_id);
    let direct_public =
        public_resource_id(instance_id, BindingKind::KvNamespace, direct_id).unwrap();
    assert_eq!(
        repo.get_by_public_id(instance_id, BindingKind::KvNamespace, &direct_public)
            .unwrap()
            .id,
        direct_id
    );
    let idempotency_rows: i64 = db
        .with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM control_idempotency", [], |row| {
                row.get(0)
            })
            .map_err(|_| db_error())
        })
        .unwrap();
    assert_eq!(idempotency_rows, 0);
    repo.fail_create_direct(
        instance_id,
        direct_id,
        ErrorCode::Internal,
        RequestId::generate(),
        21,
    )
    .unwrap();
    assert_eq!(
        repo.get(instance_id, direct_id).unwrap().state,
        ResourceState::Tombstoned
    );

    // EXPLAIN QUERY PLAN must prove index usage (resources_public_id) with zero table scan on resources.
    let sample_public = expected_v4("kv-namespace", kv_id);
    db.with_read(|conn| {
        for sql in [
            "EXPLAIN QUERY PLAN
             SELECT id FROM resources
             WHERE kind = ?1 AND public_id = ?2 AND public_id IS NOT NULL
               AND (SELECT instance_id FROM instance_identity) = ?3",
            "EXPLAIN QUERY PLAN
             SELECT r.id FROM resources r JOIN kv_namespaces k ON k.resource_id = r.id
             WHERE r.kind = 'kv_namespace' AND r.public_id = ?2 AND r.public_id IS NOT NULL
               AND r.state != 'tombstoned'
               AND (SELECT instance_id FROM instance_identity) = ?3",
            "EXPLAIN QUERY PLAN
             SELECT r.id FROM resources r JOIN d1_databases d ON d.resource_id = r.id
             WHERE r.kind = 'd1_database' AND r.public_id = ?2 AND r.public_id IS NOT NULL
               AND r.state != 'tombstoned'
               AND (SELECT instance_id FROM instance_identity) = ?3",
            "EXPLAIN QUERY PLAN
             SELECT r.id FROM resources r JOIN do_namespaces n ON n.resource_id = r.id
             WHERE r.kind = 'do_namespace' AND r.public_id = ?2 AND r.public_id IS NOT NULL
               AND r.state != 'tombstoned' AND n.lifecycle_state = 'active'
               AND (SELECT instance_id FROM instance_identity) = ?3",
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
            let details: Vec<String> = stmt
                .query_map(
                    params!["kv_namespace", &sample_public, instance_id],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let joined = details.join(" | ");
            assert!(
                joined.contains("USING INDEX resources_public_id")
                    || joined.contains("USING COVERING INDEX resources_public_id"),
                "expected resources_public_id index in plan, got: {joined}"
            );
            assert!(
                !joined.contains("SCAN resources"),
                "unexpected full table scan on resources: {joined}"
            );
        }
        Ok(())
    })
    .unwrap();
}
