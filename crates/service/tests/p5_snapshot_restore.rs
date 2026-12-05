//! Focused Vectorize and AI Search snapshot/restore regression.

#[path = "p1_snapshot_restore/p5_search.rs"]
mod p5_search;

use open_compute_artifacts::{AiSearchObjectStore, MockS3, ObjectBackend, resolve_s3_credentials};
use open_compute_core::SystemClock;
use open_compute_service::backup_cli::{backup_create, backup_inspect, backup_restore};
use open_compute_service::config_load::load_platform_config;
use open_compute_storage::PlatformStorage;
use open_compute_storage::ai_search::{AiSearchParseCache, AiSearchParseCacheKey, AiSearchPaths};
use open_compute_storage::inspect::inspect_control_inventory;
use open_compute_storage::scheduler::SchedulerStore;
use sha2::{Digest as _, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).expect("write fixture");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("fixture mode");
}

fn write_config(
    root: &Path,
    name: &str,
    data_dir: &Path,
    master_key: &Path,
    access_key: &Path,
    secret_key: &Path,
    endpoint: &str,
) -> PathBuf {
    let path = root.join(format!("{name}.toml"));
    fs::write(
        &path,
        format!(
            r#"
[auth]

[data]
path = "{}"
master_key_file = "{}"

[storage]
backend = "s3"
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_file = "{}"
secret_access_key_file = "{}"
prefix = "system/"
max_retries = 1
retry_backoff_ms = 10
connect_timeout_ms = 500
request_timeout_ms = 2000

[runtime]
"#,
            data_dir.display(),
            master_key.display(),
            access_key.display(),
            secret_key.display(),
        ),
    )
    .expect("config");
    path
}

#[test]
fn p5_vectorize_and_ai_search_snapshot_restore_is_complete_and_fail_closed() {
    std::thread::Builder::new()
        .name("p5-snapshot-restore".to_owned())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(snapshot_restore());
        })
        .expect("P5 snapshot thread")
        .join()
        .expect("P5 snapshot thread result");
}

