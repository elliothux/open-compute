//! Realistic historical fixture tests for R5 Batch 1 (preflight & direct-start)
//! and Batch 2 (copy-based migration, parity verification, restart & rollback).

use super::*;
use crate::schema_migrations::{self, DatabaseKind};
use crate::upgrade_migrate::{
    CopyMigrationRequest, VersionConversionOverride, list_legacy_versions,
    migrate_data_root_to_staging,
};
use crate::upgrade_preflight::{
    PreflightDatabaseKind, PreflightFindingCategory, PreflightLimits, PreflightStatus,
};
use crate::worker_repository::{
    LOADER_SCHEMA_VERSION, LegacyVersionDigestRecord, PythonPreparedArtifactRecord,
};
use open_compute_core::{ArtifactRepoId, DeploymentId};
use rusqlite::params;

fn init_historical_root(
    control_version: i32,
) -> (TempDir, PathBuf, DataConfig, InstanceId, String) {
    let (temp, root) = unique_root();
    fs::create_dir_all(root.join("keys")).unwrap();
    let config = storage_config(&root);
    let key = master_key::resolve(&config).unwrap();
    let fingerprint = key.fingerprint().to_owned();
    let instance_id = InstanceId::generate();

    let control_path = root.join("control.sqlite");
    let mut conn = Connection::open(&control_path).unwrap();
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    schema_migrations::migrate_to_for_test(&mut conn, DatabaseKind::Control, control_version);
    conn.execute(
        "INSERT INTO instance_identity(instance_id, created_at_ms) VALUES(?1, 100)",
        [instance_id],
    )
    .unwrap();
    for (k, v) in [
        ("master_key_id", fingerprint.as_str()),
        ("artifact_schema_version", "1"),
        ("object_backend_kind", "unbound"),
        ("object_authority_sha256", "unbound"),
        (
            "last_started_version",
            if control_version <= 13 {
                "0.2.2"
            } else {
                "0.4.0"
            },
        ),
    ] {
        conn.execute(
            "INSERT INTO platform_meta(key, value, updated_at_ms) VALUES(?1, ?2, 100)",
            params![k, v.as_bytes()],
        )
        .unwrap();
    }
    drop(conn);
    (temp, root, config, instance_id, fingerprint)
}

