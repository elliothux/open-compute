//! R8.3 Batch 6B tests for workerd KV DO actor ID derivation and offline KV-to-DO migration.

use super::{storage_config, unique_root};
use crate::PlatformStorage;
use crate::kv::{
    KV_DO_INLINE_LIMIT_BYTES, KV_DO_UNIQUE_KEY, KV_SCHEMA_VERSION, KvDoNamespaceMigrationRequest,
    KvEngine, KvNamespaceRepository, KvPaths, KvPutOptions, canonical_metadata,
    migrate_legacy_kv_namespace_to_workerd_do, migrate_storage_legacy_kv_to_workerd_do,
    workerd_actor_id_hex, workerd_kv_actor_sqlite_path, workerd_kv_alarm_metadata_path,
    workerd_kv_blobs_root, workerd_kv_do_storage_root, workerd_kv_namespace_name,
};
use crate::resources::{ReserveResourceCreate, ResourceCreateReservation, ResourceRepository};
use crate::upgrade_migrate::{CopyMigrationRequest, migrate_data_root_to_staging};
use crate::upgrade_preflight::{PreflightFindingCategory, PreflightLimits, PreflightStatus};
use open_compute_core::clock::SystemClock;
use open_compute_core::{BindingKind, ErrorCode, InstanceId, RequestId, ResourceId};
use rusqlite::{Connection, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn assert_no_wal_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        assert!(
            fs::symlink_metadata(Path::new(&os)).is_err(),
            "unexpected SQLite sidecar remained: {}",
            Path::new(&os).display()
        );
    }
}

fn create_ready_kv_resource(
    storage: &PlatformStorage,
    name: &str,
    with_legacy_db: bool,
) -> (ResourceId, Option<KvEngine>) {
    let instance_id = storage.identity().instance_id;
    let resource_id = ResourceId::generate();
    let fingerprint = storage.crypto().fingerprint_request(name.as_bytes());
    let resources = ResourceRepository::new(storage.db());
    let created = match resources
        .reserve_create(
            &ReserveResourceCreate {
                instance_id,
                resource_id,
                kind: BindingKind::KvNamespace,
                name,
                idempotency_key: name,
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &fingerprint,
                driver_schema_version: KV_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 1_000,
                expires_at_ms: 10_000,
            },
            100,
        )
        .unwrap()
    {
        ResourceCreateReservation::Reserved(record) => record,
        other => panic!("unexpected reservation outcome: {other:?}"),
    };
    let kv_repo = KvNamespaceRepository::new(storage.db());
    let storage_key = KvPaths::storage_key(instance_id, resource_id);
    let record = kv_repo
        .ensure_namespace(&created, &storage_key, KV_SCHEMA_VERSION, 256 * 1024 * 1024)
        .unwrap();
    let engine = if with_legacy_db {
        let paths = KvPaths::open(storage.data_dir().root()).unwrap();
        let staging = paths.create_namespace_staging(resource_id).unwrap();
        let staged_db = staging.join("data.sqlite");
        let _ = KvEngine::create(
            &staged_db,
            instance_id,
            resource_id,
            1_000,
            256 * 1024 * 1024,
        )
        .unwrap();
        paths
            .publish_staging(&staging, instance_id, resource_id)
            .unwrap();
        let live_db = paths.database_path(instance_id, resource_id);
        Some(
            KvEngine::from_record(
                live_db,
                &record,
                std::sync::Arc::new(crate::kv::KvConnectionPool::new(2)),
            )
            .unwrap(),
        )
    } else {
        None
    };
    resources.mark_ready(resource_id, 1_001).unwrap();
    (resource_id, engine)
}

#[test]
fn workerd_actor_id_hex_matches_real_workerd_vectors() {
    // Exact actor filenames observed from pinned `workerd 2026-12-01`
    // (`third_party/workerd/src/workerd/server/actor-id-impl.c++` and
    // `.temp/r8-2-prototype/data-acceptance/kv-do/open-compute-kv-v1/metadata.sqlite`).
    let vectors = [
        (
            "a086c4ef1877056cc66b6053c43bd32c",
            "5533f3e7c82eed14797632ef5455a69e769914f988f4f2a3fbabc504ef88893b",
        ),
        (
            "0ba83d50d1fcbc1b7f10a296a13da234",
            "76faef15d65bbb11438d6a9dee0cce0da399fc152ecb13bbffb39b36f57cd1b5",
        ),
        (
            "66ed07611a83ac4ce2d3a09c4095ecea",
            "9120c641947bd723307e6d1019cc2ae3006df68455abf6faa375005f38968c05",
        ),
    ];
    for (name, expected_hex) in vectors {
        let actual = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, name);
        assert_eq!(actual, expected_hex, "actor ID mismatch for {name}");
        assert_eq!(actual.len(), 64);
        assert!(
            actual
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
    }

    let inst_a = InstanceId::generate();
    let inst_b = InstanceId::generate();
    let res = ResourceId::generate();
    let name_a = workerd_kv_namespace_name(inst_a, res);
    let name_b = workerd_kv_namespace_name(inst_b, res);
    assert_eq!(name_a, format!("{inst_a}:{res}"));
    assert_ne!(
        workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &name_a),
        workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &name_b)
    );
    assert_ne!(
        workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &name_a),
        workerd_actor_id_hex("open-compute-kv-v2", &name_a)
    );
}

