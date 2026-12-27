//! End-to-end R8.3 Batch 6C D1 migration, failure, rollback, and R5 recovery Gate:
//!
//! 1. Pre-cutover 6-term `UNION ALL` view blocks upgrade cleanly with `SchemaUnsupported`
//!    WITHOUT mutating the source DB or marking it `D1_DATABASE_CORRUPT` (5-term view
//!    migrates and runs cleanly).
//! 2. Legacy v0.4 D1 DB with uncheckpointed WAL + pre-existing legacy binary SQLite
//!    Time Travel snapshot/bookmark + existing `v1` Worker boots into Hybrid `ocd` with
//!    zero rebuild/redeploy; bidirectional Worker <-> `/client/v4` `query`/`raw`/`export`/`import`,
//!    `num_tables`/`file_size` stats, and Time Travel restore (both legacy binary & new SQL
//!    snapshots) pass.
//! 3. Post-write `v2 -> v1` Worker rollback + cold `ocd` restart: `v1` reads the new D1 row
//!    written on `v2`.
//! 4. Mid-cutover R5 crash recovery restores original root cleanly & post-write platform
//!    rollback guard (`UPGRADE_RECOVERY_FROZEN`) refuses silent rollback.

#![cfg(feature = "test-support")]

#[allow(
    dead_code,
    reason = "uses process spawn, ready, stop, restart, and config"
)]
#[path = "workflow_support/platform_process.rs"]
mod platform_process;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request};
use md5::Digest as _;
use open_compute_artifacts::{
    ArtifactStore, MapEnv, MockS3, ObjectBackend, R2_MAX_MULTIPART_OBJECT_BYTES,
    resolve_s3_credentials_with,
};
use open_compute_core::config::{DataConfig, PlatformConfig};
use open_compute_core::{
    BindingKind, CanonicalBindingConfig, CanonicalPermissions, ErrorCode, PlatformError, RequestId,
    ResourceAvailability, StartupId, SystemClock, wall_time_ms,
};
use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};
use open_compute_service::release_upgrade::state::{
    UpgradeOperationPhase, read_operation_record, write_operation_record,
};
use open_compute_service::release_upgrade::workflow::{
    PrepareOptions, run_upgrade_prepare, run_upgrade_recover, run_upgrade_switch,
};
use open_compute_service::service_manager::ServiceManager;
use open_compute_service::workerd_d1::prepare_and_migrate_workerd_d1;
use open_compute_storage::PlatformStorage;
use open_compute_storage::d1::{
    D1_DATABASE_SCHEMA_VERSION, D1_DO_UNIQUE_KEY, D1DatabaseRepository, D1Engine, D1Paths,
    D1SnapshotRepository, workerd_actor_id_hex, workerd_d1_actor_sqlite_path,
    workerd_d1_database_name, workerd_d1_do_storage_root,
};
use open_compute_storage::worker_repository::{DeploymentSource, WorkerRepository};
use open_compute_workers::{
    BundleLimits, CanonicalBundle, CreateResourceOutcome, CreateResourceRequest,
    CreateVersionOutcome, CreateVersionRequest, D1ResourceDriver, ModuleInput, ModuleType,
    ResourceController, ResourcePins, RuntimeValidator, ValidationCandidate, VersionBindingInput,
    VersionContent, VersionController, VersionRuntimeFeatures,
};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use url::form_urlencoded;

const DEPLOYER_TOKEN: &str = "workflow-deployer";
const SCRIPT_NAME: &str = "r8-3-d1-mig-worker";