fn insert_system_dashboard(conn: &Connection, loader_version: i64) {
    let worker = WorkerId::generate();
    let version = VersionId::generate();
    let deployment = DeploymentId::generate();
    conn.execute(
        "INSERT INTO workers(id, name, do_storage_id, created_at_ms, updated_at_ms, ownership)
         VALUES(?1, 'open-compute-dashboard', ?1, 10, 10, 'system')",
        [worker],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_observability_settings
         (worker_id, generation, enabled, logs_enabled, invocation_logs, persist, updated_at_ms)
         VALUES(?1, 1, 0, 0, 0, 0, 10)",
        [worker],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_versions
         (id, worker_id, version_number, content_kind, state, worker_code_sha256,
          loader_schema_version, compatibility_date, compatibility_flags_json, created_at_ms)
         VALUES(?1, ?2, 1, 'assets_only', 'staging', zeroblob(32), ?3,
                '2026-09-08', X'5B5D', 10)",
        params![version, worker, loader_version],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO version_assets
         (version_id, manifest_sha256, manifest_size, manifest_schema_version,
          manifest_json, routing_config_json, logical_file_count, logical_total_bytes, created_at_ms)
         VALUES(?1, zeroblob(32), 2, 1, X'7B7D', X'7B7D', 1, 4, 10)",
        [version],
    )
    .unwrap();
    for kind in ["asset_manifest", "asset_blob"] {
        conn.execute(
            "INSERT INTO version_object_refs(version_id, object_kind, sha256, size, created_at_ms)
             VALUES(?1, ?2, zeroblob(32), 4, 10)",
            params![version, kind],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE worker_versions SET state='validating' WHERE id=?1",
        [version],
    )
    .unwrap();
    conn.execute(
        "UPDATE worker_versions SET state='ready', ready_at_ms=11 WHERE id=?1",
        [version],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_deployments(id, worker_id, version_id, source, annotations_json, created_at_ms)
         VALUES(?1, ?2, ?3, 'versions_api', X'7B7D', 11)",
        params![deployment, worker, version],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO deployment_runtime_assessments(deployment_id, state, startup_id, updated_at_ms)
         VALUES(?1, 'dispatchable', 'startup', 11)",
        [deployment],
    )
    .unwrap();
    conn.execute(
        "UPDATE workers SET active_deployment_id=?1 WHERE id=?2",
        params![deployment, worker],
    )
    .unwrap();
}

fn insert_tenant_worker_with_versions(
    conn: &Connection,
    name: &str,
    versions: &[(i64, [u8; 32], bool)],
    with_active_deployment: bool,
) -> (WorkerId, Vec<VersionId>, Vec<DeploymentId>) {
    let worker = WorkerId::generate();
    conn.execute(
        "INSERT INTO workers(id, name, do_storage_id, created_at_ms, updated_at_ms, ownership)
         VALUES(?1, ?2, ?1, 20, 20, 'tenant')",
        params![worker, name],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO worker_observability_settings
         (worker_id, generation, enabled, logs_enabled, invocation_logs, persist, updated_at_ms)
         VALUES(?1, 1, 0, 0, 0, 0, 20)",
        [worker],
    )
    .unwrap();
    // Local origin claim + route required by run_invariants.
    let claim_id = format!("claim-{worker}");
    let route_id = format!("route-{worker}");
    let host = format!("{name}.localhost");
    conn.execute(
        "INSERT INTO hostname_claims(id, hostname_ascii, namespace, exposure, state, generation, created_at_ms, updated_at_ms)
         VALUES(?1, ?2, 'worker', 'local', 'active', 1, 20, 20)",
        params![claim_id, host],
    )
    .unwrap();
    let has_transport: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('worker_host_routes') WHERE name='transport')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if has_transport {
        conn.execute(
            "INSERT INTO worker_host_routes(id, claim_id, worker_id, namespace, exposure, transport, path_prefix, state, generation, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, 'worker', 'local', 'local_http', '/', 'active', 1, 20, 20)",
            params![route_id, claim_id, worker],
        )
        .unwrap();
    } else {
        conn.execute(
            "INSERT INTO worker_host_routes(id, claim_id, worker_id, namespace, exposure, path_prefix, state, generation, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, 'worker', 'local', '/', 'active', 1, 20, 20)",
            params![route_id, claim_id, worker],
        )
        .unwrap();
    }

    let mut version_ids = Vec::new();
    let mut deployment_ids = Vec::new();
    for (idx, (loader_ver, digest, make_deployment)) in versions.iter().enumerate() {
        let ver_id = VersionId::generate();
        let num = i64::try_from(idx + 1).unwrap();
        conn.execute(
            "INSERT INTO worker_versions
             (id, worker_id, version_number, content_kind, state, artifact_sha256, artifact_size,
              artifact_schema_version, main_module, worker_code_sha256, loader_schema_version,
              compatibility_date, compatibility_flags_json, created_at_ms)
             VALUES(?1, ?2, ?3, 'worker', 'staging', ?4, 16, 1, 'index.js', ?5, ?6,
                    '2026-09-08', X'5B5D', 20)",
            params![
                ver_id,
                worker,
                num,
                [0x11_u8; 32].as_slice(),
                digest.as_slice(),
                loader_ver
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE worker_versions SET state='validating' WHERE id=?1",
            [ver_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE worker_versions SET state='ready', ready_at_ms=25 WHERE id=?1",
            [ver_id],
        )
        .unwrap();
        version_ids.push(ver_id);
        if *make_deployment {
            let dep_id = DeploymentId::generate();
            conn.execute(
                "INSERT INTO worker_deployments(id, worker_id, version_id, source, annotations_json, created_at_ms)
                 VALUES(?1, ?2, ?3, 'versions_api', X'7B7D', ?4)",
                params![dep_id, worker, ver_id, 25 + num],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO deployment_runtime_assessments(deployment_id, state, startup_id, updated_at_ms)
                 VALUES(?1, 'dispatchable', 'startup', ?2)",
                params![dep_id, 25 + num],
            )
            .unwrap();
            deployment_ids.push(dep_id);
        }
    }
    if with_active_deployment && let Some(active) = deployment_ids.last() {
        conn.execute(
            "UPDATE workers SET active_deployment_id=?1, route_generation=1 WHERE id=?2",
            params![active, worker],
        )
        .unwrap();
    }
    (worker, version_ids, deployment_ids)
}

fn seed_kv_and_d1(
    root: &Path,
    conn: &Connection,
    instance_id: InstanceId,
) -> (ResourceId, ResourceId) {
    let kv_id = ResourceId::generate();
    let d1_id = ResourceId::generate();
    let kv_key = format!("v1/{instance_id}/{kv_id}/data.sqlite");
    let d1_key = format!("v1/{instance_id}/{d1_id}/data.sqlite");

    conn.execute(
        "INSERT INTO resources(id, kind, name, state, driver_schema_version, spec_generation, availability, created_at_ms, updated_at_ms)
         VALUES(?1, 'kv_namespace', 'app-kv', 'creating', 1, 1, 'healthy', 30, 30)",
        [kv_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO kv_namespaces(resource_id, storage_key, schema_version, quota_bytes, created_at_ms)
         VALUES(?1, ?2, 1, 268435456, 30)",
        params![kv_id, kv_key],
    )
    .unwrap();
    conn.execute("UPDATE resources SET state='ready' WHERE id=?1", [kv_id])
        .unwrap();

    conn.execute(
        "INSERT INTO resources(id, kind, name, state, driver_schema_version, spec_generation, availability, created_at_ms, updated_at_ms)
         VALUES(?1, 'd1_database', 'app-db', 'creating', 1, 1, 'healthy', 30, 30)",
        [d1_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO d1_databases(resource_id, storage_key, schema_version, quota_bytes, created_at_ms)
         VALUES(?1, ?2, 1, 67108864, 30)",
        params![d1_id, d1_key],
    )
    .unwrap();
    conn.execute("UPDATE resources SET state='ready' WHERE id=?1", [d1_id])
        .unwrap();

    let kv_dir = root.join(format!("kv/{instance_id}/{kv_id}"));
    fs::create_dir_all(&kv_dir).unwrap();
    let mut kv_conn = Connection::open(kv_dir.join("data.sqlite")).unwrap();
    schema_migrations::migrate(&mut kv_conn, DatabaseKind::Kv).unwrap();
    for (k, v) in [
        ("instance_id", instance_id.to_string()),
        ("resource_id", kv_id.to_string()),
    ] {
        kv_conn
            .execute(
                "INSERT INTO kv_meta(key, value) VALUES(?1, ?2)",
                params![k, v.as_bytes()],
            )
            .unwrap();
    }
    kv_conn
        .execute(
            "INSERT INTO kv_entries(key, value, expires_at_ms, metadata_json, updated_at_ms)
             VALUES(?1, ?2, 9999999999999, X'7B7D', 30)",
            params![b"session:1".as_slice(), b"ok".as_slice()],
        )
        .unwrap();

    let d1_dir = root.join(format!("d1/{instance_id}/{d1_id}"));
    fs::create_dir_all(&d1_dir).unwrap();
    let mut d1_conn = Connection::open(d1_dir.join("data.sqlite")).unwrap();
    schema_migrations::migrate(&mut d1_conn, DatabaseKind::D1).unwrap();
    for (k, v) in [
        ("instance_id", instance_id.to_string()),
        ("resource_id", d1_id.to_string()),
    ] {
        d1_conn
            .execute(
                "INSERT INTO __open_compute_meta(key, value) VALUES(?1, ?2)",
                params![k, v.as_bytes()],
            )
            .unwrap();
    }
    d1_conn
        .execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO items (id, label) VALUES (1, 'alpha'), (2, 'beta');",
        )
        .unwrap();

    (kv_id, d1_id)
}

#[test]
fn v13_dashboard_only_is_diagnosed_and_migrated_by_copy() {
    let (_temp, root, config, instance_id, _) = init_historical_root(13);
    {
        let conn = Connection::open(root.join("control.sqlite")).unwrap();
        insert_system_dashboard(&conn, 1);
    }
    let before = fs::read(root.join("control.sqlite")).unwrap();

    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::MigrationRequired);
    assert_eq!(report.instance_id.as_deref(), Some(instance_id.as_str()));
    assert_eq!(report.source_last_started_version.as_deref(), Some("0.2.2"));
    let finding = &report.findings[0];
    assert_eq!(
        finding.category,
        PreflightFindingCategory::MigrationRejectedRetainedVersions
    );
    assert_eq!(finding.rejecting_migration, Some(14));
    assert_eq!(finding.affected_system_versions, 1);
    assert_eq!(finding.affected_tenant_versions, 0);
    assert_eq!(fs::read(root.join("control.sqlite")).unwrap(), before);

    // Direct-start refuses without mutating the original V13 database.
    assert_eq!(
        PlatformStorage::bootstrap(&config, &SystemClock)
            .unwrap_err()
            .code(),
        ErrorCode::MigrationFailed
    );
    assert_eq!(fs::read(root.join("control.sqlite")).unwrap(), before);

    // Copy-based migration drops legacy system Dashboard and migrates cleanly to V28.
    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root.clone(),
        staged_target_dir: staged_root.clone(),
        master_key_file: config.master_key_file.clone(),
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 500,
    })
    .unwrap();
    assert_eq!(verified.instance_id, instance_id.to_string());
    assert_eq!(verified.source_control_version, 13);
    assert_eq!(
        verified.target_control_version,
        crate::migrations::current_schema_version()
    );
    assert_eq!(verified.dropped_system_dashboard_versions, 1);
    assert_eq!(verified.preserved_workers, 0);

    let staged_cfg = storage_config(&staged_root);
    let reopened = PlatformStorage::bootstrap(&staged_cfg, &SystemClock).unwrap();
    assert_eq!(reopened.identity().instance_id, instance_id);
}