#[test]
fn offline_kv_namespace_migration_covers_inline_blobs_metadata_ttls_wal_and_idempotency() {
    let (_temp, root) = unique_root();
    fs::create_dir_all(&root).unwrap();
    let instance_id = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let paths = KvPaths::open(&root).unwrap();
    let staging = paths.create_namespace_staging(resource_id).unwrap();
    let staged_db = staging.join("data.sqlite");
    let _ = KvEngine::create(
        &staged_db,
        instance_id,
        resource_id,
        1_000,
        256 * 1024 * 1024,
    )
    .unwrap();
    paths
        .publish_staging(&staging, instance_id, resource_id)
        .unwrap();
    let legacy_db = paths.database_path(instance_id, resource_id);

    let now_ms: i64 = 1_750_000_000_000;
    let soon_exp_ms = now_ms + 120_000;
    let later_exp_ms = now_ms + 300_000;
    let boundary_inline = vec![0x41_u8; KV_DO_INLINE_LIMIT_BYTES];
    let boundary_blob = vec![0x42_u8; KV_DO_INLINE_LIMIT_BYTES + 1];
    let shared_large_payload = vec![0x7E_u8; 128 * 1024];
    let expired_large_payload = vec![0x99_u8; 96 * 1024];
    let meta_small = canonical_metadata(&json!({"z": 1, "a": [true, null]})).unwrap();
    let meta_big = canonical_metadata(&json!({"kind": "blob", "size": 131_072})).unwrap();

    // Seed legacy DB directly (including already-expired rows and uncheckpointed WAL writes).
    {
        let conn = Connection::open(&legacy_db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        for (key, value, exp, meta) in [
            ("empty-val", Vec::new(), None, None),
            (
                "small-ttl",
                b"hello-kv".to_vec(),
                Some(soon_exp_ms),
                Some(meta_small.clone()),
            ),
            ("boundary-inline", boundary_inline.clone(), None, None),
            (
                "boundary-blob",
                boundary_blob.clone(),
                Some(later_exp_ms),
                None,
            ),
            (
                "big-a",
                shared_large_payload.clone(),
                None,
                Some(meta_big.clone()),
            ),
            ("big-b", shared_large_payload.clone(), None, None),
            ("expired-past", b"gone".to_vec(), Some(now_ms - 1), None),
            (
                "expired-exact-blob",
                expired_large_payload,
                Some(now_ms),
                None,
            ),
        ] {
            conn.execute(
                "INSERT INTO kv_entries(key, value, expires_at_ms, metadata_json, updated_at_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![key.as_bytes(), value, exp, meta, now_ms - 10_000],
            )
            .unwrap();
        }
        // Keep connection open in WAL mode while migrating to prove online backup sees
        // uncheckpointed WAL frames without mutating source!
        let src_bytes_before = Sha256::digest(fs::read(&legacy_db).unwrap());

        let kv_do_root = workerd_kv_do_storage_root(&root);
        let kv_blobs_root = workerd_kv_blobs_root(&root);
        let outcome = migrate_legacy_kv_namespace_to_workerd_do(&KvDoNamespaceMigrationRequest {
            legacy_db_path: &legacy_db,
            kv_do_storage_root: &kv_do_root,
            kv_blobs_root: &kv_blobs_root,
            instance_id,
            resource_id,
            now_ms,
            busy_timeout_ms: 5_000,
        })
        .unwrap();

        let src_bytes_after = Sha256::digest(fs::read(&legacy_db).unwrap());
        assert_eq!(src_bytes_before, src_bytes_after);
        drop(conn);

        assert!(!outcome.skipped_existing);
        assert_eq!(outcome.resource_id, resource_id);
        assert_eq!(
            outcome.namespace_name,
            workerd_kv_namespace_name(instance_id, resource_id)
        );
        assert_eq!(
            outcome.actor_hex,
            workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &outcome.namespace_name)
        );
        assert_eq!(outcome.migrated_keys, 6);
        assert_eq!(outcome.inline_keys, 3);
        assert_eq!(outcome.blob_keys, 3);
        assert_eq!(outcome.skipped_expired_keys, 2);
        assert_eq!(outcome.scheduled_alarm_ms, Some(soon_exp_ms));

        let actor_db = workerd_kv_actor_sqlite_path(&kv_do_root, &outcome.actor_hex);
        let alarm_db = workerd_kv_alarm_metadata_path(&kv_do_root);
        assert!(actor_db.is_file());
        assert!(alarm_db.is_file());
        assert_no_wal_sidecars(&actor_db);
        assert_no_wal_sidecars(&alarm_db);

        // Verify exact kv.js schema, page_size=4096, journal_mode=WAL, entries, blobs, _cf_METADATA.
        let target = Connection::open(&actor_db).unwrap();
        let page_size: i64 = target
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .unwrap();
        let journal_mode: String = target
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        let quick_check: String = target
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .unwrap();
        assert_eq!(page_size, 4096);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(quick_check, "ok");

        let schema_v: i64 = target
            .query_row("SELECT v FROM schema", [], |row| row.get(0))
            .unwrap();
        let clock_v: i64 = target
            .query_row("SELECT v FROM clock", [], |row| row.get(0))
            .unwrap();
        let garbage_count: i64 = target
            .query_row("SELECT COUNT(*) FROM garbage", [], |row| row.get(0))
            .unwrap();
        let has_exp_index: bool = target
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='entries_expiration')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(schema_v, 1);
        assert_eq!(clock_v, 0);
        assert_eq!(garbage_count, 0);
        assert!(has_exp_index);

        let mut stmt = target
            .prepare("SELECT key, value, blob, expiration, metadata FROM entries ORDER BY key")
            .unwrap();
        let mut by_key = BTreeMap::new();
        for row in stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .unwrap()
        {
            let (k, v, b, e, m) = row.unwrap();
            by_key.insert(k, (v, b, e, m));
        }
        drop(stmt);
        assert_eq!(by_key.len(), 6);
        assert!(!by_key.contains_key("expired-past"));
        assert!(!by_key.contains_key("expired-exact-blob"));

        // Inline checks.
        assert_eq!(by_key["empty-val"], (Some(Vec::new()), None, None, None));
        assert_eq!(
            by_key["small-ttl"],
            (
                Some(b"hello-kv".to_vec()),
                None,
                Some(soon_exp_ms),
                Some(String::from_utf8(meta_small).unwrap()),
            )
        );
        assert_eq!(
            by_key["boundary-inline"],
            (Some(boundary_inline), None, None, None)
        );

        // External > 64 KiB blob checks (and distinct blob paths for identical large payloads!).
        let (v_bound, b_bound, e_bound, m_bound) = &by_key["boundary-blob"];
        assert!(v_bound.is_none());
        assert_eq!(*e_bound, Some(later_exp_ms));
        assert!(m_bound.is_none());
        let b_bound = b_bound.as_ref().unwrap();
        assert!(b_bound.starts_with(&format!("{}/b/", outcome.actor_hex)));
        assert_eq!(
            fs::read(kv_blobs_root.join(b_bound)).unwrap(),
            boundary_blob
        );

        let (v_a, b_a, _, m_a) = &by_key["big-a"];
        let (v_b, b_b, _, _) = &by_key["big-b"];
        assert!(v_a.is_none() && v_b.is_none());
        assert_eq!(
            m_a.as_deref(),
            Some(std::str::from_utf8(&meta_big).unwrap())
        );
        let b_a = b_a.as_ref().unwrap();
        let b_b = b_b.as_ref().unwrap();
        assert_ne!(
            b_a, b_b,
            "identical >64 KiB values under distinct keys must not alias one kv.js blob file"
        );
        assert_eq!(
            fs::read(kv_blobs_root.join(b_a)).unwrap(),
            shared_large_payload
        );
        assert_eq!(
            fs::read(kv_blobs_root.join(b_b)).unwrap(),
            shared_large_payload
        );

        // Exactly 3 blob files exist (expired 96 KiB entry did NOT write a blob).
        let blob_dir = kv_blobs_root.join(&outcome.actor_hex).join("b");
        assert_eq!(fs::read_dir(&blob_dir).unwrap().count(), 3);

        // Verify _cf_METADATA and metadata.sqlite _cf_ALARM have min_exp_ms * 1_000_000.
        let expected_alarm_ns = soon_exp_ms * 1_000_000;
        let meta_alarm_ns: i64 = target
            .query_row("SELECT value FROM _cf_METADATA WHERE key = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(meta_alarm_ns, expected_alarm_ns);

        let alarm_conn = Connection::open(&alarm_db).unwrap();
        let (sched_ns, actor_name): (i64, String) = alarm_conn
            .query_row(
                "SELECT scheduled_time, actor_name FROM _cf_ALARM WHERE actor_id = ?1",
                [&outcome.actor_hex],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sched_ns, expected_alarm_ns);
        assert_eq!(actor_name, outcome.namespace_name);
        drop(alarm_conn);

        // Simulate post-boot workerd write, then verify idempotent re-run preserves live DO data.
        target
            .execute(
                "INSERT INTO entries(key, value, blob, expiration, metadata)
                 VALUES('post-boot', ?1, NULL, NULL, NULL)",
                [b"live-write".as_slice()],
            )
            .unwrap();
        drop(target);

        let second = migrate_legacy_kv_namespace_to_workerd_do(&KvDoNamespaceMigrationRequest {
            legacy_db_path: &legacy_db,
            kv_do_storage_root: &kv_do_root,
            kv_blobs_root: &kv_blobs_root,
            instance_id,
            resource_id,
            now_ms,
            busy_timeout_ms: 5_000,
        })
        .unwrap();
        assert!(second.skipped_existing);
        assert_eq!(second.migrated_keys, 0);

        let after_second = Connection::open(&actor_db).unwrap();
        let live_val: Vec<u8> = after_second
            .query_row(
                "SELECT value FROM entries WHERE key = 'post-boot'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_val, b"live-write");
    }
}

#[test]
fn instance_kv_migration_is_idempotent_passes_preflight_and_supports_hybrid_r5_copy() {
    let (_temp, root) = unique_root();
    let config = storage_config(&root);
    let storage = PlatformStorage::bootstrap(&config, &SystemClock).unwrap();
    let instance_id = storage.identity().instance_id;

    let (ns_ttl, engine_ttl) = create_ready_kv_resource(&storage, "kv-with-ttl", true);
    let (ns_plain, engine_plain) = create_ready_kv_resource(&storage, "kv-plain", true);
    let (_ns_lazy, _) = create_ready_kv_resource(&storage, "kv-lazy-hybrid", false);

    let now_ms: i64 = 1_760_000_000_000;
    let ttl_ms = now_ms + 90_000;
    let big_value = vec![0x5A_u8; 80 * 1024];

    engine_ttl
        .as_ref()
        .unwrap()
        .put(
            "session",
            b"abc",
            &KvPutOptions {
                expires_at_ms: Some(ttl_ms),
                metadata_json: Some(canonical_metadata(&json!({"v": 1})).unwrap()),
            },
            now_ms,
        )
        .unwrap();
    engine_ttl
        .as_ref()
        .unwrap()
        .put("blob-key", &big_value, &KvPutOptions::default(), now_ms)
        .unwrap();
    engine_plain
        .as_ref()
        .unwrap()
        .put("static-key", b"plain", &KvPutOptions::default(), now_ms)
        .unwrap();
    drop(engine_ttl);
    drop(engine_plain);

    // First pre-boot migration converts both legacy DBs and skips lazy Hybrid namespace.
    let first = migrate_storage_legacy_kv_to_workerd_do(&storage, now_ms).unwrap();
    assert_eq!(first.migrated_namespaces, 2);
    assert_eq!(first.skipped_existing_namespaces, 0);
    assert_eq!(first.skipped_missing_legacy_namespaces, 1);
    assert_eq!(first.migrated_keys, 3);
    assert_eq!(first.blob_keys, 1);

    // Plain namespace without TTL has no _cf_METADATA table and is absent from _cf_ALARM.
    let kv_do_root = workerd_kv_do_storage_root(&root);
    let plain_hex = workerd_actor_id_hex(
        KV_DO_UNIQUE_KEY,
        &workerd_kv_namespace_name(instance_id, ns_plain),
    );
    let ttl_hex = workerd_actor_id_hex(
        KV_DO_UNIQUE_KEY,
        &workerd_kv_namespace_name(instance_id, ns_ttl),
    );
    let plain_conn =
        Connection::open(workerd_kv_actor_sqlite_path(&kv_do_root, &plain_hex)).unwrap();
    let has_meta: bool = plain_conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_cf_METADATA')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!has_meta);
    drop(plain_conn);

    let alarm_conn = Connection::open(workerd_kv_alarm_metadata_path(&kv_do_root)).unwrap();
    let alarm_actors: Vec<String> = alarm_conn
        .prepare("SELECT actor_id FROM _cf_ALARM ORDER BY actor_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(alarm_actors, vec![ttl_hex.clone()]);
    drop(alarm_conn);

    // Second run is strictly idempotent.
    let second = migrate_storage_legacy_kv_to_workerd_do(&storage, now_ms).unwrap();
    assert_eq!(second.migrated_namespaces, 0);
    assert_eq!(second.skipped_existing_namespaces, 2);
    assert_eq!(second.skipped_missing_legacy_namespaces, 1);

    drop(storage);

    // Remove legacy SQLite files; preflight on the Hybrid root still passes CompatibleInPlace.
    for id in [ns_ttl, ns_plain] {
        fs::remove_file(root.join(format!("kv/{instance_id}/{id}/data.sqlite"))).unwrap();
    }
    let report =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(report.status, PreflightStatus::CompatibleInPlace);

    // Hybrid -> Hybrid R5 copy migration copies DO SQLite + external blobs + _cf_ALARM cleanly.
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
        now_ms,
    })
    .unwrap();
    assert_eq!(verified.preserved_kv_namespaces, 3);
    assert_eq!(verified.preserved_kv_keys, 3);

    let staged_do_root = workerd_kv_do_storage_root(&staged_root);
    let staged_blobs_root = workerd_kv_blobs_root(&staged_root);
    let staged_ttl_db = workerd_kv_actor_sqlite_path(&staged_do_root, &ttl_hex);
    let staged_alarm_db = workerd_kv_alarm_metadata_path(&staged_do_root);
    assert_no_wal_sidecars(&staged_ttl_db);
    assert_no_wal_sidecars(&staged_alarm_db);
    let staged_conn = Connection::open(&staged_ttl_db).unwrap();
    let blob_rel: String = staged_conn
        .query_row(
            "SELECT blob FROM entries WHERE key = 'blob-key'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        fs::read(staged_blobs_root.join(&blob_rel)).unwrap(),
        big_value
    );
    drop(staged_conn);
    let staged_alarm_conn = Connection::open(&staged_alarm_db).unwrap();
    let (staged_sched_ns, staged_actor_name): (i64, String) = staged_alarm_conn
        .query_row(
            "SELECT scheduled_time, actor_name FROM _cf_ALARM WHERE actor_id = ?1",
            [&ttl_hex],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(staged_sched_ns, ttl_ms * 1_000_000);
    assert_eq!(
        staged_actor_name,
        workerd_kv_namespace_name(instance_id, ns_ttl)
    );
    drop(staged_alarm_conn);

    // Corrupting (deleting) a referenced external blob is caught by Hybrid preflight as Corruption.
    fs::remove_file(workerd_kv_blobs_root(&root).join(&blob_rel)).unwrap();
    let broken =
        PlatformStorage::preflight_upgrade_report(&config, PreflightLimits::default()).unwrap();
    assert_eq!(broken.status, PreflightStatus::Corrupt);
    assert!(
        broken
            .findings
            .iter()
            .any(|f| f.category == PreflightFindingCategory::Corruption)
    );
}

#[test]
fn offline_kv_migration_rejects_identity_mismatch_without_publishing_partial_do_file() {
    let (_temp, root) = unique_root();
    fs::create_dir_all(&root).unwrap();
    let instance_id = InstanceId::generate();
    let other_instance = InstanceId::generate();
    let resource_id = ResourceId::generate();
    let paths = KvPaths::open(&root).unwrap();
    let staging = paths.create_namespace_staging(resource_id).unwrap();
    let staged_db = staging.join("data.sqlite");
    let _ = KvEngine::create(
        &staged_db,
        instance_id,
        resource_id,
        1_000,
        256 * 1024 * 1024,
    )
    .unwrap();
    paths
        .publish_staging(&staging, instance_id, resource_id)
        .unwrap();

    let kv_do_root = workerd_kv_do_storage_root(&root);
    let kv_blobs_root = workerd_kv_blobs_root(&root);
    let err = migrate_legacy_kv_namespace_to_workerd_do(&KvDoNamespaceMigrationRequest {
        legacy_db_path: &paths.database_path(instance_id, resource_id),
        kv_do_storage_root: &kv_do_root,
        kv_blobs_root: &kv_blobs_root,
        instance_id: other_instance,
        resource_id,
        now_ms: 2_000,
        busy_timeout_ms: 5_000,
    })
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::MigrationFailed);

    let ns_dir = kv_do_root.join(KV_DO_UNIQUE_KEY);
    assert_eq!(fs::read_dir(&ns_dir).unwrap().count(), 0);
}
