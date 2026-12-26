use super::*;
use crate::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1CompoundSelectOffender, D1DatabaseRepository, D1Engine, D1Paths,
    D1QueryLimits, D1SnapshotRepository, D1Statement, D1Value,
    check_d1_compound_select_compatibility,
};
use crate::upgrade_preflight::{
    PreflightDatabaseKind, PreflightFindingCategory, PreflightLimits, PreflightStatus,
};
use open_compute_core::{D1Config, RequestId, ResourceAvailability};

fn provision_d1_database(
    storage: &PlatformStorage,
    root: &Path,
    name: &str,
    now_ms: i64,
) -> (ResourceId, PathBuf, D1Engine) {
    let instance_id = storage.identity().instance_id;
    let resources = ResourceRepository::new(storage.db());
    let fingerprint = storage.crypto().fingerprint_request(name.as_bytes());
    let ResourceCreateReservation::Reserved(resource) = resources
        .reserve_create(
            &ReserveResourceCreate {
                instance_id,
                kind: BindingKind::D1Database,
                name,
                idempotency_key: name,
                fingerprint_key_id: storage.crypto().key_id(),
                request_fingerprint: &fingerprint,
                resource_id: ResourceId::generate(),
                driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms,
                expires_at_ms: now_ms + 60_000,
            },
            64,
        )
        .unwrap()
    else {
        panic!("expected new D1 database reservation");
    };
    let d1_repo = D1DatabaseRepository::new(storage.db());
    let paths = D1Paths::open(root).unwrap();
    let storage_key = D1Paths::storage_key(instance_id, resource.id);
    let quota_bytes = 64 * 1024 * 1024;
    d1_repo
        .ensure_database(
            &resource,
            &storage_key,
            D1_DATABASE_SCHEMA_VERSION,
            quota_bytes,
        )
        .unwrap();
    let db_path = paths
        .resolve_storage_key(&storage_key, instance_id, resource.id)
        .unwrap();
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let engine = D1Engine::create(&db_path, instance_id, resource.id, now_ms, quota_bytes).unwrap();
    resources.mark_ready(resource.id, now_ms + 1).unwrap();
    (resource.id, db_path, engine)
}

fn stmt(sql: &str) -> D1Statement {
    D1Statement {
        sql: sql.to_owned(),
        params: Vec::new(),
    }
}

fn limits() -> D1QueryLimits {
    D1QueryLimits::query(&D1Config::default()).unwrap()
}

#[test]
fn d1_compound_select_five_term_view_and_trigger_pass_preflight() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let (resource_id, db_path, engine) = provision_d1_database(&storage, &root, "compat-d1", 1_000);

    engine
        .exec(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
             INSERT INTO items (label) VALUES ('ok');
             CREATE VIEW v_three_a AS SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3;
             CREATE VIEW v_three_b AS SELECT 4 AS n UNION ALL SELECT 5 UNION ALL SELECT 6;
             CREATE VIEW v_nested AS SELECT n FROM v_three_a UNION ALL SELECT n FROM v_three_b;
             CREATE VIEW v_five AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5;
             CREATE TRIGGER tr_five AFTER INSERT ON items BEGIN
               INSERT INTO items(label)
                 SELECT 'a' UNION ALL SELECT 'b' UNION ALL SELECT 'c'
                 UNION ALL SELECT 'd' UNION ALL SELECT 'e';
             END;",
            limits(),
        )
        .unwrap();

    let direct = check_d1_compound_select_compatibility(&db_path).unwrap();
    assert!(
        direct.is_compatible(),
        "expected 5-term view/trigger to pass: {direct:?}"
    );

    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::CompatibleInPlace);
    assert!(
        report.findings.is_empty(),
        "unexpected findings: {:?}",
        report.findings
    );
    let d1_summary = report
        .databases
        .iter()
        .find(|db| db.kind == PreflightDatabaseKind::D1 && db.logical_id == resource_id.to_string())
        .expect("D1 summary present");
    assert_eq!(d1_summary.status, "ok");
}

