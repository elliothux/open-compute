//! Shared real-workerd Service Binding harness.

#[path = "../common/mod.rs"]
mod common;

use open_compute_artifacts::{
    ArtifactCache, ArtifactStore, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with,
};
use open_compute_core::{
    CacheConfig, DataConfig, DurableObjectsConfig, LocalExtensionConfig, PlatformConfig, Redactor,
    ResponseCacheConfig, RuntimeConfig, StartupId, SystemClock,
};
use open_compute_runtime::{
    DirectoryServicePath, OsJitter, PlatformReleaseMeta, StaticConfigCompiler, SupervisorState,
    WorkerdSupervisor, WorkerdSupervisorOptions, verify_runtime_binary,
};
use open_compute_service::asset_backend::AssetBindingService;
use open_compute_service::cache_backend::CacheBindingService;
use open_compute_service::runtime_bridge::{WorkerdTransport, serve_runtime_source};
use open_compute_service::runtime_generation::RuntimeGenerationResources;
use open_compute_service::service_invocations::ServiceInvocationRegistry;
use open_compute_service::{
    LocalExtensionRuntimeForTest, SqliteKvBindingExecutor, serve_binding_backend_with_assets,
};
use open_compute_storage::PlatformStorage;
use open_compute_workers::{BundleLimits, ResourcePins, RuntimeSource, VersionPins};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) struct Harness {
    pub(super) storage: Arc<PlatformStorage>,
    pub(super) artifacts: ArtifactStore,
    pub(super) transport: WorkerdTransport,
    pub(super) supervisor: Arc<WorkerdSupervisor>,
    #[allow(
        dead_code,
        reason = "shared test support is consumed by a subset of integration targets"
    )]
    pub(super) version_pins: VersionPins,
    pub(super) service_invocations: Arc<ServiceInvocationRegistry>,
    shutdown: tokio::sync::watch::Sender<bool>,
    source_task: Option<tokio::task::JoinHandle<Result<(), open_compute_core::PlatformError>>>,
    binding_task: Option<tokio::task::JoinHandle<Result<(), open_compute_core::PlatformError>>>,
    generation_task: Option<tokio::task::JoinHandle<()>>,
    local_extension: Option<LocalExtensionRuntimeForTest>,
    _mock: MockS3,
    _temp: tempfile::TempDir,
}

