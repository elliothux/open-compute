//! Shared real-runtime fixture for Workflow Gates; all scenario data stays here.

#[path = "../common/mod.rs"]
mod common;

use base64::Engine as _;
use open_compute_artifacts::{
    ArtifactCache, ArtifactStore, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with,
};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::{CacheConfig, DataConfig, PlatformConfig, RuntimeConfig};
use open_compute_core::{Redactor, RequestId, StartupId};
use open_compute_runtime::{
    DirectoryServicePath, OsJitter, PlatformReleaseMeta, StaticConfigCompiler, SupervisorState,
    WorkerdSupervisor, WorkerdSupervisorOptions, verify_runtime_binary,
};
use open_compute_service::runtime_bridge::{
    DispatchTarget, WorkerdTransport, serve_runtime_source,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::worker_repository::WorkerRepository;
use open_compute_workers::{
    BundleLimits, CanonicalBundle, CreateVersionOutcome, CreateVersionRequest, ModuleInput,
    ModuleType, RuntimeSource, VersionController,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DURABLE_VALUE_HEADER: &[u8] = b"OCDV\x01\x02";

/// Encode the JSON subset used by workflow process fixtures with the production durable-value wire.
pub(crate) fn encode_workflow_json(value: &serde_json::Value) -> String {
    fn u32_bytes(output: &mut Vec<u8>, value: usize) {
        output.extend_from_slice(&u32::try_from(value).unwrap().to_be_bytes());
    }
    fn string(output: &mut Vec<u8>, value: &str) {
        u32_bytes(output, value.len());
        output.extend_from_slice(value.as_bytes());
    }
    fn encode_value(output: &mut Vec<u8>, value: &serde_json::Value) {
        match value {
            serde_json::Value::Null => output.push(0x00),
            serde_json::Value::Bool(false) => output.push(0x02),
            serde_json::Value::Bool(true) => output.push(0x03),
            serde_json::Value::Number(number) => {
                output.push(0x04);
                output.extend_from_slice(&number.as_f64().unwrap().to_be_bytes());
            }
            serde_json::Value::String(text) => {
                output.push(0x06);
                string(output, text);
            }
            serde_json::Value::Array(items) => {
                output.push(0x10);
                u32_bytes(output, items.len());
                u32_bytes(output, 0);
                for item in items {
                    encode_value(output, item);
                }
            }
            serde_json::Value::Object(fields) => {
                output.push(0x11);
                u32_bytes(output, fields.len());
                for (key, entry) in fields {
                    string(output, key);
                    encode_value(output, entry);
                }
            }
        }
    }
    let mut bytes = DURABLE_VALUE_HEADER.to_vec();
    encode_value(&mut bytes, value);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decode the production durable-value JSON subset returned by workflow fixtures.
pub(crate) fn decode_workflow_json(encoded: &str) -> serde_json::Value {
    struct Reader {
        bytes: Vec<u8>,
        offset: usize,
    }
    impl Reader {
        fn take(&mut self, count: usize) -> &[u8] {
            let end = self.offset.checked_add(count).unwrap();
            let bytes = &self.bytes[self.offset..end];
            self.offset = end;
            bytes
        }
        fn byte(&mut self) -> u8 {
            self.take(1)[0]
        }
        fn u32(&mut self) -> usize {
            usize::try_from(u32::from_be_bytes(self.take(4).try_into().unwrap())).unwrap()
        }
        fn string(&mut self) -> String {
            let count = self.u32();
            String::from_utf8(self.take(count).to_vec()).unwrap()
        }
        fn value(&mut self) -> serde_json::Value {
            match self.byte() {
                0x00 | 0x01 => serde_json::Value::Null,
                0x02 => serde_json::Value::Bool(false),
                0x03 => serde_json::Value::Bool(true),
                0x04 => serde_json::json!(f64::from_be_bytes(self.take(8).try_into().unwrap())),
                0x06 => serde_json::Value::String(self.string()),
                0x10 => {
                    let count = self.u32();
                    assert_eq!(self.u32(), 0, "fixture arrays do not have extra properties");
                    serde_json::Value::Array((0..count).map(|_| self.value()).collect())
                }
                0x11 => {
                    let count = self.u32();
                    let mut fields = serde_json::Map::new();
                    for _ in 0..count {
                        let key = self.string();
                        fields.insert(key, self.value());
                    }
                    serde_json::Value::Object(fields)
                }
                tag => panic!("unsupported durable fixture tag {tag:#x}"),
            }
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    assert!(bytes.starts_with(DURABLE_VALUE_HEADER));
    let mut reader = Reader {
        bytes,
        offset: DURABLE_VALUE_HEADER.len(),
    };
    let value = reader.value();
    assert_eq!(reader.offset, reader.bytes.len());
    value
}

pub(crate) struct Harness {
    pub storage: Arc<PlatformStorage>,
    pub artifacts: ArtifactStore,
    // The hard Gate only exercises cache reads; the product Gate explicitly evicts it.
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub cache: Arc<ArtifactCache>,
    pub transport: WorkerdTransport,
    pub supervisor: Arc<WorkerdSupervisor>,

    pub binding_listener: Option<open_compute_service::http::InternalListener>,
    pub shutdown: tokio::sync::watch::Sender<bool>,
    source_task: Option<tokio::task::JoinHandle<Result<(), open_compute_core::PlatformError>>>,
    // The hard-Gate binary only needs ownership to keep S3 alive; restore/process Gates reuse it.
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub(crate) mock: Arc<MockS3>,
    pub(crate) temp: Option<tempfile::TempDir>,
    _sockets: tempfile::TempDir,
    // Placed last so failed-run diagnostics and directory moves run only after
    // storage, cache, supervisor, and task handles inside `temp` have dropped.
    _failed_temp: Option<FailedTemp>,
}

struct FailedTemp {
    path: PathBuf,
    diagnostics: String,
}

impl Drop for FailedTemp {
    fn drop(&mut self) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        let failed = parent.join("failed");
        let _ = std::fs::create_dir_all(&failed);
        let _ = std::fs::write(self.path.join("diagnostics.txt"), &self.diagnostics);
        if let Some(name) = self.path.file_name() {
            let _ = std::fs::rename(&self.path, failed.join(name));
        }
    }
}

impl Harness {
    pub(crate) async fn start() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("workflow-")
            .tempdir()
            .unwrap();
        let data = temp.path().join("data");
        let storage = Arc::new(
            PlatformStorage::bootstrap(
                &DataConfig {
                    path: data.clone(),
                    master_key_file: data.join("keys/master.key"),
                    master_key_env: None,
                    sqlite_busy_timeout_ms: 5000,
                    free_space_soft_bytes: 1_073_741_824,
                    free_space_hard_bytes: 268_435_456,
                },
                &SystemClock,
            )
            .unwrap(),
        );
        let mock = MockS3::spawn("open-compute").await;
        let config = PlatformConfig::from_toml_str(&format!(
            r#"
[data]
path = "{data_path}"
master_key_file = "{data_path}/keys/master.key"

[storage]
backend = "s3"
endpoint = "{}"
region = "us-east-1"
bucket = "open-compute"
force_path_style = true
access_key_id_env = "ACCESS_KEY"
secret_access_key_env = "SECRET_KEY"
prefix = "system/"
max_retries = 1
retry_backoff_ms = 10
connect_timeout_ms = 500
request_timeout_ms = 3000
"#,
            mock.endpoint,
            data_path = common::DUMMY_DATA_PATH
        ))
        .unwrap()
        .object_storage
        .as_s3()
        .expect("S3 config")
        .clone();
        let environment = MapEnv::new()
            .with("ACCESS_KEY", "AKIAEXAMPLEKEYID01")
            .with("SECRET_KEY", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY");
        let credentials = resolve_s3_credentials_with(&config, &environment).unwrap();
        let backend = ObjectBackend::connect_s3(&config, &credentials, 32 * 1024 * 1024).unwrap();
        storage
            .bind_object_authority(backend.kind(), &backend.authority_sha256())
            .unwrap();
        let artifacts = ArtifactStore::new(backend);
        Self::boot(storage, artifacts, Arc::new(mock), temp).await
    }

    pub(crate) async fn boot(
        storage: Arc<PlatformStorage>,
        artifacts: ArtifactStore,
        mock: Arc<MockS3>,
        temp: tempfile::TempDir,
    ) -> Self {
        let workerd = PathBuf::from(
            std::env::var_os("OPEN_COMPUTE_TEST_WORKERD")
                .expect("Workflow Gate requires an already installed, verified workerd"),
        );
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let lock = root.join("packages/runtime/workerd.lock.json");
        let runtime =
            verify_runtime_binary(&lock, &workerd, Duration::from_secs(30), &Redactor::new())
                .await
                .unwrap();

        // Socket names must stay short even when retained database evidence has a long path.
        let sockets = common::short_tempdir();
        let listeners = common::TestInternalListeners::bind(sockets.path()).await;
        let source_listener = listeners.source_listener;
        let binding_listener = listeners.binding_listener;
        let external_services = listeners.external_services;
        #[cfg(windows)]
        let mtls = listeners.mtls;
        let (shutdown, mut receiver) = tokio::sync::watch::channel(false);
        let cache = Arc::new(
            ArtifactCache::open(
                storage.data_dir().artifact_cache_dir(),
                CacheConfig {
                    max_bytes: 1_048_576,
                    high_watermark_ratio: 0.0001,
                    low_watermark_ratio: 0.000001,
                    max_artifact_bytes: 1_048_576,
                    ..CacheConfig::default()
                },
                StartupId::generate(),
            )
            .unwrap(),
        );
        let source_task = tokio::spawn({
            let source = RuntimeSource::new(
                storage.clone(),
                artifacts.clone(),
                BundleLimits::default(),
                open_compute_service::runtime_bridge::python_runtime_pin(&runtime),
            )
            .unwrap()
            .with_cache(cache.clone());

            async move {
                serve_runtime_source(source_listener, source, None, async move {
                    let _ = receiver.changed().await;
                })
                .await
            }
        });
        let compiler = StaticConfigCompiler::new(
            runtime.clone(),
            lock.clone(),
            root.join("packages/runtime"),
            storage.data_dir().runtime_dir(),
            sockets.path().join("ingress.sock"),
            PlatformReleaseMeta {
                version: "workflow-gate".into(),
            },
            Duration::from_secs(20),
            Redactor::new(),
        );
        let supervisor_slot = Arc::new(Mutex::new(None));
        let transport = WorkerdTransport::new(supervisor_slot.clone());
        let do_storage = storage
            .data_dir()
            .prepare_durable_object_storage(
                &storage.identity().instance_id.to_string(),
                runtime.version_output(),
            )
            .unwrap();
        let cache_dir = open_compute_service::workerd_cache::prepare_workerd_cache_dir(
            storage.data_dir().root(),
        )
        .unwrap();
        let kv_dirs =
            open_compute_service::workerd_kv::prepare_workerd_kv_dirs(storage.data_dir().root())
                .unwrap();
        let d1_dir =
            open_compute_service::workerd_d1::prepare_workerd_d1_dir(storage.data_dir().root())
                .unwrap();
        let assets_dir = open_compute_service::workerd_assets::prepare_workerd_assets_dir(
            storage.data_dir().root(),
        )
        .unwrap();
        let directory_services = vec![
            DirectoryServicePath::local("do-storage", &do_storage).unwrap(),
            DirectoryServicePath::cache_dir(&cache_dir).unwrap(),
            DirectoryServicePath::kv_do_storage(&kv_dirs.do_storage).unwrap(),
            DirectoryServicePath::kv_blobs(&kv_dirs.blobs).unwrap(),
            DirectoryServicePath::d1_do_storage(&d1_dir).unwrap(),
            DirectoryServicePath::assets_disk(&assets_dir).unwrap(),
        ];
        #[cfg(unix)]
        let supervisor = Arc::new(WorkerdSupervisor::new(
            WorkerdSupervisorOptions {
                runtime,
                compiler,
                config: RuntimeConfig {
                    startup_timeout_ms: 20000,
                    shutdown_grace_ms: 500,
                    drain_timeout_ms: 100,
                    kill_timeout_ms: 500,
                    restart_budget: 5,
                    restart_window_ms: 60000,
                    restart_backoff_initial_ms: 10,
                    restart_backoff_max_ms: 100,
                    ..RuntimeConfig::default()
                },
                clock: Arc::new(SystemClock),
                jitter: Arc::new(OsJitter),
                lease_path: Some(storage.data_dir().runtime_dir().join("workflow.lease")),
            },
            external_services,
            directory_services,
        ));
        #[cfg(windows)]
        let supervisor = Arc::new(WorkerdSupervisor::new_with_mtls(
            WorkerdSupervisorOptions {
                runtime,
                compiler,
                config: RuntimeConfig {
                    startup_timeout_ms: 20000,
                    shutdown_grace_ms: 500,
                    drain_timeout_ms: 100,
                    kill_timeout_ms: 500,
                    restart_budget: 5,
                    restart_window_ms: 60000,
                    restart_backoff_initial_ms: 10,
                    restart_backoff_max_ms: 100,
                    ..RuntimeConfig::default()
                },
                clock: Arc::new(SystemClock),
                jitter: Arc::new(OsJitter),
                lease_path: Some(storage.data_dir().runtime_dir().join("workflow.lease")),
            },
            external_services,
            directory_services,
            Some(open_compute_runtime::HostExtensionBrokerRegistry::new()),
            mtls,
        ));
        *supervisor_slot.lock().unwrap() = Some(supervisor.clone());
        supervisor.start();
        wait_running(&supervisor, None).await;
        Self {
            storage,
            artifacts,
            cache,
            transport,
            supervisor,

            binding_listener: Some(binding_listener),
            shutdown,
            source_task: Some(source_task),
            mock,
            temp: Some(temp),
            _sockets: sockets,
            _failed_temp: None,
        }
    }

    pub(crate) async fn deploy(&self, source: &str, class: &str) -> DispatchTarget {
        self.deploy_bound(source, class, BTreeMap::new()).await
    }

    pub(crate) async fn deploy_bound(
        &self,
        source: &str,
        class: &str,
        bindings: BTreeMap<String, open_compute_workers::VersionBindingInput>,
    ) -> DispatchTarget {
        let account = self.storage.identity().instance_id;
        let (worker, _) = WorkerRepository::new(self.storage.db())
            .create_worker(
                account,
                &format!("workflow-{}", RequestId::generate()),
                RequestId::generate(),
                1,
                1_000_000,
            )
            .unwrap();
        self.deploy_worker(worker.id, source, class, bindings).await
    }

    pub(crate) async fn deploy_worker(
        &self,
        worker: open_compute_core::WorkerId,
        source: &str,
        class: &str,
        bindings: BTreeMap<String, open_compute_workers::VersionBindingInput>,
    ) -> DispatchTarget {
        let account = self.storage.identity().instance_id;
        let bundle = CanonicalBundle::build(
            "index.js",
            vec![ModuleInput {
                name: "index.js".into(),
                module_type: ModuleType::EsModule,
                bytes: source.as_bytes().to_vec(),
            }],
            BundleLimits::default(),
        )
        .unwrap();
        let controller = VersionController::new(
            &self.storage,
            self.artifacts.clone(),
            Arc::new(self.transport.clone()),
            BundleLimits::default(),
        );
        let result = controller
            .create_version(CreateVersionRequest {
                instance_id: account,
                worker_id: worker,
                idempotency_key: RequestId::generate().to_string(),
                content: open_compute_workers::VersionContent::Worker {
                    bundle: bundle.into_bytes().into(),
                    assets: None,
                },
                vars: BTreeMap::from([("MODE".into(), serde_json::json!("frozen"))]),
                secrets: BTreeMap::new(),
                bindings,
                services: BTreeMap::new(),
                runtime_features: open_compute_workers::VersionRuntimeFeatures {
                    compatibility_date: "2026-09-08".to_owned(),
                    ..Default::default()
                },
                queue_consumers: Vec::new(),
                crons: Vec::new(),
                deployment_source: Some(
                    open_compute_storage::worker_repository::DeploymentSource::VersionsApi,
                ),
                observability: None,
                request_id: RequestId::generate(),
                now_ms: 1,
            })
            .await
            .unwrap();
        let CreateVersionOutcome::Applied(result) = result else {
            panic!("unexpected replay")
        };
        let route_generation = i64::try_from(
            WorkerRepository::new(self.storage.db())
                .get_worker(account, worker)
                .unwrap()
                .route_generation,
        )
        .unwrap();
        DispatchTarget {
            instance_id: account,
            worker_id: worker,
            version_id: result.version.id,
            worker_code_sha256: hex::encode(result.version.worker_code_sha256),
            entrypoint: Some(class.into()),
            route_generation,
            request_id: RequestId::generate(),
        }
    }

    pub(crate) async fn restart(&self) {
        let previous = self.supervisor.snapshot().pid;
        self.supervisor.force_restart_for_test();
        wait_running(&self.supervisor, previous).await;
    }

    pub(crate) async fn quiesce(&mut self) {
        self.supervisor.shutdown().await;
        assert_eq!(self.supervisor.owner_registry_len(), 0);
        let _ = self.shutdown.send(true);
        if let Some(task) = self.source_task.take() {
            task.await.unwrap().unwrap();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let mut cleanup_failed = false;
        let _ = self.shutdown.send(true);
        if let Some(source_task) = self.source_task.take() {
            // Keep the multi-thread test runtime alive until its process owner has reaped
            // the child. Moving the data directory first would strand its lease path.
            let runtime = tokio::runtime::Handle::try_current().ok();
            if let Some(runtime) = runtime {
                let supervisor = self.supervisor.clone();
                let shutdown = self.shutdown.clone();
                let abort = source_task.abort_handle();
                let cleanup = std::thread::spawn(move || {
                    runtime.block_on(async {
                        let result = tokio::time::timeout(Duration::from_secs(10), async move {
                            supervisor.shutdown().await;
                            let _ = shutdown.send(true);
                            source_task.await
                        })
                        .await;
                        if result.is_err() {
                            abort.abort();
                        }
                        result
                    })
                })
                .join();
                if !matches!(cleanup, Ok(Ok(Ok(Ok(()))))) {
                    cleanup_failed = true;
                    eprintln!("Workflow Gate process cleanup did not complete; lease retained");
                }
            } else {
                source_task.abort();
                cleanup_failed = true;
                eprintln!("Workflow Gate runtime unavailable during drop; lease retained");
            }
        }
        if (std::thread::panicking() || cleanup_failed)
            && let Some(temp) = self.temp.take()
        {
            self._failed_temp = Some(FailedTemp {
                path: temp.keep(),
                diagnostics: format!("{:?}", self.supervisor.last_diagnostics()),
            });
        }
        assert!(
            !cleanup_failed || std::thread::panicking(),
            "Workflow Gate child cleanup failed"
        );
    }
}

async fn wait_running(supervisor: &WorkerdSupervisor, previous: Option<i32>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut receiver = supervisor.subscribe();
    loop {
        let snapshot = supervisor.snapshot();
        if snapshot.state == SupervisorState::Running && snapshot.pid != previous {
            return;
        }
        assert!(
            Instant::now() < deadline && snapshot.state != SupervisorState::Failed,
            "runtime unavailable: {snapshot:?} {:?}",
            supervisor.last_diagnostics()
        );
        let _ = tokio::time::timeout(Duration::from_millis(100), receiver.changed()).await;
    }
}