#[test]
fn d1_compound_select_six_term_view_and_trigger_block_upgrade_without_corrupting_db_or_history() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    let (resource_id, db_path, engine) =
        provision_d1_database(&storage, &root, "blocked-d1", 2_000);

    engine
        .exec(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
             INSERT INTO items (label) VALUES ('healthy-row');
             CREATE VIEW v_five_ok AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5;
             CREATE VIEW six_term_view AS
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3
               UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6;
             CREATE TRIGGER six_term_trigger AFTER INSERT ON items BEGIN
               INSERT INTO items(label)
                 SELECT 'a' UNION ALL SELECT 'b' UNION ALL SELECT 'c'
                 UNION ALL SELECT 'd' UNION ALL SELECT 'e' UNION ALL SELECT 'f';
             END;",
            limits(),
        )
        .unwrap();

    // Record a Time Travel snapshot in d1_snapshots (d1/history.rs) before preflight.
    let history = D1SnapshotRepository::new(storage.db());
    let snap_key = D1Paths::snapshot_key(instance_id, resource_id, 1);
    let recorded = history
        .record_completed_snapshot(
            instance_id,
            resource_id,
            1,
            &snap_key,
            &[0xAB; 32],
            4096,
            2_500,
        )
        .unwrap();

    let direct = check_d1_compound_select_compatibility(&db_path).unwrap();
    assert!(!direct.is_compatible());
    assert_eq!(
        direct.offenders,
        vec![
            D1CompoundSelectOffender {
                object_type: "trigger".to_owned(),
                name: "six_term_trigger".to_owned(),
            },
            D1CompoundSelectOffender {
                object_type: "view".to_owned(),
                name: "six_term_view".to_owned(),
            },
        ]
    );

    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::Blocked);
    assert_ne!(report.status, PreflightStatus::Corrupt);

    let err = report
        .to_platform_error()
        .expect("blocked report maps to error");
    assert_eq!(err.code(), ErrorCode::SchemaUnsupported);
    assert_ne!(err.code(), ErrorCode::D1DatabaseCorrupt);
    assert_ne!(err.code(), ErrorCode::ResourceUnavailable);

    let finding = report
        .findings
        .iter()
        .find(|f| f.category == PreflightFindingCategory::D1CompoundSelectLimitExceeded)
        .expect("D1CompoundSelectLimitExceeded finding");
    assert_eq!(finding.database_kind, PreflightDatabaseKind::D1);
    assert_eq!(
        finding.logical_id.as_deref(),
        Some(resource_id.to_string().as_str())
    );
    assert_eq!(
        finding.offending_objects,
        vec![
            "trigger:six_term_trigger".to_owned(),
            "view:six_term_view".to_owned()
        ]
    );
    assert!(
        !finding.summary.contains("UNION ALL") && !finding.summary.contains("SELECT 1"),
        "preflight summary must stay sanitized without raw SQL: {}",
        finding.summary
    );

    let d1_summary = report
        .databases
        .iter()
        .find(|db| db.kind == PreflightDatabaseKind::D1 && db.logical_id == resource_id.to_string())
        .expect("D1 summary present");
    assert_eq!(d1_summary.status, "blocked");

    // Healthy DB must never be marked corrupt/unavailable and must remain readable.
    let catalog_record = D1DatabaseRepository::new(storage.db())
        .get(instance_id, resource_id)
        .unwrap();
    assert_eq!(
        catalog_record.resource.availability,
        ResourceAvailability::Healthy
    );
    assert_eq!(catalog_record.resource.availability_code, None);

    let view_rows = engine
        .query(&stmt("SELECT count(*) FROM six_term_view"), limits())
        .unwrap();
    assert_eq!(view_rows.rows, vec![vec![D1Value::Integer(6)]]);
    let table_rows = engine
        .query(&stmt("SELECT label FROM items"), limits())
        .unwrap();
    assert_eq!(
        table_rows.rows,
        vec![vec![D1Value::Text("healthy-row".to_owned())]]
    );

    // Time Travel snapshots remain completely intact after preflight rejection.
    let latest = history
        .latest_snapshot(instance_id, resource_id)
        .unwrap()
        .expect("Time Travel snapshot preserved");
    assert_eq!(latest, recorded);
}

#[test]
fn d1_compound_select_preflight_still_classifies_real_corruption_as_corrupt() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let (_resource_id, db_path, engine) =
        provision_d1_database(&storage, &root, "corrupt-d1", 3_000);
    drop(engine);

    fs::write(&db_path, b"not a valid sqlite database header").unwrap();

    let err = check_d1_compound_select_compatibility(&db_path).unwrap_err();
    assert_eq!(err.code(), ErrorCode::D1DatabaseCorrupt);

    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::Corrupt);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.category == PreflightFindingCategory::Corruption
                && f.database_kind == PreflightDatabaseKind::D1)
    );
}