fn worker_source(version_label: &str) -> String {
    format!(
        r#"
export default {{
  async fetch(request, env) {{
    const url = new URL(request.url);
    if (url.pathname === "/d1/read") {{
      const rows = (await env.DB.prepare("SELECT id, label, payload FROM items ORDER BY id").all()).results;
      const viewRows = (await env.DB.prepare("SELECT n FROM v5 ORDER BY n").all()).results;
      return Response.json({{
        version: "{version_label}",
        rows,
        viewCount: viewRows.length,
        viewValues: viewRows.map((r) => r.n),
      }});
    }}
    if (url.pathname === "/d1/write" && request.method === "POST") {{
      const id = Number(url.searchParams.get("id") ?? "10");
      const label = await request.text();
      await env.DB.prepare("INSERT INTO items(id, label, payload) VALUES (?1, ?2, ?3)")
        .bind(id, label, new Uint8Array([0x0A, id & 0xff]))
        .run();
      return Response.json({{ ok: true, version: "{version_label}", id, label }});
    }}
    return new Response("worker:{version_label}:" + url.pathname);
  }}
}};
"#
    )
}

struct OfflineStubValidator(StartupId);

impl RuntimeValidator for OfflineStubValidator {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<StartupId, PlatformError>> + Send + '_>> {
        let id = self.0;
        Box::pin(async move { Ok(id) })
    }

    fn current_generation(&self) -> Option<StartupId> {
        Some(self.0)
    }
}

struct TestServiceManager {
    active: AtomicBool,
}

impl TestServiceManager {
    fn new(active: bool) -> Self {
        Self {
            active: AtomicBool::new(active),
        }
    }
}

impl ServiceManager for TestServiceManager {
    fn install(
        &self,
        _scope: ServiceScope,
        _service_user: Option<&str>,
        _ocd_path: &Path,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn enable(&self, _scope: ServiceScope) -> Result<(), PlatformError> {
        Ok(())
    }

    fn start(&self, _scope: ServiceScope) -> Result<(), PlatformError> {
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    fn stop(&self, _scope: ServiceScope) -> Result<(), PlatformError> {
        self.active.store(false, Ordering::Release);
        Ok(())
    }

    fn restart(&self, _scope: ServiceScope) -> Result<(), PlatformError> {
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    fn uninstall(&self, _scope: ServiceScope) -> Result<(), PlatformError> {
        self.active.store(false, Ordering::Release);
        Ok(())
    }

    fn is_active(&self, _scope: ServiceScope) -> Result<bool, PlatformError> {
        Ok(self.active.load(Ordering::Acquire))
    }

    fn logs(&self, _scope: ServiceScope, _follow: bool) -> Result<String, PlatformError> {
        Ok(String::new())
    }
}

async fn http_call(
    client: &platform_process::Client,
    addr: SocketAddr,
    method: Method,
    host: &str,
    path: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (u16, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"))
        .header("host", host);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let request = builder.body(Body::from(body)).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(30), client.request(request))
        .await
        .expect("HTTP request timed out")
        .expect("HTTP request failed");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(Body::new(response.into_body()), 8 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn deploy_worker_version_via_v4(
    client: &platform_process::Client,
    admin: SocketAddr,
    public_account: &str,
    public_db: &str,
    version_label: &str,
) -> String {
    let source = worker_source(version_label);
    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": "2026-09-08",
        "bindings": [
            { "type": "d1", "name": "DB", "id": public_db }
        ]
    });
    let boundary = format!("----r8-3-d1-boundary-{version_label}");
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"metadata\"\r\n\
             Content-Type: application/json\r\n\r\n\
             {metadata}\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\n\
             Content-Type: application/javascript+module\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(source.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (status, _, bytes) = http_call(
        client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}/versions"),
        Some(DEPLOYER_TOKEN),
        Some(&format!("multipart/form-data; boundary={boundary}")),
        body,
    )
    .await;
    assert_eq!(
        status,
        200,
        "create {version_label} version failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let version_json: Value = serde_json::from_slice(&bytes).unwrap();
    let version_id = version_json["result"]["id"].as_str().unwrap().to_owned();

    let (status, _, bytes) = http_call(
        client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}/deployments"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({
            "strategy": "percentage",
            "versions": [{ "version_id": version_id, "percentage": 100 }]
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "deploy {version_label} failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    version_id
}

fn s3_artifact_store(endpoint: &str, data_root: &Path) -> ArtifactStore {
    let config = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = "{data}"
master_key_file = "{data}/keys/master.key"

[storage]
backend = "s3"
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
r2_prefix = "tenant/r2/"
max_retries = 1
retry_backoff_ms = 10
connect_timeout_ms = 500
request_timeout_ms = 5000
"#,
        data = data_root.to_string_lossy().replace('\\', "/"),
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .unwrap()
    .clone();
    let env = MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "AKIAEXAMPLEKEYID01")
        .with(
            "S3_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
    let creds = resolve_s3_credentials_with(&config, &env).unwrap();
    let backend =
        ObjectBackend::connect_s3(&config, &creds, R2_MAX_MULTIPART_OBJECT_BYTES).unwrap();
    ArtifactStore::new(backend)
}

fn seed_legacy_v04_d1_database(
    storage: &PlatformStorage,
    name: &str,
    with_six_term_view: bool,
) -> (open_compute_core::ResourceId, std::path::PathBuf) {
    let instance_id = storage.identity().instance_id;
    let now = wall_time_ms();
    let quota = open_compute_core::D1Config::default().database_quota_bytes;
    let CreateResourceOutcome::Applied(created) = ResourceController::new(
        storage,
        ResourcePins::new(),
        D1ResourceDriver::new(storage, quota),
    )
    .create(&CreateResourceRequest {
        instance_id,
        kind: BindingKind::D1Database,
        name: name.to_owned(),
        idempotency_key: format!("seed-{name}"),
        driver_schema_version: D1_DATABASE_SCHEMA_VERSION,
        request_id: RequestId::generate(),
        now_ms: now,
    })
    .unwrap() else {
        panic!("unexpected D1 creation replay");
    };
    let resource_id = created.resource_id;
    let paths = D1Paths::open(storage.data_dir().root()).unwrap();
    let legacy_sqlite = paths.database_path(instance_id, resource_id);

    let conn = rusqlite::Connection::open(&legacy_sqlite).unwrap();
    conn.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT NOT NULL, payload BLOB); \
         INSERT INTO items(id, label, payload) VALUES (1, 'from-v04-checkpoint', X'0102'); \
         CREATE VIEW v5 AS \
           SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5;",
    )
    .unwrap();
    if with_six_term_view {
        conn.execute_batch(
            "CREATE VIEW v6 AS \
               SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3 \
               UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6;",
        )
        .unwrap();
    }
    drop(conn);
    (resource_id, legacy_sqlite)
}