#[test]
fn v13_dashboard_plus_artifacts_preserves_git_repository_on_copy_migration() {
    let (_temp, root, config, instance_id, _) = init_historical_root(13);
    let ns_id = ResourceId::generate();
    let repo_id = ArtifactRepoId::generate();
    {
        let conn = Connection::open(root.join("control.sqlite")).unwrap();
        insert_system_dashboard(&conn, 1);
        conn.execute(
            "INSERT INTO artifact_namespaces(id, name, max_repositories, max_tokens_per_repository, created_at_ms, updated_at_ms)
             VALUES(?1, 'default', 64, 16, 40, 40)",
            [ns_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO artifact_repositories(id, namespace_id, name, default_branch, state, read_only, source, generation, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, 'my-repo', 'main', 'ready', 0, 'empty', 1, 40, 40)",
            params![repo_id, ns_id],
        )
        .unwrap();
    }
    let repo_dir = root.join(format!("artifacts/git/{repo_id}.git"));
    fs::create_dir_all(repo_dir.join("objects")).unwrap();
    fs::create_dir_all(repo_dir.join("refs/heads")).unwrap();
    fs::write(repo_dir.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::write(repo_dir.join("config"), b"[core]\n\tbare = true\n").unwrap();
    fs::write(repo_dir.join("description"), b"test repo\n").unwrap();

    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root,
        staged_target_dir: staged_root.clone(),
        master_key_file: config.master_key_file,
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 600,
    })
    .unwrap();
    assert_eq!(verified.preserved_artifact_repos, 1);
    assert_eq!(verified.dropped_system_dashboard_versions, 1);
    assert_eq!(
        fs::read(staged_root.join(format!("artifacts/git/{repo_id}.git/HEAD"))).unwrap(),
        b"ref: refs/heads/main\n"
    );
    let reopened = PlatformStorage::bootstrap(&storage_config(&staged_root), &SystemClock).unwrap();
    assert_eq!(reopened.identity().instance_id, instance_id);
}