impl Harness {
    #[allow(
        dead_code,
        reason = "shared support is compiled separately by extension and non-extension gates"
    )]
    pub(super) async fn start(release: &str) -> Self {
        Self::start_inner(release, None).await
    }

    #[allow(
        dead_code,
        reason = "shared support is compiled separately by extension and non-extension gates"
    )]
    pub(super) async fn start_with_local_extension(release: &str, provider: &Path) -> Self {
        Self::start_inner(release, Some(provider)).await
    }

    #[allow(
        dead_code,
        reason = "only the local-extension product Gate consumes this shared helper"
    )]
    pub(super) fn local_extension_policy_revision(&self, name: &str) -> String {
        self.local_extension
            .as_ref()
            .and_then(|runtime| runtime.policy_revision(name))
            .expect("configured local extension policy revision")
    }

    async fn start_inner(release: &str, provider: Option<&Path>) -> Self {
        let workerd = std::env::var_os("OPEN_COMPUTE_TEST_WORKERD")
            .map(PathBuf::from)
            .expect("OPEN_COMPUTE_TEST_WORKERD must name the verified stock runtime");
        let root = repo_root();
        let lock = root.join("packages/runtime/workerd.lock.json");
        let temp = common::short_tempdir();
        let storage = Arc::new(
            PlatformStorage::bootstrap(&storage_config(&temp.path().join("data")), &SystemClock)
                .unwrap(),
        );
        let mock = MockS3::spawn("open-compute").await;
        let artifacts = artifact_store(&mock);
        let artifact_cache = Arc::new(
            ArtifactCache::open(
                storage.data_dir().artifact_cache_dir(),
                CacheConfig::default(),
                StartupId::generate(),
            )
            .unwrap(),
        );
        let runtime =
            verify_runtime_binary(&lock, &workerd, Duration::from_secs(10), &Redactor::new())
                .await
                .expect("formal pinned runtime");

        let listeners = common::TestInternalListeners::bind(storage.data_dir().runtime_dir()).await;
        let source_listener = listeners.source_listener;
        let binding_listener = listeners.binding_listener;
        let external_services = listeners.external_services;
        #[cfg(windows)]
        let mtls = listeners.mtls;
        let version_pins = VersionPins::new();
        let local_extension = provider.map(|provider| {
            let extension = temp.path().join("local-files");
            std::fs::create_dir(&extension).unwrap();
            let provider_name = common::exe_name("provider");
            std::fs::write(
                extension.join("extension.toml"),
                format!("[worker]\nmain = 'facade.js'\n[native]\nexecutable = '{provider_name}'\n"),
            )
            .unwrap();
            std::fs::write(extension.join("facade.js"), EXTENSION_FACADE).unwrap();
            let executable = extension.join(&provider_name);
            std::fs::copy(provider, &executable).unwrap();
            common::set_private_executable(&executable);
            let runtime = LocalExtensionRuntimeForTest::start(
                &std::collections::BTreeMap::from([(
                    "local-files".to_owned(),
                    LocalExtensionConfig { path: extension },
                )]),
                &storage,
                version_pins.clone(),
            )
            .unwrap();
            let work = storage
                .data_dir()
                .prepare_extension_provider_dir("local-files")
                .unwrap();
            for (directory, name, contents) in [
                ("invoices", "a.txt", "alpha"),
                ("invoices", "b.txt", "beta"),
                ("reports", "report.txt", "report"),
            ] {
                std::fs::create_dir_all(work.join(directory)).unwrap();
                std::fs::write(work.join(directory).join(name), contents).unwrap();
            }
            runtime
        });
        let service_invocations = local_extension.as_ref().map_or_else(
            || {
                Arc::new(ServiceInvocationRegistry::new(
                    storage.clone(),
                    version_pins.clone(),
                ))
            },
            LocalExtensionRuntimeForTest::invocations,
        );
        let (shutdown, mut source_shutdown) = tokio::sync::watch::channel(false);
        let mut binding_shutdown = shutdown.subscribe();
        let source_task = tokio::spawn({
            let source = RuntimeSource::new(
                storage.clone(),
                artifacts.clone(),
                BundleLimits::default(),
                open_compute_service::runtime_bridge::python_runtime_pin(&runtime),
            )
            .unwrap();

            async move {
                serve_runtime_source(source_listener, source, None, async move {
                    let _ = source_shutdown.changed().await;
                })
                .await
            }
        });
        let binding_task = tokio::spawn({
            let storage = storage.clone();

            let pins = version_pins.clone();
            let services = service_invocations.clone();
            let response_cache = Arc::new(
                CacheBindingService::new(
                    storage.clone(),
                    artifacts.clone(),
                    artifact_cache.clone(),
                    ResponseCacheConfig::default(),
                )
                .unwrap(),
            );
            let asset_service = Arc::new(AssetBindingService::new(
                storage.clone(),
                artifacts.clone(),
                artifact_cache,
                pins.clone(),
            ));
            async move {
                serve_binding_backend_with_assets(
                    binding_listener,
                    storage.clone(),
                    ResourcePins::new(),
                    Arc::new(SqliteKvBindingExecutor::new(
                        storage.clone(),
                        Arc::new(SystemClock),
                    )),
                    None,
                    None,
                    None,
                    durable_objects_config(),
                    Default::default(),
                    Default::default(),
                    None,
                    asset_service,
                    services,
                    Some(response_cache),
                    None,
                    async move {
                        let _ = binding_shutdown.changed().await;
                    },
                )
                .await
            }
        });
        let compiler = StaticConfigCompiler::new(
            runtime.clone(),
            lock,
            root.join("packages/runtime"),
            storage.data_dir().runtime_dir(),
            storage.data_dir().runtime_dir().join("ingress.sock"),
            PlatformReleaseMeta {
                version: release.to_owned(),
            },
            Duration::from_secs(20),
            Redactor::new(),
        );
        let supervisor_slot = Arc::new(Mutex::new(None));
        let transport = WorkerdTransport::new(supervisor_slot.clone())
            .with_version_pins(version_pins.clone())
            .with_service_invocations(service_invocations.as_ref().clone());
        let do_storage = storage
            .data_dir()
            .prepare_durable_object_storage(
                &storage.identity().instance_id.to_string(),
                runtime.version_output(),
            )
            .unwrap();
        let supervisor_options = WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: runtime_config(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(
                storage
                    .data_dir()
                    .runtime_dir()
                    .join(format!("{release}.lease")),
            ),
        };
        let directory_services =
            vec![DirectoryServicePath::local("do-storage", &do_storage).unwrap()];

        #[cfg(unix)]
        let supervisor = Arc::new(match &local_extension {
            Some(extension) => WorkerdSupervisor::new_with_host_extension_broker(
                supervisor_options,
                external_services,
                directory_services,
                extension.socket_registry(),
            ),
            None => {
                WorkerdSupervisor::new(supervisor_options, external_services, directory_services)
            }
        });
        #[cfg(windows)]
        let supervisor = Arc::new(WorkerdSupervisor::new_with_mtls(
            supervisor_options,
            external_services,
            directory_services,
            local_extension
                .as_ref()
                .map(LocalExtensionRuntimeForTest::socket_registry)
                .or_else(|| Some(open_compute_runtime::HostExtensionBrokerRegistry::new())),
            mtls,
        ));
        *supervisor_slot.lock().unwrap() = Some(supervisor.clone());
        supervisor.start();
        wait_running(&supervisor, Duration::from_secs(30)).await;

        let generation_task = tokio::spawn({
            let mut lifecycle_shutdown = shutdown.subscribe();
            let mut snapshots = supervisor.subscribe();
            let mut resources = RuntimeGenerationResources::new(
                service_invocations.as_ref().clone(),
                version_pins.clone(),
            );
            async move {
                loop {
                    resources.observe(&snapshots.borrow().clone());
                    tokio::select! {
                        changed = snapshots.changed() => {
                            if changed.is_err() { break; }
                        }
                        changed = lifecycle_shutdown.changed() => {
                            if changed.is_err() || *lifecycle_shutdown.borrow() { break; }
                        }
                    }
                }
            }
        });

        Self {
            storage,
            artifacts,
            transport,
            supervisor,
            version_pins,
            service_invocations,
            shutdown,
            source_task: Some(source_task),
            binding_task: Some(binding_task),
            generation_task: Some(generation_task),
            local_extension,
            _mock: mock,
            _temp: temp,
        }
    }

    pub(super) async fn stop(mut self) {
        self.supervisor.shutdown().await;
        assert_eq!(self.supervisor.owner_registry_len(), 0);
        let _ = self.shutdown.send(true);
        if let Some(task) = self.source_task.take() {
            task.await.unwrap().unwrap();
        }
        if let Some(task) = self.binding_task.take() {
            task.await.unwrap().unwrap();
        }
        if let Some(task) = self.generation_task.take() {
            task.await.unwrap();
        }
        if let Some(extension) = self.local_extension.take() {
            extension.stop().await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let source_task = self.source_task.take();
        let binding_task = self.binding_task.take();
        let generation_task = self.generation_task.take();
        let local_extension = self.local_extension.take();
        if source_task.is_none()
            && binding_task.is_none()
            && generation_task.is_none()
            && local_extension.is_none()
        {
            return;
        }
        let _ = self.shutdown.send(true);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let supervisor = self.supervisor.clone();
            let _ = std::thread::spawn(move || {
                runtime.block_on(async move {
                    let source_abort = source_task
                        .as_ref()
                        .map(tokio::task::JoinHandle::abort_handle);
                    let binding_abort = binding_task
                        .as_ref()
                        .map(tokio::task::JoinHandle::abort_handle);
                    let generation_abort = generation_task
                        .as_ref()
                        .map(tokio::task::JoinHandle::abort_handle);
                    let finished = tokio::time::timeout(Duration::from_secs(10), async move {
                        supervisor.shutdown().await;
                        if let Some(task) = source_task {
                            let _ = task.await;
                        }
                        if let Some(task) = binding_task {
                            let _ = task.await;
                        }
                        if let Some(task) = generation_task {
                            let _ = task.await;
                        }
                        if let Some(extension) = local_extension {
                            extension.stop().await;
                        }
                    })
                    .await;
                    if finished.is_err() {
                        for abort in [source_abort, binding_abort, generation_abort]
                            .into_iter()
                            .flatten()
                        {
                            abort.abort();
                        }
                    }
                });
            })
            .join();
        } else {
            for task in [source_task, binding_task].into_iter().flatten() {
                task.abort();
            }
            if let Some(task) = generation_task {
                task.abort();
            }
        }
    }
}