/// R8.3 §4 Scenarios 1, 2 & 3:
/// - Scenario 1: 6-term `UNION ALL` view blocks pre-boot migration cleanly with
///   `SchemaUnsupported` without mutating source or marking `D1_DATABASE_CORRUPT`.
/// - Scenario 2: Legacy v0.4 D1 DB (5-term view + uncheckpointed WAL + legacy binary
///   SQLite Time Travel snapshot) + existing `v1` Worker boots into Hybrid `ocd` with
///   zero rebuild/redeploy; bidirectional Worker <-> `/client/v4` `query`/`raw`/`export`/`import`,
///   `num_tables`/`file_size` stats, and Time Travel restore (legacy binary & new SQL) pass.
/// - Scenario 3: Deploy `v2`, write new D1 row on `v2`, cold restart `ocd`, roll back
///   `v2 -> v1`, verify `v1` reads the new D1 row written on `v2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r8_3_d1_scenarios_1_2_3_preflight_wal_timetravel_and_v2_to_v1_rollback() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().canonicalize().unwrap();
    let data = root.join("data");
    let mock = MockS3::spawn("open-compute").await;
    let (public, admin) = platform_process::distinct_addresses();

    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: data.clone(),
                master_key_file: data.join("keys/master.key"),
                ..DataConfig::default()
            },
            &SystemClock,
        )
        .unwrap(),
    );
    let instance_id = storage.identity().instance_id;
    let (d1_resource_id, legacy_d1_sqlite) =
        seed_legacy_v04_d1_database(&storage, "legacy-d1", true);

    // === SCENARIO 1: 6-term UNION ALL view blocks cleanly without marking DB corrupt ===
    let blocked = prepare_and_migrate_workerd_d1(&storage).unwrap_err();
    assert_eq!(
        blocked.code(),
        ErrorCode::SchemaUnsupported,
        "6-term UNION ALL view must fail closed with SchemaUnsupported, got {blocked:?}"
    );
    let catalog = D1DatabaseRepository::new(storage.db())
        .get(instance_id, d1_resource_id)
        .unwrap();
    assert_eq!(
        catalog.resource.availability,
        ResourceAvailability::Healthy,
        "6-term UNION ALL block must NOT mark healthy D1 database D1_DATABASE_CORRUPT"
    );
    let db_name = workerd_d1_database_name(instance_id, d1_resource_id);
    let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &db_name);
    let target_do_sqlite =
        workerd_d1_actor_sqlite_path(&workerd_d1_do_storage_root(&data), &actor_hex);
    assert!(
        !target_do_sqlite.exists(),
        "blocked migration must not publish partial D1 DO sqlite"
    );

    // Drop the 6-term view (keeping the valid 5-term view `v5`), capture a pre-existing
    // legacy binary SQLite Time Travel snapshot at session_version = 1, and add an
    // uncheckpointed WAL write!
    {
        let conn = rusqlite::Connection::open(&legacy_d1_sqlite).unwrap();
        conn.execute_batch("DROP VIEW v6; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let paths = D1Paths::open(&data).unwrap();
    let staging_snap = paths
        .snapshot_staging_path(instance_id, d1_resource_id, 1)
        .unwrap();
    D1Engine::from_record(legacy_d1_sqlite.clone(), &catalog)
        .unwrap()
        .online_backup(&staging_snap)
        .unwrap();
    paths
        .publish_snapshot(&staging_snap, instance_id, d1_resource_id, 1)
        .unwrap();
    let snap_key = D1Paths::snapshot_key(instance_id, d1_resource_id, 1);
    let snap_path = paths
        .resolve_snapshot_key(&snap_key, instance_id, d1_resource_id, 1)
        .unwrap();
    let snap_bytes = fs::read(&snap_path).unwrap();
    assert!(
        snap_bytes.starts_with(b"SQLite format 3\0"),
        "pre-existing snapshot must be legacy binary SQLite format"
    );
    let snap_sha: [u8; 32] = Sha256::digest(&snap_bytes).into();
    let now = wall_time_ms();
    D1SnapshotRepository::new(storage.db())
        .record_completed_snapshot(
            instance_id,
            d1_resource_id,
            1,
            &snap_key,
            &snap_sha,
            snap_bytes.len() as u64,
            now - 5_000,
        )
        .unwrap();
    let legacy_bookmark = storage
        .crypto()
        .seal_d1_bookmark(instance_id, d1_resource_id, 1)
        .unwrap();

    // Write row 2 into an UNCHECKPOINTED WAL on the legacy SQLite file!
    let wal_conn = rusqlite::Connection::open(&legacy_d1_sqlite).unwrap();
    wal_conn
        .execute_batch(
            "PRAGMA journal_mode = WAL; \
             PRAGMA wal_autocheckpoint = 0; \
             INSERT INTO items(id, label, payload) VALUES (2, 'from-uncheckpointed-wal', X'AABB');",
        )
        .unwrap();
    // Hold a reader open briefly and inspect WAL before closing without checkpointing.
    let wal_path = legacy_d1_sqlite.with_extension("sqlite-wal");
    assert!(
        wal_path.is_file() && fs::metadata(&wal_path).unwrap().len() > 0,
        "legacy D1 database must have a non-empty uncheckpointed WAL file"
    );
    // Keep wal_conn open while we also check that a read-only reader locks WAL so close doesn't auto-truncate.
    let wal_reader = rusqlite::Connection::open_with_flags(
        &legacy_d1_sqlite,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    wal_reader
        .execute_batch("BEGIN DEFERRED; SELECT count(*) FROM items;")
        .unwrap();
    drop(wal_conn);
    assert!(
        wal_path.is_file() && fs::metadata(&wal_path).unwrap().len() > 0,
        "WAL must remain uncheckpointed prior to Hybrid ocd boot"
    );
    drop(wal_reader);

    // Seed existing v1 Worker bound to `DB` (NO rebuild/redeploy after boot!).
    let artifacts = s3_artifact_store(&mock.endpoint, &data);
    let worker_host = format!("{SCRIPT_NAME}.{instance_id}.localhost");
    let repo = WorkerRepository::new(storage.db());
    let (worker, _) = repo
        .create_worker(instance_id, SCRIPT_NAME, RequestId::generate(), now, 100)
        .unwrap();
    let v1_bundle = CanonicalBundle::build(
        "index.js",
        vec![ModuleInput {
            name: "index.js".to_owned(),
            module_type: ModuleType::EsModule,
            bytes: worker_source("v1").into_bytes(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    let mut bindings = BTreeMap::new();
    bindings.insert(
        "DB".to_owned(),
        VersionBindingInput {
            kind: BindingKind::D1Database,
            id: d1_resource_id,
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
        },
    );
    let version_controller = VersionController::new(
        &storage,
        artifacts,
        Arc::new(OfflineStubValidator(StartupId::generate())),
        BundleLimits::default(),
    );
    let CreateVersionOutcome::Applied(v1_created) = version_controller
        .create_version(CreateVersionRequest {
            instance_id,
            worker_id: worker.id,
            idempotency_key: "seed-d1-v1".to_owned(),
            content: VersionContent::Worker {
                bundle: v1_bundle.into_bytes().into(),
                assets: None,
            },
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            bindings,
            services: BTreeMap::new(),
            runtime_features: VersionRuntimeFeatures {
                compatibility_date: "2026-09-08".to_owned(),
                ..Default::default()
            },
            queue_consumers: Vec::new(),
            crons: Vec::new(),
            deployment_source: Some(DeploymentSource::VersionsApi),
            observability: None,
            request_id: RequestId::generate(),
            now_ms: now,
        })
        .await
        .unwrap()
    else {
        panic!("unexpected v1 creation replay");
    };
    let v1_version_id = v1_created.version.id;
    repo.create_deployment_checked(
        instance_id,
        worker.id,
        v1_version_id,
        None,
        None,
        DeploymentSource::VersionsApi,
        &BTreeMap::new(),
        None,
        RequestId::generate(),
        now,
        StartupId::generate(),
    )
    .unwrap();
    drop(storage);

    // === SCENARIO 2: Boot Hybrid ocd with ZERO rebuild/redeploy ===
    let config = platform_process::config(&root, &data, &mock.endpoint, public, admin);
    let log = root.join("ocd.log");
    let mut process = platform_process::spawn(&config, &log);
    let client: platform_process::Client =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .build_http();
    platform_process::ready(&client, admin, &mut process).await;

    assert!(
        target_do_sqlite.is_file(),
        "pre-boot migration must materialize D1 DO SQLite at {target_do_sqlite:?}"
    );

    // Discover public account & public D1 database ID via /client/v4.
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        "/client/v4/accounts",
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let accounts: Value = serde_json::from_slice(&bytes).unwrap();
    let public_account = accounts["result"][0]["id"].as_str().unwrap().to_owned();

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let dbs: Value = serde_json::from_slice(&bytes).unwrap();
    let public_db = dbs["result"][0]["uuid"].as_str().unwrap().to_owned();

    // Verify GET /d1/database/{id} reports num_tables & file_size from live DO!
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{public_db}"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let db_info: Value = serde_json::from_slice(&bytes).unwrap();
    // `items` plus the preserved `__open_compute_migrations` ledger (3B-F5).
    assert_eq!(db_info["result"]["num_tables"], 2);
    assert!(db_info["result"]["file_size"].as_u64().unwrap_or(0) > 0);

    // Existing v1 Worker reads BOTH checkpointed row 1, uncheckpointed WAL row 2, AND 5-term view v5!
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/d1/read",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v1 /d1/read failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let read_v1: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(read_v1["version"], "v1");
    assert_eq!(read_v1["viewCount"], 5);
    assert_eq!(read_v1["viewValues"], json!([1, 2, 3, 4, 5]));
    assert_eq!(
        read_v1["rows"],
        json!([
            { "id": 1, "label": "from-v04-checkpoint", "payload": [1, 2] },
            { "id": 2, "label": "from-uncheckpointed-wal", "payload": [170, 187] }
        ])
    );

    // Bidirectional: /client/v4 query writes row 3 -> Worker reads row 3.
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{public_db}/query"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({
            "sql": "INSERT INTO items(id, label, payload) VALUES (3, ?, X'0304')",
            "params": ["from-v4-query"]
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v4 query failed: {}",
        String::from_utf8_lossy(&bytes)
    );

    // Bidirectional: Worker writes row 4 -> /client/v4 raw reads rows 1..4!
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::POST,
        &worker_host,
        "/d1/write?id=4",
        None,
        Some("text/plain"),
        b"from-worker-v1".to_vec(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v1 write failed: {}",
        String::from_utf8_lossy(&bytes)
    );

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{public_db}/raw"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "sql": "SELECT id, label FROM items ORDER BY id" })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v4 raw failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let raw_json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        raw_json["result"][0]["results"]["rows"],
        json!([
            [1, "from-v04-checkpoint"],
            [2, "from-uncheckpointed-wal"],
            [3, "from-v4-query"],
            [4, "from-worker-v1"]
        ])
    );

    // /client/v4 SQL export -> signed download -> create target DB -> import -> verify parity!
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{public_db}/export"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "output_format": "polling", "dump_options": {} })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "export failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let export_json: Value = serde_json::from_slice(&bytes).unwrap();
    let signed_download = url::Url::parse(
        export_json["result"]["result"]["signed_url"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let download_path = format!(
        "{}?{}",
        signed_download.path(),
        signed_download.query().unwrap_or("")
    );
    let (status, _, export_sql) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &download_path,
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(!export_sql.is_empty());

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "name": "imported-copy" }).to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let target_db = serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["uuid"]
        .as_str()
        .unwrap()
        .to_owned();

    let etag = hex::encode(md5::Md5::digest(&export_sql));
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{target_db}/import"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "action": "init", "etag": etag })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "import init failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let init_json: Value = serde_json::from_slice(&bytes).unwrap();
    let import_filename = init_json["result"]["filename"].as_str().unwrap().to_owned();
    let signed_upload =
        url::Url::parse(init_json["result"]["upload_url"].as_str().unwrap()).unwrap();
    let upload_path = format!(
        "{}?{}",
        signed_upload.path(),
        signed_upload.query().unwrap_or("")
    );
    let (status, upload_headers, _) = http_call(
        &client,
        admin,
        Method::PUT,
        &admin.to_string(),
        &upload_path,
        None,
        Some("application/sql"),
        export_sql,
    )
    .await;
    assert_eq!(status, 200);
    assert!(upload_headers.contains_key("etag"));

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{target_db}/import"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "action": "ingest", "filename": import_filename, "etag": etag })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "import ingest failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["status"],
        "complete"
    );

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/d1/database/{target_db}/raw"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({ "sql": "SELECT count(*) FROM items" })
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"][0]["results"]["rows"],
        json!([[4]])
    );

    // Time Travel: capture Hybrid SQL bookmark, restore pre-existing LEGACY binary snapshot,
    // verify only row 1 remains, then restore back to the Hybrid SQL bookmark!
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!(
            "/client/v4/accounts/{public_account}/d1/database/{public_db}/time_travel/bookmark"
        ),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let hybrid_bookmark = serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["bookmark"]
        .as_str()
        .unwrap()
        .to_owned();

    let encoded_legacy: String =
        form_urlencoded::byte_serialize(legacy_bookmark.as_bytes()).collect();
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!(
            "/client/v4/accounts/{public_account}/d1/database/{public_db}/time_travel/restore?bookmark={encoded_legacy}"
        ),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "legacy binary Time Travel restore failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/d1/read",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let after_legacy_restore: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        after_legacy_restore["rows"],
        json!([{ "id": 1, "label": "from-v04-checkpoint", "payload": [1, 2] }])
    );

    let encoded_hybrid: String =
        form_urlencoded::byte_serialize(hybrid_bookmark.as_bytes()).collect();
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!(
            "/client/v4/accounts/{public_account}/d1/database/{public_db}/time_travel/restore?bookmark={encoded_hybrid}"
        ),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "hybrid SQL Time Travel restore failed: {}",
        String::from_utf8_lossy(&bytes)
    );

    // === SCENARIO 3: Post-write v2 -> v1 Worker rollback + cold restart ===
    let _v2_id =
        deploy_worker_version_via_v4(&client, admin, &public_account, &public_db, "v2").await;
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::POST,
        &worker_host,
        "/d1/write?id=5",
        None,
        Some("text/plain"),
        b"written-on-v2".to_vec(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v2 write failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["version"],
        "v2"
    );

    // Cold restart ocd, then roll back v2 -> v1.
    process.stop().await;
    process.restart(&config, &log);
    platform_process::ready(&client, admin, &mut process).await;

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}/deployments"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        json!({
            "strategy": "percentage",
            "versions": [{ "version_id": v1_version_id.to_string(), "percentage": 100 }]
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "rollback v2 -> v1 failed: {}",
        String::from_utf8_lossy(&bytes)
    );

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/d1/read",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v1 post-rollback read failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let post_rollback: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(post_rollback["version"], "v1");
    assert_eq!(
        post_rollback["rows"],
        json!([
            { "id": 1, "label": "from-v04-checkpoint", "payload": [1, 2] },
            { "id": 2, "label": "from-uncheckpointed-wal", "payload": [170, 187] },
            { "id": 3, "label": "from-v4-query", "payload": [3, 4] },
            { "id": 4, "label": "from-worker-v1", "payload": [10, 4] },
            { "id": 5, "label": "written-on-v2", "payload": [10, 5] }
        ])
    );

    process.stop().await;
}

