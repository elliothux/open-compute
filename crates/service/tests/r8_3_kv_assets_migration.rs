//! End-to-end R8.3 Batch 6B migration & rollback Gate:
//! seeds a legacy v0.4 KV SQLite namespace (inline + >64 KiB blob + JSON metadata +
//! unexpired TTL + expired key) and a v1 Worker with Static Assets (stored only in
//! object storage, NOT pre-materialized), boots real Hybrid `ocd` without rebuilding
//! or redeploying `v1`, verifies Worker <-> `/client/v4` bidirectional KV + Static Assets,
//! deploys `v2`, writes a new KV key on `v2`, restarts `ocd`, rolls back `v2 -> v1`,
//! and verifies `v1` reads the new KV key and serves `v1` static assets.

#![cfg(feature = "test-support")]

#[allow(
    dead_code,
    reason = "uses process spawn, ready, stop, restart, and config"
)]
#[path = "workflow_support/platform_process.rs"]
mod platform_process;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request};
use base64::Engine as _;
use bytes::Bytes;
use futures::stream;
use open_compute_artifacts::{
    ArtifactStore, MapEnv, MockS3, ObjectBackend, R2_MAX_MULTIPART_OBJECT_BYTES,
    resolve_s3_credentials_with,
};
use open_compute_core::config::{DataConfig, PlatformConfig};
use open_compute_core::{
    BindingKind, CanonicalBindingConfig, CanonicalPermissions, PlatformError, RequestId, StartupId,
    SystemClock, wall_time_ms,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::kv::{
    KV_DO_UNIQUE_KEY, KvConnectionPool, KvEngine, KvNamespaceRepository, KvPaths, KvPutOptions,
    workerd_actor_id_hex, workerd_kv_actor_sqlite_path, workerd_kv_blobs_root,
    workerd_kv_do_storage_root, workerd_kv_namespace_name,
};
use open_compute_storage::worker_repository::{DeploymentSource, WorkerRepository};
use open_compute_workers::{
    AssetEntryV1, AssetManifestV1, AssetRoutingConfigV1, BundleLimits, CanonicalBundle,
    CreateResourceOutcome, CreateResourceRequest, CreateVersionOutcome, CreateVersionRequest,
    HtmlHandling, KvResourceDriver, ModuleInput, ModuleType, NotFoundHandling, ResourceController,
    ResourcePins, RunWorkerFirst, RuntimeValidator, ValidationCandidate, VersionAssets,
    VersionBindingInput, VersionContent, VersionController, VersionRuntimeFeatures,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

const DEPLOYER_TOKEN: &str = "workflow-deployer";
const SCRIPT_NAME: &str = "r8-3-mig-worker";
const BLOB_LEN: usize = 96 * 1024;

fn worker_source(version_label: &str) -> String {
    format!(
        r#"
export default {{
  async fetch(request, env) {{
    const url = new URL(request.url);
    if (url.pathname === "/kv/read-all") {{
      const inlineRes = await env.KV.getWithMetadata("inline-key", "text");
      const blobRes = await env.KV.getWithMetadata("blob-key", "arrayBuffer");
      const ttlRes = await env.KV.getWithMetadata("ttl-key", "text");
      const expired = await env.KV.get("expired-key");
      const fromV4 = await env.KV.get("from-v4");
      const v2Key = await env.KV.get("v2-key");
      let blobSummary = null;
      if (blobRes.value) {{
        const bytes = new Uint8Array(blobRes.value);
        blobSummary = {{
          length: bytes.byteLength,
          first: bytes[0],
          middle: bytes[65536],
          last: bytes[bytes.byteLength - 1],
          metadata: blobRes.metadata,
        }};
      }}
      return Response.json({{
        version: "{version_label}",
        inlineValue: inlineRes.value,
        inlineMetadata: inlineRes.metadata,
        blob: blobSummary,
        ttlValue: ttlRes.value,
        ttlMetadata: ttlRes.metadata,
        expired,
        fromV4,
        v2Key,
      }});
    }}
    if (url.pathname === "/kv/write" && request.method === "POST") {{
      const key = url.searchParams.get("key") ?? "default";
      const text = await request.text();
      await env.KV.put(key, text, {{ metadata: {{ from: "worker-{version_label}" }} }});
      return Response.json({{ ok: true, version: "{version_label}", key }});
    }}
    if (url.pathname === "/asset-binding") {{
      return env.ASSETS.fetch("https://mig.invalid/static.txt");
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

fn make_blob_pattern() -> Vec<u8> {
    let mut bytes = vec![0x5A_u8; BLOB_LEN];
    bytes[0] = 0x11;
    bytes[65_536] = 0x33;
    bytes[BLOB_LEN - 1] = 0x22;
    bytes
}

fn wrangler_hash(bytes: &[u8], path: &str) -> String {
    let file_name = path.rsplit('/').next().unwrap_or("");
    let extension = file_name
        .rfind('.')
        .filter(|offset| *offset > 0)
        .map_or("", |offset| &file_name[offset + 1..]);
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut hasher = blake3::Hasher::new();
    hasher.update(encoded.as_bytes());
    hasher.update(extension.as_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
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
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let request = builder.body(Body::from(body)).unwrap();
    let response = client.request(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(Body::new(response.into_body()), 4 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn upload_v2_assets(
    client: &platform_process::Client,
    admin: SocketAddr,
    public_account: &str,
) -> String {
    let index_bytes = b"v2-home".as_slice();
    let static_bytes = b"v2-asset".as_slice();
    let index_hash = wrangler_hash(index_bytes, "/index.html");
    let static_hash = wrangler_hash(static_bytes, "/static.txt");
    let session_body = serde_json::to_vec(&json!({
        "manifest": {
            "/index.html": { "hash": index_hash, "size": index_bytes.len() },
            "/static.txt": { "hash": static_hash, "size": static_bytes.len() },
        }
    }))
    .unwrap();
    let (status, _, bytes) = http_call(
        client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}/assets-upload-session"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        session_body,
    )
    .await;
    assert_eq!(
        status,
        200,
        "asset session failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let session_json: Value = serde_json::from_slice(&bytes).unwrap();
    let upload_jwt = session_json["result"]["jwt"].as_str().unwrap().to_owned();
    let buckets = session_json["result"]["buckets"].as_array().unwrap();
    if buckets.is_empty() {
        return upload_jwt;
    }

    let boundary = "r8-3-asset-boundary";
    let mut form = Vec::new();
    for (hash, content_type, data) in [
        (&index_hash, "text/html; charset=utf-8", index_bytes),
        (&static_hash, "text/plain; charset=utf-8", static_bytes),
    ] {
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        form.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{hash}\"\r\nContent-Type: {content_type}\r\n\r\n{encoded}\r\n"
            )
            .as_bytes(),
        );
    }
    form.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let (status, _, bytes) = http_call(
        client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/assets/upload?base64=true"),
        Some(&upload_jwt),
        Some(&format!("multipart/form-data; boundary={boundary}")),
        form,
    )
    .await;
    assert_eq!(
        status,
        201,
        "asset upload failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let upload_json: Value = serde_json::from_slice(&bytes).unwrap();
    upload_json["result"]["jwt"].as_str().unwrap().to_owned()
}

async fn deploy_v2_worker(
    client: &platform_process::Client,
    admin: SocketAddr,
    public_account: &str,
    public_namespace_id: &str,
) -> String {
    let assets_jwt = upload_v2_assets(client, admin, public_account).await;
    let boundary = "r8-3-v2-script-boundary";
    let metadata = json!({
        "main_module": "index.js",
        "compatibility_date": "2026-09-08",
        "bindings": [
            {
                "type": "kv_namespace",
                "name": "KV",
                "namespace_id": public_namespace_id
            },
            {
                "type": "assets",
                "name": "ASSETS"
            }
        ],
        "assets": {
            "jwt": assets_jwt,
            "config": {
                "html_handling": "auto-trailing-slash",
                "not_found_handling": "none",
                "run_worker_first": ["/kv/*", "/asset-binding"]
            }
        }
    });
    let mut multipart = Vec::new();
    multipart.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{}\r\n",
            serde_json::to_string(&metadata).unwrap()
        )
        .as_bytes(),
    );
    multipart.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n{}\r\n--{boundary}--\r\n",
            worker_source("v2")
        )
        .as_bytes(),
    );
    let (status, _, bytes) = http_call(
        client,
        admin,
        Method::PUT,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}"),
        Some(DEPLOYER_TOKEN),
        Some(&format!("multipart/form-data; boundary={boundary}")),
        multipart,
    )
    .await;
    assert_eq!(
        status,
        200,
        "v2 deploy failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["result"]["version_id"]
        .as_str()
        .or_else(|| body["result"]["id"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r8_3_legacy_kv_and_assets_migrate_transparently_and_survive_restart_and_rollback() {
    let temp = tempfile::Builder::new()
        .prefix("r8-3-mig-")
        .tempdir()
        .unwrap();
    let root = temp.path().to_path_buf();
    let data = root.join("data");
    let mock = MockS3::spawn("open-compute").await;
    let (public, admin) = platform_process::distinct_addresses();

    // 1. Seed a legacy v0.4 data directory OFFLINE (legacy KV SQLite + v1 Worker + Static Assets
    //    only in S3 object store; NO kv/workerd-do, kv/workerd-blobs, or assets/workerd).
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: data.clone(),
                master_key_file: data.join("keys/master.key"),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 2,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .unwrap(),
    );
    let s3_toml = format!(
        r#"
[data]
path = {data_dir}
master_key_file = {master_key_file}
[storage]
backend = "s3"
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "open-compute"
prefix = "system/"
force_path_style = true
"#,
        data_dir = toml::Value::String(data.display().to_string()),
        master_key_file = toml::Value::String(data.join("keys/master.key").display().to_string()),
        endpoint = mock.endpoint,
    );
    let parsed = PlatformConfig::from_toml_str(&s3_toml).unwrap();
    let s3_cfg = parsed.object_storage.as_s3().unwrap().clone();
    let env = MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "AKIAEXAMPLEKEYID01")
        .with(
            "S3_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
    let creds = resolve_s3_credentials_with(&s3_cfg, &env).unwrap();
    let backend =
        ObjectBackend::connect_s3(&s3_cfg, &creds, R2_MAX_MULTIPART_OBJECT_BYTES).unwrap();
    let artifacts = ArtifactStore::new(backend.clone());
    storage
        .bind_object_authority(backend.kind(), &backend.authority_sha256())
        .unwrap();
    let instance_id = storage.identity().instance_id;
    let now = wall_time_ms();

    // Seed legacy KV namespace + data.sqlite with inline, >64 KiB blob, metadata, unexpired TTL, expired key.
    let pins = ResourcePins::new();
    let CreateResourceOutcome::Applied(kv_created) = ResourceController::new(
        &storage,
        pins.clone(),
        KvResourceDriver::new(&storage, 256 * 1024 * 1024),
    )
    .create(&CreateResourceRequest {
        instance_id,
        kind: BindingKind::KvNamespace,
        name: "legacy-kv".to_owned(),
        idempotency_key: "legacy-kv-create".to_owned(),
        driver_schema_version: 1,
        request_id: RequestId::generate(),
        now_ms: now,
    })
    .unwrap() else {
        panic!("unexpected KV creation replay");
    };
    let kv_resource_id = kv_created.resource_id;
    let kv_record = KvNamespaceRepository::new(storage.db())
        .get(instance_id, kv_resource_id)
        .unwrap();
    let kv_paths = KvPaths::open(storage.data_dir().root()).unwrap();
    let legacy_kv_sqlite = kv_paths
        .resolve_storage_key(&kv_record.storage_key, instance_id, kv_resource_id)
        .unwrap();
    let blob_pattern = make_blob_pattern();
    let ttl_expires_at_ms = now + 3_600_000;
    {
        let engine = KvEngine::from_record(
            legacy_kv_sqlite.clone(),
            &kv_record,
            Arc::new(KvConnectionPool::new(2)),
        )
        .unwrap();
        engine
            .put(
                "inline-key",
                b"inline-value",
                &KvPutOptions {
                    expires_at_ms: None,
                    metadata_json: Some(br#"{"tier":"inline","v":1}"#.to_vec()),
                },
                now,
            )
            .unwrap();
        engine
            .put(
                "blob-key",
                &blob_pattern,
                &KvPutOptions {
                    expires_at_ms: None,
                    metadata_json: Some(br#"{"size":98304,"tier":"blob"}"#.to_vec()),
                },
                now,
            )
            .unwrap();
        engine
            .put(
                "ttl-key",
                b"ttl-live",
                &KvPutOptions {
                    expires_at_ms: Some(ttl_expires_at_ms),
                    metadata_json: Some(br#"{"ttl":true}"#.to_vec()),
                },
                now,
            )
            .unwrap();
        engine
            .put(
                "expired-key",
                b"should-be-dropped",
                &KvPutOptions {
                    expires_at_ms: Some(now - 60_000),
                    metadata_json: None,
                },
                now - 120_000,
            )
            .unwrap();
    }

    // Seed v1 Worker + Static Assets ONLY in ArtifactStore (no assets/workerd/ files!).
    let v1_index_bytes = b"v1-home".as_slice();
    let v1_static_bytes = b"v1-asset".as_slice();
    let v1_index_sha = hex::encode(Sha256::digest(v1_index_bytes));
    let v1_static_sha = hex::encode(Sha256::digest(v1_static_bytes));
    for (sha, bytes) in [
        (&v1_index_sha, v1_index_bytes),
        (&v1_static_sha, v1_static_bytes),
    ] {
        artifacts
            .put_verified(
                stream::once(async { Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(bytes)) }),
                sha,
                bytes.len() as u64,
            )
            .await
            .unwrap();
    }
    let v1_assets = VersionAssets {
        manifest: AssetManifestV1 {
            schema_version: 1,
            entries: vec![
                AssetEntryV1 {
                    path: "/index.html".to_owned(),
                    sha256: v1_index_sha.clone(),
                    size: v1_index_bytes.len() as u64,
                    content_type: "text/html; charset=utf-8".to_owned(),
                },
                AssetEntryV1 {
                    path: "/static.txt".to_owned(),
                    sha256: v1_static_sha.clone(),
                    size: v1_static_bytes.len() as u64,
                    content_type: "text/plain; charset=utf-8".to_owned(),
                },
            ],
        },
        routing: AssetRoutingConfigV1 {
            schema_version: 1,
            binding: Some("ASSETS".to_owned()),
            run_worker_first: RunWorkerFirst::Rules(vec![
                "/kv/*".to_owned(),
                "/asset-binding".to_owned(),
            ]),
            html_handling: HtmlHandling::AutoTrailingSlash,
            not_found_handling: NotFoundHandling::None,
            headers: Vec::new(),
            redirects: Vec::new(),
        },
    };
    let worker_host = format!("{SCRIPT_NAME}.{instance_id}.localhost");
    let repo = WorkerRepository::new(storage.db());
    let (worker, _) = repo
        .create_worker(
            instance_id,
            SCRIPT_NAME,
            RequestId::generate(),
            now,
            1_000_000,
        )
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
        "KV".to_owned(),
        VersionBindingInput {
            kind: BindingKind::KvNamespace,
            id: kv_resource_id,
            permissions: CanonicalPermissions::default(),
            config: CanonicalBindingConfig::default(),
        },
    );
    let stub_gen = StartupId::generate();
    let version_controller = VersionController::new(
        &storage,
        artifacts.clone(),
        Arc::new(OfflineStubValidator(stub_gen)),
        BundleLimits::default(),
    );
    let CreateVersionOutcome::Applied(v1_created) = version_controller
        .create_version(CreateVersionRequest {
            instance_id,
            worker_id: worker.id,
            idempotency_key: "seed-v1".to_owned(),
            content: VersionContent::Worker {
                bundle: v1_bundle.into_bytes().into(),
                assets: Some(v1_assets),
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
    let config = platform_process::config(&root, &data, &mock.endpoint, public, admin);

    // Confirm legacy v0.4 layout prior to booting Hybrid ocd.
    assert!(legacy_kv_sqlite.is_file());
    assert!(!workerd_kv_do_storage_root(&data).exists());
    assert!(!data.join("assets/workerd").exists());

    // 2. Boot real Hybrid ocd WITHOUT rebuilding or redeploying v1!
    let log = root.join("ocd.log");
    let mut process = platform_process::spawn(&config, &log);
    let client: platform_process::Client =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build_http();
    platform_process::ready(&client, admin, &mut process).await;

    // Confirm pre-boot migration materialized KV DO SQLite + large blob + Static Assets on disk.
    let ns_name = workerd_kv_namespace_name(instance_id, kv_resource_id);
    let actor_hex = workerd_actor_id_hex(KV_DO_UNIQUE_KEY, &ns_name);
    assert!(workerd_kv_actor_sqlite_path(&workerd_kv_do_storage_root(&data), &actor_hex).is_file());
    assert!(
        workerd_kv_blobs_root(&data)
            .join(&actor_hex)
            .join("b")
            .is_dir()
    );
    assert!(data.join("assets/workerd").join(&v1_index_sha).is_file());
    assert!(data.join("assets/workerd").join(&v1_static_sha).is_file());

    // Discover public account & public KV namespace ID via /client/v4.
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
        &format!("/client/v4/accounts/{public_account}/storage/kv/namespaces"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let namespaces: Value = serde_json::from_slice(&bytes).unwrap();
    let public_ns = namespaces["result"][0]["id"].as_str().unwrap().to_owned();

    // 3. Verify v1 Worker reads migrated KV data & serves v1 Static Assets with ZERO redeploy!
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/kv/read-all",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        200,
        "v1 /kv/read-all failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let read_all: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(read_all["version"], "v1");
    assert_eq!(read_all["inlineValue"], "inline-value");
    assert_eq!(
        read_all["inlineMetadata"],
        json!({"tier": "inline", "v": 1})
    );
    assert_eq!(read_all["blob"]["length"], BLOB_LEN);
    assert_eq!(read_all["blob"]["first"], 0x11);
    assert_eq!(read_all["blob"]["middle"], 0x33);
    assert_eq!(read_all["blob"]["last"], 0x22);
    assert_eq!(
        read_all["blob"]["metadata"],
        json!({"tier": "blob", "size": 98304})
    );
    assert_eq!(read_all["ttlValue"], "ttl-live");
    assert_eq!(read_all["ttlMetadata"], json!({"ttl": true}));
    assert_eq!(read_all["expired"], Value::Null);

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v1-home");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/asset-binding",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v1-asset");

    // 4. Bidirectional /client/v4 <-> Worker KV verification.
    let kv_prefix =
        format!("/client/v4/accounts/{public_account}/storage/kv/namespaces/{public_ns}");
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("{kv_prefix}/values/blob-key"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, blob_pattern);

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("{kv_prefix}/metadata/blob-key"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let meta: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta["result"], json!({"tier": "blob", "size": 98304}));

    let (status, _, _) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("{kv_prefix}/values/expired-key"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 404);

    // Write via /client/v4 -> read from Worker.
    let (status, _, _) = http_call(
        &client,
        admin,
        Method::PUT,
        &admin.to_string(),
        &format!("{kv_prefix}/values/from-v4"),
        Some(DEPLOYER_TOKEN),
        Some("text/plain"),
        b"written-by-v4".to_vec(),
    )
    .await;
    assert_eq!(status, 200);

    // Write via Worker -> read from /client/v4.
    let (status, _, _) = http_call(
        &client,
        public,
        Method::POST,
        &worker_host,
        "/kv/write?key=from-worker",
        None,
        Some("text/plain"),
        b"written-by-worker".to_vec(),
    )
    .await;
    assert_eq!(status, 200);

    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::GET,
        &admin.to_string(),
        &format!("{kv_prefix}/values/from-worker"),
        Some(DEPLOYER_TOKEN),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"written-by-worker");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/kv/read-all",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let read_all: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(read_all["fromV4"], "written-by-v4");

    // 5. Deploy v2 (new Static Assets + v2 Worker) and write a new KV key on v2.
    let _v2_id = deploy_v2_worker(&client, admin, &public_account, &public_ns).await;

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v2-home");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/asset-binding",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v2-asset");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::POST,
        &worker_host,
        "/kv/write?key=v2-key",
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

    // 6. Restart ocd cleanly and verify persistence across cold process restart.
    process.stop().await;
    process.restart(&config, &log);
    platform_process::ready(&client, admin, &mut process).await;

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/kv/read-all",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let after_restart: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(after_restart["version"], "v2");
    assert_eq!(after_restart["v2Key"], "written-on-v2");
    assert_eq!(after_restart["inlineValue"], "inline-value");
    assert_eq!(after_restart["blob"]["length"], BLOB_LEN);

    // 7. Roll back v2 -> v1 via /client/v4 deployments API.
    let rollback_body = serde_json::to_vec(&json!({
        "strategy": "percentage",
        "versions": [{ "version_id": v1_version_id.to_string(), "percentage": 100 }]
    }))
    .unwrap();
    let (status, _, bytes) = http_call(
        &client,
        admin,
        Method::POST,
        &admin.to_string(),
        &format!("/client/v4/accounts/{public_account}/workers/scripts/{SCRIPT_NAME}/deployments"),
        Some(DEPLOYER_TOKEN),
        Some("application/json"),
        rollback_body,
    )
    .await;
    assert_eq!(
        status,
        200,
        "rollback v2->v1 failed: {}",
        String::from_utf8_lossy(&bytes)
    );

    // 8. Verify v1 reads the new KV key written on v2 AND serves v1 static assets!
    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/kv/read-all",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    let after_rollback: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(after_rollback["version"], "v1");
    assert_eq!(after_rollback["v2Key"], "written-on-v2");
    assert_eq!(after_rollback["inlineValue"], "inline-value");
    assert_eq!(after_rollback["blob"]["length"], BLOB_LEN);
    assert_eq!(after_rollback["ttlValue"], "ttl-live");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v1-home");

    let (status, _, bytes) = http_call(
        &client,
        public,
        Method::GET,
        &worker_host,
        "/asset-binding",
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(bytes, b"v1-asset");

    process.stop().await;
}