const EXTENSION_FACADE: &str = r#"
import { WorkerEntrypoint } from "cloudflare:workers";
const encode = value => new TextEncoder().encode(value);
export default class Files extends WorkerEntrypoint {
  async list() {
    return new TextDecoder().decode(await this.env.HOST.call(1, encode(this.ctx.props.directory)));
  }
  async read(name) {
    return new Response(this.env.HOST.stream(2, encode(`${this.ctx.props.directory}/${name}`))).text();
  }
}
"#;

pub(super) async fn wait_running(supervisor: &WorkerdSupervisor, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut rx = supervisor.subscribe();
    loop {
        let snapshot = rx.borrow().clone();
        if snapshot.state == SupervisorState::Running {
            return;
        }
        assert!(
            snapshot.state != SupervisorState::Failed,
            "supervisor failed: {snapshot:?}; diagnostics={:?}",
            supervisor.last_diagnostics(),
        );
        assert!(Instant::now() < deadline, "supervisor did not become ready");
        tokio::time::timeout(Duration::from_millis(250), rx.changed())
            .await
            .ok();
    }
}

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        startup_timeout_ms: 20_000,
        shutdown_grace_ms: 500,
        drain_timeout_ms: 500,
        kill_timeout_ms: 500,
        restart_budget: 3,
        restart_window_ms: 60_000,
        restart_backoff_initial_ms: 10,
        restart_backoff_max_ms: 100,
    }
}

fn durable_objects_config() -> DurableObjectsConfig {
    DurableObjectsConfig {
        disk_degraded_free_bytes: 2,
        disk_stop_writes_free_bytes: 1,
        ..DurableObjectsConfig::default()
    }
}

fn storage_config(root: &Path) -> DataConfig {
    DataConfig {
        path: root.to_owned(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

fn artifact_store(mock: &MockS3) -> ArtifactStore {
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
access_key_id_env = "S3_ACCESS_KEY_ID"
secret_access_key_env = "S3_SECRET_ACCESS_KEY"
prefix = "system/"
max_retries = 1
retry_backoff_ms = 10
connect_timeout_ms = 500
request_timeout_ms = 3000
"#,
        mock.endpoint,
        data_path = common::DUMMY_DATA_PATH,
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .expect("S3 config")
    .clone();
    let env = MapEnv::new()
        .with("S3_ACCESS_KEY_ID", "AKIAEXAMPLEKEYID01")
        .with(
            "S3_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
    let credentials = resolve_s3_credentials_with(&config, &env).unwrap();
    ArtifactStore::new(ObjectBackend::connect_s3(&config, &credentials, 32 * 1024 * 1024).unwrap())
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
}