async fn snapshot_restore() {
    let temp = TempDir::new().expect("temp");
    let root = fs::canonicalize(temp.path()).expect("canonical temp");
    let mock = MockS3::spawn("open-compute").await;
    let access_key = root.join("s3-access-key");
    let secret_key = root.join("s3-secret-key");
    write_mode(&access_key, b"AKIAEXAMPLEKEYID01", 0o600);
    write_mode(
        &secret_key,
        b"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        0o600,
    );
    let master_key = root.join("recovery-master.key");
    let source_data = root.join("source-data");
    fs::create_dir(&source_data).expect("source data");
    let source_config = write_config(
        &root,
        "source",
        &source_data,
        &master_key,
        &access_key,
        &secret_key,
        &mock.endpoint,
    );
    let source = load_platform_config(&source_config).expect("source config");
    let s3 = source.config.object_storage.as_s3().expect("S3 config");
    let credentials = resolve_s3_credentials(s3).expect("S3 credentials");
    let client = ObjectBackend::connect_s3(
        s3,
        &credentials,
        source.config.hardening.max_snapshot_file_bytes,
    )
    .expect("S3 client");
    let object_backend_kind = client.kind();
    let object_authority_sha256 = client.authority_sha256();
    let objects = AiSearchObjectStore::new(client);
    let storage =
        PlatformStorage::bootstrap(&source.config.data, &SystemClock).expect("source storage");
    storage
        .bind_object_authority(object_backend_kind, &object_authority_sha256)
        .expect("bind object authority");
    let scheduler_path = storage
        .data_dir()
        .ensure_scheduler_db()
        .expect("scheduler path");
    drop(
        SchedulerStore::open(&scheduler_path, 5_000, 1, storage.identity().instance_id)
            .expect("scheduler"),
    );
    let object_path = root.join("ai-search-object.txt");
    let fixture = p5_search::seed(&storage, &objects, &object_path).await;
    let account = storage.identity().instance_id;
    let cache_path = AiSearchPaths::open(storage.data_dir().root())
        .expect("AI Search paths")
        .parse_cache_path(account, fixture.ai_search_id);
    let cache = AiSearchParseCache::open(&cache_path, 5_000).expect("parse cache");
    let cache_key = AiSearchParseCacheKey::new(
        Sha256::digest(b"snapshot active AI Search chunk").into(),
        31,
        "snapshot.txt",
        "text/plain",
        [7; 32],
    )
    .expect("parse cache key");
    cache
        .put(&cache_key, br#"{"derived":"markdown"}"#, 1_022)
        .expect("cache payload");
    assert!(cache_path.exists());
    drop(cache);
    let inventory = inspect_control_inventory(storage.db()).expect("source inventory");
    assert_eq!(inventory.vectorize_indexes, 1);
    assert_eq!(inventory.ai_search_namespaces, 1);
    assert_eq!(inventory.ai_search_instances, 1);
    drop(storage);

    let snapshot = backup_create(&source, "p5-search-focused")
        .await
        .expect("create snapshot");
    assert!(
        backup_inspect(&source, &snapshot.snapshot_id, true)
            .await
            .expect("verify snapshot")
            .verified
    );

    objects
        .delete_exact(&fixture.object, &fixture.object_key)
        .await
        .expect("remove external object");
    let missing_target = root.join("missing-object-restore");
    let missing_config = write_config(
        &root,
        "missing",
        &missing_target,
        &master_key,
        &access_key,
        &secret_key,
        &mock.endpoint,
    );
    let missing = load_platform_config(&missing_config).expect("missing target config");
    assert!(
        backup_restore(&missing, &snapshot.snapshot_id, &[])
            .await
            .is_err()
    );
    assert!(!missing_target.exists());
    objects
        .put_file(&fixture.object, &object_path)
        .await
        .expect("restore external object");

    let target = root.join("restored-data");
    let restore_config = write_config(
        &root,
        "restore",
        &target,
        &master_key,
        &access_key,
        &secret_key,
        &mock.endpoint,
    );
    let restore = load_platform_config(&restore_config).expect("restore config");
    backup_restore(&restore, &snapshot.snapshot_id, &[])
        .await
        .expect("restore snapshot");
    let restored =
        PlatformStorage::bootstrap(&restore.config.data, &SystemClock).expect("restored storage");
    p5_search::assert_restored(&restored, &fixture);
    assert!(
        !AiSearchPaths::open(restored.data_dir().root())
            .expect("restored AI Search paths")
            .parse_cache_path(account, fixture.ai_search_id)
            .exists(),
        "disposable parse cache must not enter snapshots"
    );
    let inventory = inspect_control_inventory(restored.db()).expect("restored inventory");
    assert_eq!(inventory.vectorize_indexes, 1);
    assert_eq!(inventory.ai_search_namespaces, 1);
    assert_eq!(inventory.ai_search_instances, 1);
    objects
        .verify(&fixture.object, &fixture.object_key)
        .await
        .expect("retained external object");
}

#[tokio::test]
async fn local_snapshot_inspect_rejects_absent_corrupt_and_mismatched_manifests() {
    use open_compute_artifacts::SnapshotObjectStore;
    use open_compute_core::{ErrorCode, ObjectStorageKind};
    use open_compute_storage::data_dir::DataDir;
    use open_compute_storage::inspect::inspect_master_key;
    use open_compute_storage::platform_snapshot::{
        PreparePlatformSnapshotRequest, prepare_platform_snapshot, sign_snapshot_manifest,
    };

    let temp = TempDir::new().unwrap();
    let config = temp.path().canonicalize().unwrap().join("local.toml");
    fs::write(
        &config,
        "[data]\npath = \"state\"\nmaster_key_file = \"state/keys/master.key\"\n\n[storage]\nbackend = \"local\"\n",
    )
    .unwrap();
    let loaded = load_platform_config(&config).unwrap();
    let data = &loaded.config.data;
    let local = loaded.config.object_storage.as_local().unwrap();
    let hardening = &loaded.config.hardening;
    let storage = PlatformStorage::bootstrap(data, &SystemClock).unwrap();
    let instance = storage.identity().instance_id;
    let open_backend =
        || ObjectBackend::open_local(local, instance, hardening.max_snapshot_file_bytes).unwrap();
    let backend = open_backend();
    storage
        .bind_object_authority(backend.kind(), &backend.authority_sha256())
        .unwrap();
    drop(
        SchedulerStore::open(
            &storage.data_dir().ensure_scheduler_db().unwrap(),
            5_000,
            1,
            instance,
        )
        .unwrap(),
    );
    drop(storage);
    let data_dir = DataDir::acquire_existing_offline(data).unwrap();
    let key = inspect_master_key(data).unwrap();
    let objects = SnapshotObjectStore::new(backend, instance);
    let snapshot_id = uuid::Uuid::now_v7().to_string();
    let prepared = prepare_platform_snapshot(
        &data_dir,
        &PreparePlatformSnapshotRequest {
            snapshot_id: &snapshot_id,
            label: "local-manifest-fixture",
            created_at_ms: 1,
            release: open_compute_service::capabilities::platform_capabilities(&loaded.config)
                .unwrap()
                .release,
            master_key_fingerprint: key.fingerprint(),
            object_backend_kind: ObjectStorageKind::Local,
            object_authority_fingerprint: &objects.authority_fingerprint(),
            r2_prefix_fingerprint: &objects.r2_prefix_fingerprint(),
            config_policy_sha256: &"c".repeat(64),
            object_prefix: &objects.object_prefix(&snapshot_id).unwrap(),
            hardening,
            sqlite_busy_timeout_ms: 5_000,
        },
    )
    .unwrap();
    drop(objects);

    let control = data_dir.control_db_path();
    let control_before = fs::read(&control).unwrap();
    let missing = backup_inspect(&loaded, &snapshot_id, false)
        .await
        .unwrap_err();
    assert_eq!(missing.code(), ErrorCode::ObjectStorageUnavailable);
    assert_eq!(missing.message(), "object storage object was not found");
    assert_eq!(fs::read(&control).unwrap(), control_before);

    let error = backup_restore(&loaded, &snapshot_id, &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::RestoreInvalid);
    assert!(
        error
            .message()
            .contains("snapshot restore requires S3 object authority")
    );
    assert_eq!(fs::read(&control).unwrap(), control_before);

    for fault in [
        "invalid-json",
        "wrong-backend",
        "wrong-authority",
        "corrupt-mac",
        "valid",
    ] {
        let objects = SnapshotObjectStore::new(open_backend(), instance);
        let id = uuid::Uuid::now_v7().to_string();
        let prefix = objects.object_prefix(&id).unwrap();
        let mut manifest = prepared.manifest.clone();
        manifest.snapshot_id.clone_from(&id);
        for (index, file) in manifest.files.iter_mut().enumerate() {
            file.object_key = format!("{prefix}{index:06}.bin");
        }
        match fault {
            "wrong-backend" => manifest.object_backend_kind = ObjectStorageKind::S3,
            "wrong-authority" => manifest.object_authority_fingerprint = "0".repeat(64),
            _ => {}
        }
        sign_snapshot_manifest(&mut manifest, &key).unwrap();
        if fault == "corrupt-mac" {
            manifest.label.push('x');
        }
        let bytes = if fault == "invalid-json" {
            b"{".to_vec()
        } else {
            serde_json::to_vec(&manifest).unwrap()
        };
        let limit = hardening.max_snapshot_manifest_bytes;
        objects.put_manifest(&id, &bytes, limit).await.unwrap();
        drop(objects);

        let result = backup_inspect(&loaded, &id, false).await;
        if fault == "valid" {
            assert_eq!(result.unwrap().snapshot_id, id);
        } else {
            assert_eq!(
                result.expect_err(fault).code(),
                ErrorCode::SnapshotInvalid,
                "{fault}"
            );
        }
        let objects = SnapshotObjectStore::new(open_backend(), instance);
        assert_eq!(
            objects.get_manifest(&id, limit).await.unwrap(),
            bytes,
            "{fault}"
        );
        assert_eq!(fs::read(&control).unwrap(), control_before, "{fault}");
        assert!(
            !data.path.join("operations/last-restore.json").exists(),
            "{fault}"
        );
    }
    let objects = SnapshotObjectStore::new(open_backend(), instance);
    assert_eq!(
        objects
            .get_manifest(&snapshot_id, hardening.max_snapshot_manifest_bytes)
            .await
            .unwrap_err()
            .code(),
        ErrorCode::ObjectStorageUnavailable,
    );
}