#[test]
fn v18_loader_v2_with_active_inactive_workers_kv_d1_converts_and_preserves_history() {
    let (_temp, root, config, instance_id, _) = init_historical_root(18);
    let d_a1 = [0xA1; 32];
    let d_a2 = [0xA2; 32];
    let d_b1 = [0xB1; 32];
    let (worker_a, a_versions, a_deployments, b_versions, kv_id, d1_id) = {
        let conn = Connection::open(root.join("control.sqlite")).unwrap();
        insert_system_dashboard(&conn, 2);
        let (worker_a, a_versions, a_deployments) = insert_tenant_worker_with_versions(
            &conn,
            "api-worker",
            &[(2, d_a1, true), (2, d_a2, true)],
            true,
        );
        let (_worker_b, b_versions, _b_deployments) = insert_tenant_worker_with_versions(
            &conn,
            "inactive-worker",
            &[(2, d_b1, false)],
            false,
        );
        let (kv_id, d1_id) = seed_kv_and_d1(&root, &conn, instance_id);
        (
            worker_a,
            a_versions,
            a_deployments,
            b_versions,
            kv_id,
            d1_id,
        )
    };

    // Preflight diagnoses Loader v2 mismatch including inactive-only retained versions.
    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::MigrationRequired);
    let loader_finding = report
        .findings
        .iter()
        .find(|f| f.category == PreflightFindingCategory::LoaderSchemaMismatch)
        .expect("expected LoaderSchemaMismatch finding");
    assert_eq!(loader_finding.found_loader_versions, vec![2]);
    assert_eq!(
        loader_finding.required_loader_version,
        Some(LOADER_SCHEMA_VERSION)
    );
    assert_eq!(loader_finding.affected_workers, 2);
    assert_eq!(loader_finding.affected_active_versions, 1);
    assert_eq!(loader_finding.affected_inactive_versions, 2);
    assert!(
        report
            .to_platform_error()
            .unwrap()
            .message()
            .contains("stored Worker loader schema is not supported by this release")
    );

    let legacy = list_legacy_versions(&root, 5_000).unwrap();
    assert_eq!(legacy.len(), 3);

    // Without verified conversion overrides, copy migration refuses fail-closed.
    let fail_temp = tempfile::tempdir().unwrap();
    assert_eq!(
        migrate_data_root_to_staging(&CopyMigrationRequest {
            source_data_dir: root.clone(),
            staged_target_dir: fail_temp.path().join("staged"),
            master_key_file: config.master_key_file.clone(),
            master_key_env: None,
            busy_timeout_ms: 5_000,
            min_free_bytes: 0,
            expected_workerd_version: None,
            version_conversions: std::collections::HashMap::new(),
            now_ms: 700,
        })
        .unwrap_err()
        .code(),
        ErrorCode::MigrationFailed
    );

    // With verified conversion overrides, copy migration preserves IDs, legacy digests, D1, and KV.
    let mut conversions = std::collections::HashMap::new();
    for (ver_id, old_digest, new_digest) in [
        (a_versions[0], d_a1, [0xE1; 32]),
        (a_versions[1], d_a2, [0xE2; 32]),
        (b_versions[0], d_b1, [0xE3; 32]),
    ] {
        conversions.insert(
            ver_id,
            VersionConversionOverride {
                version_id: ver_id,
                source_loader_schema_version: 2,
                source_worker_code_sha256: old_digest,
                target_worker_code_sha256: new_digest,
                converted_at_ms: 700,
                updated_python_prepared: None,
            },
        );
    }

    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root,
        staged_target_dir: staged_root.clone(),
        master_key_file: config.master_key_file,
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: conversions,
        now_ms: 700,
    })
    .unwrap();
    assert_eq!(verified.converted_tenant_versions, 3);
    assert_eq!(verified.preserved_workers, 2);
    assert_eq!(verified.preserved_versions, 3);
    assert_eq!(verified.preserved_deployments, 2);
    assert_eq!(verified.preserved_kv_namespaces, 1);
    assert_eq!(verified.preserved_kv_keys, 1);
    assert_eq!(verified.preserved_d1_databases, 1);
    assert_eq!(verified.preserved_d1_tables, 2);
    assert_eq!(verified.preserved_d1_rows, 2);

    // Verify reopened storage preserves legacy digests, exact deployment IDs, KV, and D1.
    let reopened = PlatformStorage::bootstrap(&storage_config(&staged_root), &SystemClock).unwrap();
    let repo = WorkerRepository::new(reopened.db());
    let worker = repo.get_worker(instance_id, worker_a).unwrap();
    assert_eq!(worker.active_deployment_id, Some(a_deployments[1]));
    let preserved_legacy = repo.legacy_digest(a_versions[0]).unwrap().unwrap();
    assert_eq!(
        preserved_legacy,
        LegacyVersionDigestRecord {
            version_id: a_versions[0],
            source_loader_schema_version: 2,
            source_worker_code_sha256: d_a1,
            converted_at_ms: 700,
        }
    );
    let d1_database_name = crate::d1::workerd_d1_database_name(instance_id, d1_id);
    let d1_actor_hex =
        crate::d1::workerd_actor_id_hex(crate::d1::D1_DO_UNIQUE_KEY, &d1_database_name);
    let d1_do_path = crate::d1::workerd_d1_actor_sqlite_path(
        &crate::d1::workerd_d1_do_storage_root(&staged_root),
        &d1_actor_hex,
    );
    let d1_conn = Connection::open(&d1_do_path).unwrap();
    let count: i64 = d1_conn
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
    let legacy_tables: i64 = d1_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table'
               AND name IN ('__open_compute_meta', 'refinery_schema_history')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_tables, 0);
    let migrations_kept: i64 = d1_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = '__open_compute_migrations'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrations_kept, 1);
    let kv_namespace_name = crate::kv::workerd_kv_namespace_name(instance_id, kv_id);
    let kv_actor_hex =
        crate::kv::workerd_actor_id_hex(crate::kv::KV_DO_UNIQUE_KEY, &kv_namespace_name);
    let kv_do_path = crate::kv::workerd_kv_actor_sqlite_path(
        &crate::kv::workerd_kv_do_storage_root(&staged_root),
        &kv_actor_hex,
    );
    let kv_conn = Connection::open(&kv_do_path).unwrap();
    let kv_val: Vec<u8> = kv_conn
        .query_row(
            "SELECT value FROM entries WHERE key=?1",
            ["session:1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kv_val, b"ok");
    let kv_meta: String = kv_conn
        .query_row(
            "SELECT metadata FROM entries WHERE key=?1",
            ["session:1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kv_meta, "{}");
}

#[test]
fn preflight_distinguishes_missing_db_corruption_history_mismatch_and_out_of_space() {
    // 1. Missing control.sqlite on existing data root must NEVER initialize as fresh.
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;
    drop(storage);
    fs::remove_file(root.join("control.sqlite")).unwrap();
    let report = PlatformStorage::preflight_upgrade_report(
        &config,
        PreflightLimits {
            require_initialized: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report.status, PreflightStatus::Blocked);
    assert_eq!(
        report.findings[0].category,
        PreflightFindingCategory::MissingDatabase
    );
    assert_eq!(
        report.findings[0].database_kind,
        PreflightDatabaseKind::Control
    );
    assert!(PlatformStorage::bootstrap(&config, &SystemClock).is_err());
    assert!(!root.join("control.sqlite").exists());

    // 2. Corrupt control.sqlite vs tampered Refinery history checksum vs future version.
    let (_t2, root2) = unique_root();
    let cfg2 = storage_config(&root2);
    drop(PlatformStorage::bootstrap(&cfg2, &SystemClock).unwrap());
    let valid_bytes = fs::read(root2.join("control.sqlite")).unwrap();

    // Tampered history checksum -> SchemaHistoryMismatch (Blocked, not Corrupt).
    {
        let conn = Connection::open(root2.join("control.sqlite")).unwrap();
        conn.execute(
            "UPDATE refinery_schema_history SET checksum = '999999' WHERE version = 1",
            [],
        )
        .unwrap();
    }
    let history_report =
        PlatformStorage::preflight_upgrade_report(&cfg2, PreflightLimits::default()).unwrap();
    assert_eq!(history_report.status, PreflightStatus::Blocked);
    assert_eq!(
        history_report.findings[0].category,
        PreflightFindingCategory::SchemaHistoryMismatch
    );

    // Future schema version -> SchemaTooNew.
    fs::write(root2.join("control.sqlite"), &valid_bytes).unwrap();
    {
        let conn = Connection::open(root2.join("control.sqlite")).unwrap();
        conn.execute(
            "INSERT INTO refinery_schema_history(version, name, applied_on, checksum)
             VALUES(?1, 'future', '2026-12-25T00:00:00Z', '12345')",
            [crate::migrations::current_schema_version() + 1],
        )
        .unwrap();
    }
    let future_report =
        PlatformStorage::preflight_upgrade_report(&cfg2, PreflightLimits::default()).unwrap();
    assert_eq!(future_report.status, PreflightStatus::Blocked);
    assert_eq!(
        future_report.findings[0].category,
        PreflightFindingCategory::SchemaTooNew
    );
    assert_eq!(
        future_report.to_platform_error().unwrap().code(),
        ErrorCode::SchemaTooNew
    );

    // Corrupt bytes -> Corruption (Corrupt).
    fs::write(
        root2.join("control.sqlite"),
        b"not a sqlite database at all",
    )
    .unwrap();
    let corrupt_report =
        PlatformStorage::preflight_upgrade_report(&cfg2, PreflightLimits::default()).unwrap();
    assert_eq!(corrupt_report.status, PreflightStatus::Corrupt);
    assert_eq!(
        corrupt_report.findings[0].category,
        PreflightFindingCategory::Corruption
    );

    // 3. Out-of-space floor -> DiskSpaceInsufficient (DiskHardLimit).
    fs::write(root2.join("control.sqlite"), &valid_bytes).unwrap();
    let oos_report = PlatformStorage::preflight_upgrade_report(
        &cfg2,
        PreflightLimits {
            min_free_bytes: u64::MAX,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(oos_report.status, PreflightStatus::Blocked);
    assert_eq!(
        oos_report.findings[0].category,
        PreflightFindingCategory::DiskSpaceInsufficient
    );
    assert_eq!(
        oos_report.to_platform_error().unwrap().code(),
        ErrorCode::DiskHardLimit
    );

    // 4. Product DB missing after control passes -> MissingDatabase (D1), never created fresh.
    let (_t3, root3, cfg3, inst3, _) =
        init_historical_root(i32::try_from(crate::migrations::current_schema_version()).unwrap());
    let (_kv3, d1_3) = {
        let conn = Connection::open(root3.join("control.sqlite")).unwrap();
        seed_kv_and_d1(&root3, &conn, inst3)
    };
    let d1_file = root3.join(format!("d1/{inst3}/{d1_3}/data.sqlite"));
    fs::remove_file(&d1_file).unwrap();
    let missing_prod =
        PlatformStorage::preflight_upgrade_report(&cfg3, PreflightLimits::default()).unwrap();
    assert_eq!(missing_prod.status, PreflightStatus::Blocked);
    assert!(missing_prod.findings.iter().any(|f| {
        f.category == PreflightFindingCategory::MissingDatabase
            && f.database_kind == PreflightDatabaseKind::D1
    }));
    assert!(!d1_file.exists());
    let _ = instance_id;
}

#[test]
fn v28_allows_python_prepared_offline_rebuild_with_new_identity_only() {
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance = storage.identity().instance_id;
    let repo = WorkerRepository::new(storage.db());
    let (worker, _) = repo
        .create_worker(
            instance,
            "py-app",
            open_compute_core::RequestId::generate(),
            1,
            100,
        )
        .unwrap();
    let version = VersionId::generate();
    let code_sha = [0x44; 32];
    repo.insert_staging_version(
        &NewVersion {
            id: version,
            instance_id: instance,
            worker_id: worker.id,
            content_kind: crate::worker_repository::VersionContentKind::Worker,
            artifact_sha256: Some([0x11; 32]),
            artifact_size: Some(64),
            artifact_schema_version: Some(1),
            main_module: Some("entry.py".to_owned()),
            worker_code_sha256: code_sha,
            compatibility_date: "2026-09-08".to_owned(),
            compatibility_flags: vec!["python_workers".to_owned()],
            resource_limits: EffectiveResourceLimits::standard_defaults(),
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            request_id: open_compute_core::RequestId::generate(),
            now_ms: 100,
        },
        &crate::worker_repository::NewVersionProducts::default(),
        100,
    )
    .unwrap();
    repo.begin_validation(version).unwrap();

    let identity_json = format!(
        r#"{{"schemaVersion":1,"instanceId":"{instance}","workerId":"{}","versionId":"{version}","workerCodeSha256":"{}"}}"#,
        worker.id,
        hex::encode(code_sha)
    )
    .into_bytes();

    let initial = PythonPreparedArtifactRecord {
        version_id: version,
        prepared_identity_sha256: [0x21; 32],
        identity_json: identity_json.clone(),
        artifact_sha256: [0x31; 32],
        artifact_size: 1024,
        created_at_ms: 101,
    };
    repo.publish_python_prepared(instance, worker.id, &initial)
        .unwrap();
    repo.mark_ready(version, 102).unwrap();

    // Same prepared_identity_sha256 mutation is rejected.
    let mut same_id = initial.clone();
    same_id.artifact_size = 2048;
    assert!(
        repo.replace_python_prepared(instance, worker.id, &same_id)
            .is_err()
    );

    // New prepared_identity_sha256 for same version authority succeeds (offline pin rebuild).
    let rebuilt = PythonPreparedArtifactRecord {
        version_id: version,
        prepared_identity_sha256: [0x22; 32],
        identity_json,
        artifact_sha256: [0x32; 32],
        artifact_size: 2048,
        created_at_ms: 200,
    };
    repo.replace_python_prepared(instance, worker.id, &rebuilt)
        .unwrap();
    let loaded = repo
        .version_snapshot(instance, worker.id, version, false)
        .unwrap()
        .python_prepared
        .unwrap();
    assert_eq!(loaded, rebuilt);
}

#[test]
fn pre_v22_copy_migration_applies_v20_idempotency_and_v22_queue_cron_transforms() {
    let (_temp, root, config, instance_id, _) = init_historical_root(18);
    let d1 = [0xC1; 32];
    let d2 = [0xC2; 32];
    let q_active = open_compute_core::QueueId::generate();
    let q_tomb = open_compute_core::QueueId::generate();
    let consumer_active = QueueConsumerId::generate();
    let consumer_tomb = QueueConsumerId::generate();
    let cron_v2_gen2 = uuid::Uuid::now_v7().hyphenated().to_string();

    let versions = {
        let conn = Connection::open(root.join("control.sqlite")).unwrap();
        let (worker, versions, _deps) = insert_tenant_worker_with_versions(
            &conn,
            "queue-cron-app",
            &[(2, d1, true), (2, d2, true)],
            true,
        );

        // V20 fixture: one failed idempotency row (must be dropped) + one complete row (preserved).
        conn.execute(
            "INSERT INTO control_idempotency
             (scope, idempotency_key, fingerprint_key_id, request_fingerprint, state, created_at_ms, expires_at_ms)
             VALUES('deploy', 'failed-key', 'k1', ?1, 'failed', 100, 999999),
                   ('deploy', 'complete-key', 'k1', ?1, 'complete', 100, 999999)",
            [[0x55_u8; 32].as_slice()],
        )
        .unwrap();

        // Seed two queues and declarations on v2 (temporarily suspending strict staging trigger in test setup).
        for (qid, name) in [(q_active, "orders"), (q_tomb, "legacy")] {
            conn.execute(
                "INSERT INTO queues
                 (id, name, state, availability, lifecycle_generation, config_generation,
                  delivery_delay_seconds, delivery_paused, retention_seconds, max_message_bytes,
                  max_batch_messages, max_batch_bytes, max_backlog_bytes, created_at_ms, updated_at_ms)
                 VALUES(?1, ?2, 'ready', 'healthy', 1, 1, 0, 0, 3600, 131072, 100, 262144, 1048576, 10, 10)",
                params![qid, name],
            )
            .unwrap();
        }
        let decl_active = uuid::Uuid::now_v7().hyphenated().to_string();
        let decl_tomb = uuid::Uuid::now_v7().hyphenated().to_string();
        let triggers: Vec<(String, String)> = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND sql IS NOT NULL")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, _) in &triggers {
            conn.execute_batch(&format!("DROP TRIGGER \"{name}\";"))
                .unwrap();
        }
        for (decl_id, qid) in [(&decl_active, q_active), (&decl_tomb, q_tomb)] {
            conn.execute(
                "INSERT INTO version_queue_consumers
                 (id, version_id, origin, queue_id, queue_lifecycle_generation, entrypoint,
                  max_batch_size, max_batch_timeout_seconds, max_retries, retry_delay_seconds,
                  max_concurrency, capability_version, descriptor_sha256, created_at_ms)
                 VALUES(?1, ?2, 'version', ?3, 1, NULL, 10, 5, 3, 10, 1, 1, ?4, 20)",
                params![decl_id, versions[1], qid, [0x77_u8; 32].as_slice()],
            )
            .unwrap();
        }
        // V22 fixture: one active consumer with QUEUE_CONSUMER_DRAINING_PAUSED (must become 'paused')
        // and one tombstoned consumer (must be dropped).
        conn.execute(
            "INSERT INTO queue_consumers
             (id, queue_id, worker_id, declaration_id, version_id, consumer_generation,
              state, availability, availability_code, created_at_ms, updated_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, 1, 'active', 'degraded', 'QUEUE_CONSUMER_DRAINING_PAUSED', 20, 20)",
            params![consumer_active, q_active, worker, decl_active, versions[1]],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_consumers
             (id, queue_id, worker_id, declaration_id, version_id, consumer_generation,
              state, availability, availability_code, created_at_ms, updated_at_ms, deleted_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, 1, 'tombstoned', 'unavailable', 'QUEUE_CONSUMER_TOMBSTONED', 20, 25, 25)",
            params![consumer_tomb, q_tomb, worker, decl_tomb, versions[1]],
        )
        .unwrap();

        // V22 cron fixture: historical v1 activation + v2 gen 1 + v2 gen 2 (only v2 gen 2 survives).
        let cron_v1 = uuid::Uuid::now_v7().hyphenated().to_string();
        let cron_v2_gen1 = uuid::Uuid::now_v7().hyphenated().to_string();
        for (aid, ver, gen_num, state, deleted_at) in [
            (&cron_v1, versions[0], 1_i64, "tombstoned", Some(30_i64)),
            (&cron_v2_gen1, versions[1], 2_i64, "retiring", None),
            (&cron_v2_gen2, versions[1], 3_i64, "active", None),
        ] {
            conn.execute(
                "INSERT INTO cron_activations
                 (id, worker_id, version_id, expression, expression_sha256, parser_version,
                  scheduled_handler, workflow_bindings_json, activation_generation, state,
                  availability, created_at_ms, updated_at_ms, deleted_at_ms)
                 VALUES(?1, ?2, ?3, '*/5 * * * *', ?4, 1, 1, X'5B5D', ?5, ?6, 'healthy', 20, 30, ?7)",
                params![
                    aid,
                    worker,
                    ver,
                    [0x88_u8; 32].as_slice(),
                    gen_num,
                    state,
                    deleted_at
                ],
            )
            .unwrap();
        }
        for (_, sql) in &triggers {
            conn.execute_batch(sql).unwrap();
        }
        versions
    };

    let mut conversions = std::collections::HashMap::new();
    conversions.insert(
        versions[0],
        VersionConversionOverride {
            version_id: versions[0],
            source_loader_schema_version: 2,
            source_worker_code_sha256: d1,
            target_worker_code_sha256: [0xD1; 32],
            converted_at_ms: 800,
            updated_python_prepared: None,
        },
    );
    conversions.insert(
        versions[1],
        VersionConversionOverride {
            version_id: versions[1],
            source_loader_schema_version: 2,
            source_worker_code_sha256: d2,
            target_worker_code_sha256: [0xD2; 32],
            converted_at_ms: 800,
            updated_python_prepared: None,
        },
    );

    let pre =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(
        pre.status,
        PreflightStatus::MigrationRequired,
        "unexpected preflight findings: {:?}",
        pre.findings
    );

    let staged_temp = tempfile::tempdir().unwrap();
    let staged_root = staged_temp.path().join("staged");
    let verified = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: root,
        staged_target_dir: staged_root.clone(),
        master_key_file: config.master_key_file,
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: conversions,
        now_ms: 800,
    })
    .unwrap();
    assert_eq!(verified.instance_id, instance_id.to_string());
    assert_eq!(verified.converted_tenant_versions, 2);

    let target_conn = Connection::open(staged_root.join("control.sqlite")).unwrap();
    // V20: failed idempotency row dropped; complete row retained.
    let idem_keys: Vec<String> = target_conn
        .prepare("SELECT idempotency_key FROM control_idempotency ORDER BY idempotency_key")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(idem_keys, vec!["complete-key".to_owned()]);

    // V22: tombstoned consumer dropped; draining-paused consumer mapped to 'paused'.
    let consumers: Vec<(String, String)> = target_conn
        .prepare("SELECT id, state FROM queue_consumers ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        consumers,
        vec![(consumer_active.to_string(), "paused".to_owned())]
    );

    // V22: only active deployment's max activation_generation cron survives.
    let crons: Vec<String> = target_conn
        .prepare("SELECT id FROM cron_activations ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(crons, vec![cron_v2_gen2]);

    let reopened = PlatformStorage::bootstrap(&storage_config(&staged_root), &SystemClock).unwrap();
    assert_eq!(reopened.identity().instance_id, instance_id);
    drop(reopened);

    // 1-F14: A second copy migration from the already-migrated root MUST preserve version_legacy_digests.
    let legacy_before: Vec<(String, i64, Vec<u8>)> = target_conn
        .prepare(
            "SELECT version_id, source_loader_schema_version, source_worker_code_sha256
             FROM version_legacy_digests ORDER BY version_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(legacy_before.len(), 2);
    drop(target_conn);

    let staged_root_2 = staged_temp.path().join("staged-second");
    let verified_2 = migrate_data_root_to_staging(&CopyMigrationRequest {
        source_data_dir: staged_root.clone(),
        staged_target_dir: staged_root_2.clone(),
        master_key_file: staged_root.join("keys/master.key"),
        master_key_env: None,
        busy_timeout_ms: 5_000,
        min_free_bytes: 0,
        expected_workerd_version: None,
        version_conversions: std::collections::HashMap::new(),
        now_ms: 900,
    })
    .unwrap();
    assert_eq!(verified_2.converted_tenant_versions, 0);
    let conn2 = Connection::open(staged_root_2.join("control.sqlite")).unwrap();
    let legacy_after: Vec<(String, i64, Vec<u8>)> = conn2
        .prepare(
            "SELECT version_id, source_loader_schema_version, source_worker_code_sha256
             FROM version_legacy_digests ORDER BY version_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(legacy_after, legacy_before);
}

#[test]
fn direct_bootstrap_refuses_missing_master_key_without_generating_replacement() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    drop(storage);

    fs::remove_file(&config.master_key_file).unwrap();
    assert!(!config.master_key_file.exists());
    let err = PlatformStorage::bootstrap(&config, &SystemClock).unwrap_err();
    assert_eq!(err.code(), ErrorCode::MasterKeyMismatch);
    assert!(
        !config.master_key_file.exists(),
        "bootstrap must not generate a replacement master key for an existing root"
    );
}

#[test]
fn direct_bootstrap_rejects_missing_master_key_id_without_generating_key() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    drop(storage);

    let conn = Connection::open(root.join("control.sqlite")).unwrap();
    conn.execute("DELETE FROM platform_meta WHERE key = 'master_key_id'", [])
        .unwrap();
    drop(conn);
    fs::remove_file(&config.master_key_file).unwrap();

    let err = PlatformStorage::bootstrap(&config, &SystemClock).unwrap_err();
    assert_eq!(err.code(), ErrorCode::ConfigInvalid);
    assert!(
        !config.master_key_file.exists(),
        "1-R11: bootstrap must not generate a replacement key when master_key_id is missing"
    );
}

#[test]
fn preflight_inventory_collects_ai_search_items_and_backup_manifests() {
    let (_tmp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;

    let ns_id = ResourceId::generate();
    let ai_id = ResourceId::generate();
    let kv_id = ResourceId::generate();
    let d1_id = ResourceId::generate();
    let kv_bk_id = uuid::Uuid::now_v7().hyphenated().to_string();
    let d1_bk_id = uuid::Uuid::now_v7().hyphenated().to_string();
    let kv_key = format!("sys/kv-backups/{kv_id}/{kv_bk_id}/data.sqlite");
    let d1_key = format!("sys/d1-backups/{d1_id}/{d1_bk_id}/data.sqlite");
    let digest = [0x42_u8; 32];
    let ai_digest = [0x77_u8; 32];

    storage
        .db()
        .with_immediate(|tx| {
            tx.execute(
                "INSERT INTO resources(id,kind,name,state,availability,spec_generation,driver_schema_version,created_at_ms,updated_at_ms)
                 VALUES(?1,'ai_search_namespace','ai-ns','creating','healthy',1,1,1,1)",
                [ns_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO ai_search_namespaces(resource_id,created_at_ms) VALUES(?1,1)",
                [ns_id],
            )
            .unwrap();
            tx.execute(
                "UPDATE resources SET state = 'ready' WHERE id = ?1",
                [ns_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO resources(id,kind,name,state,availability,spec_generation,driver_schema_version,created_at_ms,updated_at_ms)
                 VALUES(?1,'ai_search_instance','ai-inst','creating','healthy',1,2,1,1)",
                [ai_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO ai_search_instances(resource_id,namespace_resource_id,instance_key,storage_key,schema_version,model_contract_sha256,created_at_ms)
                 VALUES(?1,?2,'inst-1',?3,2,?4,1)",
                rusqlite::params![
                    ai_id,
                    ns_id,
                    format!("v1/{instance_id}/{ai_id}/data.sqlite"),
                    ai_digest.as_slice(),
                ],
            )
            .unwrap();
            tx.execute(
                "UPDATE resources SET state = 'ready' WHERE id = ?1",
                [ai_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO resources(id,kind,name,state,availability,spec_generation,driver_schema_version,created_at_ms,updated_at_ms)
                 VALUES(?1,'kv_namespace','kv-1','creating','healthy',1,1,1,1)",
                [kv_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO kv_namespaces(resource_id,storage_key,schema_version,quota_bytes,created_at_ms)
                 VALUES(?1,?2,1,268435456,1)",
                rusqlite::params![kv_id, format!("v1/{instance_id}/{kv_id}/data.sqlite")],
            )
            .unwrap();
            tx.execute(
                "UPDATE resources SET state = 'ready' WHERE id = ?1",
                [kv_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO kv_backups(id,source_resource_id,state,object_key,sha256,size_bytes,kv_schema_version,created_at_ms,completed_at_ms,idempotency_key,request_fingerprint)
                 VALUES(?1,?2,'ready',?3,?4,128,1,1,2,'idem-kv',?4)",
                rusqlite::params![kv_bk_id, kv_id, kv_key, digest.as_slice()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO resources(id,kind,name,state,availability,spec_generation,driver_schema_version,created_at_ms,updated_at_ms)
                 VALUES(?1,'d1_database','d1-1','creating','healthy',1,1,1,1)",
                [d1_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO d1_databases(resource_id,storage_key,schema_version,quota_bytes,created_at_ms)
                 VALUES(?1,?2,1,67108864,1)",
                rusqlite::params![d1_id, format!("v1/{instance_id}/{d1_id}/data.sqlite")],
            )
            .unwrap();
            tx.execute(
                "UPDATE resources SET state = 'ready' WHERE id = ?1",
                [d1_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO d1_backups(id,source_resource_id,state,object_key,sha256,size_bytes,d1_schema_version,sqlite_user_version,created_at_ms,completed_at_ms,idempotency_key,request_fingerprint)
                 VALUES(?1,?2,'ready',?3,?4,256,1,0,1,2,'idem-d1',?4)",
                rusqlite::params![d1_bk_id, d1_id, d1_key, digest.as_slice()],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    drop(storage);

    let ai_dir = root
        .join("ai-search")
        .join(instance_id.to_string())
        .join(ai_id.to_string());
    fs::create_dir_all(&ai_dir).unwrap();
    let mut ai_conn = Connection::open(ai_dir.join("data.sqlite")).unwrap();
    schema_migrations::migrate(&mut ai_conn, DatabaseKind::AiSearch).unwrap();
    ai_conn
        .execute(
            "INSERT INTO instance_meta(singleton,resource_id,model_contract_sha256,model_contract_json,public_config_json,dimensions,vector_enabled,keyword_enabled,active_index_generation,active_epoch,config_generation,created_at_ms,updated_at_ms)
             VALUES(1,?1,?2,CAST('{}' AS BLOB),CAST('{}' AS BLOB),0,0,1,1,1,1,1,1)",
            rusqlite::params![ai_id.to_string(), ai_digest.as_slice()],
        )
        .unwrap();
    ai_conn
        .execute(
            "INSERT INTO items(id,source,key,status,active_generation,desired_generation,metadata_json,created_at_ms,updated_at_ms)
             VALUES('item-1','builtin','doc.txt','completed',1,1,CAST('{}' AS BLOB),1,1)",
            [],
        )
        .unwrap();
    ai_conn
        .execute(
            "INSERT INTO item_generations(item_id,generation,index_generation,state,object_key,object_sha256,object_size,content_type,created_at_ms,completed_at_ms)
             VALUES('item-1',1,1,'completed','sys/ai-search/doc.txt',?1,512,'text/plain',1,2)",
            [ai_digest.as_slice()],
        )
        .unwrap();
    drop(ai_conn);

    let report = PlatformStorage::preflight_upgrade_report(
        &config,
        PreflightLimits {
            require_initialized: true,
            min_free_bytes: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let refs = &report.inventory.unwrap().immutable_references;
    assert!(
        refs.iter()
            .any(|r| r.role == "ai_search_object" && r.object_key == "sys/ai-search/doc.txt"),
        "1-R8: AI Search item_generations object ref must be collected: {refs:?}"
    );
    assert!(
        refs.iter().any(|r| r.role == "kv_backup_manifest"
            && r.object_key
                .ends_with(&format!("/{kv_bk_id}/manifest.json"))),
        "1-R8: KV backup manifest must be collected: {refs:?}"
    );
    assert!(
        refs.iter().any(|r| r.role == "d1_backup_manifest"
            && r.object_key
                .ends_with(&format!("/{d1_bk_id}/manifest.json"))),
        "1-R8: D1 backup manifest must be collected: {refs:?}"
    );
}