/// R8.3 §4 Scenario 4:
/// Mid-cutover R5 crash recovery restores original root cleanly, and post-write
/// platform rollback guard (`UPGRADE_RECOVERY_FROZEN`) refuses silent rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r8_3_d1_scenario_4_mid_cutover_crash_recovery_and_post_write_rollback_guard() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().canonicalize().unwrap();
    let registry =
        InstanceRegistry::with_roots(root.join("registry/system"), root.join("registry/user"));
    let inst_dir = root.join("inst");
    let data_dir = inst_dir.join("data");
    fs::create_dir_all(&inst_dir).unwrap();
    let storage = PlatformStorage::bootstrap(
        &DataConfig {
            path: data_dir.clone(),
            master_key_file: data_dir.join("keys/master.key"),
            ..DataConfig::default()
        },
        &SystemClock,
    )
    .unwrap();
    let instance_id = storage.identity().instance_id;
    let (d1_id, _) = seed_legacy_v04_d1_database(&storage, "r5-d1", false);
    drop(storage);

    let deployer_token = inst_dir.join("deployer.token");
    let read_only_token = inst_dir.join("read-only.token");
    for (path, value) in [
        (&deployer_token, "deployer-secret-value\n"),
        (&read_only_token, "read-only-secret-value\n"),
    ] {
        fs::write(path, value).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let config_path = inst_dir.join("compute.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[auth]
deployer_auth = {{ file = "{deployer}" }}
read_only_auth = {{ file = "{read_only}" }}

[data]
path = "{data}"
master_key_file = "{data}/keys/master.key"

[storage]
backend = "local"
prefix = "system/"

[cache]
max_bytes = 1048576
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 65536
"#,
            deployer = deployer_token.to_string_lossy().replace('\\', "/"),
            read_only = read_only_token.to_string_lossy().replace('\\', "/"),
            data = data_dir.to_string_lossy().replace('\\', "/"),
        ),
    )
    .unwrap();
    let canon_config = config_path.canonicalize().unwrap();
    registry
        .register(&canon_config, ServiceScope::User, SystemTime::now())
        .unwrap();

    let manager = TestServiceManager::new(false);
    let op = run_upgrade_prepare(
        &PrepareOptions {
            config_path: Some(canon_config.clone()),
            env_file: None,
            startup_cwd: root.clone(),
            staging_dir: None,
            json: false,
            conversion_overrides: HashMap::new(),
        },
        &registry,
        ServiceScope::User,
        &manager,
        &mut Vec::new(),
    )
    .await
    .unwrap();

    // Verify staged root materialized migrated D1 DO SQLite cleanly.
    let db_name = workerd_d1_database_name(instance_id, d1_id);
    let actor_hex = workerd_actor_id_hex(D1_DO_UNIQUE_KEY, &db_name);
    let staged_d1_do = workerd_d1_actor_sqlite_path(
        &workerd_d1_do_storage_root(&op.instances[0].staged_data_dir),
        &actor_hex,
    );
    assert!(
        staged_d1_do.is_file(),
        "R5 staged root must contain migrated D1 DO SQLite"
    );

    // 4a. Simulate crash during Switching BEFORE writes open -> recover restores original root!
    let inst = &op.instances[0];
    let marker = inst
        .source_data_dir
        .join("operations")
        .join("pre-cutover.txt");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"pre-cutover-source").unwrap();
    fs::rename(&inst.source_data_dir, &inst.retained_old_data_dir).unwrap();
    fs::rename(&inst.staged_data_dir, &inst.source_data_dir).unwrap();
    assert!(!marker.exists());

    let ocd_root = registry.root_for(ServiceScope::User);
    let mut crashed = read_operation_record(ocd_root, &op.operation_id).unwrap();
    crashed.phase = UpgradeOperationPhase::Switching;
    crashed.instances[0].switched = true;
    write_operation_record(ocd_root, &crashed).unwrap();

    let recovered = run_upgrade_recover(
        &op.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        false,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(recovered.phase, UpgradeOperationPhase::RolledBack);
    assert_eq!(fs::read(&marker).unwrap(), b"pre-cutover-source");
    assert!(!manager.is_active(ServiceScope::User).unwrap());

    // 4b. Fresh prepare -> switch (Completed, writes opened) -> recover MUST refuse rollback!
    let op2 = run_upgrade_prepare(
        &PrepareOptions {
            config_path: Some(canon_config.clone()),
            env_file: None,
            startup_cwd: root.clone(),
            staging_dir: None,
            json: false,
            conversion_overrides: HashMap::new(),
        },
        &registry,
        ServiceScope::User,
        &manager,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    let switched = run_upgrade_switch(
        &op2.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        &HashMap::new(),
        false,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(switched.phase, UpgradeOperationPhase::Completed);

    let mut recover_out = Vec::new();
    let blocked = run_upgrade_recover(
        &op2.operation_id,
        &registry,
        ServiceScope::User,
        &manager,
        false,
        &mut recover_out,
    )
    .unwrap_err();
    assert_eq!(blocked.code(), ErrorCode::ReleaseUnsupported);
    assert!(
        String::from_utf8(recover_out)
            .unwrap()
            .contains("UPGRADE_RECOVERY_FROZEN")
    );
}
