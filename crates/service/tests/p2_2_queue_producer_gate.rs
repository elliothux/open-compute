//! Real pinned-workerd P2.2 Queue producer, persistence, and Conditional-Go Gate.

#![cfg(feature = "test-support")]

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use base64::Engine as _;
use open_compute_artifacts::{
    ArtifactStore, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with,
};
use open_compute_core::clock::SystemClock;
use open_compute_core::config::{DataConfig, PlatformConfig, RuntimeConfig};
use open_compute_core::{
    BindingKind, CanonicalBindingConfig, CanonicalPermissions, DurableObjectsConfig, ErrorCode,
    InstanceId, QueueId, QueueMessageId, Redactor, RequestId, ResourceId,
};
use open_compute_runtime::{
    DirectoryServicePath, OsJitter, PlatformReleaseMeta, StaticConfigCompiler, SupervisorState,
    WorkerdSupervisor, WorkerdSupervisorOptions, verify_runtime_binary,
};
use open_compute_service::runtime_bridge::{
    DispatchTarget, LoaderOutcome, QueueDispatchMessage, QueueDispatchMetadata,
    QueueDispatchRequest, WorkerdTransport, serve_runtime_source,
};
use open_compute_service::serve_binding_backend;
use open_compute_storage::PlatformStorage;
use open_compute_storage::queues::{QueueConfig, QueueRepository};
use open_compute_storage::scheduler::{QueueContentType, SchedulerStore};
use open_compute_storage::worker_repository::{VersionRecord, WorkerRepository};
use open_compute_workers::{
    BundleLimits, CanonicalBundle, CreateQueueOutcome, CreateQueueRequest, CreateVersionOutcome,
    CreateVersionRequest, ModuleInput, ModuleType, QueueController, ResourcePins, RuntimeSource,
    RuntimeValidator, VersionBindingInput, VersionController,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "p2_2_queue_producer_gate/commit_crash.rs"]
mod commit_crash;
#[path = "p2_2_queue_producer_gate/matrix.rs"]
mod matrix;
#[path = "p2_2_queue_producer_gate/scheduler/mod.rs"]
mod scheduler;
use matrix::{assert_persisted_frames, matrix_source, max_expiry, persisted_v8_body};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2_2_real_queue_producer_matrix() {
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
    let scheduler = Arc::new(
        SchedulerStore::open(
            &storage.data_dir().scheduler_db_path(),
            5_000,
            1,
            storage.identity().instance_id,
        )
        .unwrap(),
    );
    let mock = MockS3::spawn("open-compute").await;
    let artifacts = artifact_store(&mock);
    let runtime = verify_runtime_binary(&lock, &workerd, Duration::from_secs(10), &Redactor::new())
        .await
        .expect("formal pinned runtime");

    let listeners = common::TestInternalListeners::bind(storage.data_dir().runtime_dir()).await;
    let source_listener = listeners.source_listener;
    let binding_listener = listeners.binding_listener;
    let external_services = listeners.external_services;
    #[cfg(windows)]
    let mtls = listeners.mtls;
    let resource_pins = ResourcePins::new();
    let (shutdown_tx, mut source_shutdown) = tokio::sync::watch::channel(false);
    let mut binding_shutdown = shutdown_tx.subscribe();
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
        let backend_storage = storage.clone();
        let pins = resource_pins.clone();
        let scheduler = scheduler.clone();
        async move {
            serve_binding_backend(
                binding_listener,
                backend_storage,
                pins,
                None,
                None,
                DurableObjectsConfig::default(),
                open_compute_core::QueuesConfig::default(),
                open_compute_core::WorkflowsConfig::default(),
                Some(scheduler),
                async move {
                    let _ = binding_shutdown.changed().await;
                },
            )
            .await
        }
    });
    let compiler = StaticConfigCompiler::new(
        runtime.clone(),
        lock.clone(),
        root.join("packages/runtime"),
        storage.data_dir().runtime_dir(),
        storage.data_dir().runtime_dir().join("ingress.sock"),
        PlatformReleaseMeta {
            version: "p2.2-gate".to_owned(),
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
    let cache_dir =
        open_compute_service::workerd_cache::prepare_workerd_cache_dir(storage.data_dir().root())
            .unwrap();
    let kv_dirs =
        open_compute_service::workerd_kv::prepare_workerd_kv_dirs(storage.data_dir().root())
            .unwrap();
    let d1_dir =
        open_compute_service::workerd_d1::prepare_workerd_d1_dir(storage.data_dir().root())
            .unwrap();
    let assets_dir =
        open_compute_service::workerd_assets::prepare_workerd_assets_dir(storage.data_dir().root())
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
            config: runtime_config(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(storage.data_dir().runtime_dir().join("p2-2-gate.lease")),
        },
        external_services,
        directory_services,
    ));
    #[cfg(windows)]
    let supervisor = Arc::new(WorkerdSupervisor::new_with_mtls(
        WorkerdSupervisorOptions {
            runtime,
            compiler,
            config: runtime_config(),
            clock: Arc::new(SystemClock),
            jitter: Arc::new(OsJitter),
            lease_path: Some(storage.data_dir().runtime_dir().join("p2-2-gate.lease")),
        },
        external_services,
        directory_services,
        Some(open_compute_runtime::HostExtensionBrokerRegistry::new()),
        mtls,
    ));
    *supervisor_slot.lock().unwrap() = Some(supervisor.clone());
    supervisor.start();
    wait_running(&supervisor, Duration::from_secs(30)).await;

    let account = storage.identity().instance_id;
    let queue = create_queue(&storage, scheduler.clone(), account);
    let workers = WorkerRepository::new(storage.db());
    let (worker, _) = workers
        .create_worker(account, "queue-gate", RequestId::generate(), 10, 1_000_000)
        .unwrap();
    let validator: Arc<dyn RuntimeValidator> = Arc::new(transport.clone());
    let versions = VersionController::new(
        &storage,
        artifacts.clone(),
        validator,
        BundleLimits::default(),
    );

    let collision = versions
        .create_version(version_request(
            account,
            worker.id,
            queue,
            "collision",
            true,
            true,
            20,
        ))
        .await
        .unwrap_err();
    assert_eq!(collision.code(), ErrorCode::BindingTypeMismatch);
    let foreign_storage = PlatformStorage::bootstrap(
        &storage_config(&temp.path().join("foreign-data")),
        &SystemClock,
    )
    .unwrap();
    let foreign = foreign_storage.identity().instance_id;
    let (foreign_worker, _) = WorkerRepository::new(foreign_storage.db())
        .create_worker(
            foreign,
            "foreign-queue",
            RequestId::generate(),
            21,
            1_000_000,
        )
        .unwrap();
    let foreign_versions = VersionController::new(
        &foreign_storage,
        artifacts.clone(),
        Arc::new(transport.clone()),
        BundleLimits::default(),
    );
    let cross_account = foreign_versions
        .create_version(version_request(
            foreign,
            foreign_worker.id,
            queue,
            "cross-account",
            true,
            false,
            22,
        ))
        .await
        .unwrap_err();
    assert_eq!(cross_account.code(), ErrorCode::QueueNotFound);

    let version = deploy(
        &versions,
        version_request(account, worker.id, queue, "queue-bound", true, false, 30),
    )
    .await;
    let generation = i64::try_from(
        workers
            .get_worker(account, worker.id)
            .unwrap()
            .route_generation,
    )
    .unwrap();
    let matrix = dispatch(
        &transport, account, worker.id, &version, generation, None, "/matrix",
    )
    .await;
    assert_eq!(matrix.status, 200, "{}", matrix.body);
    assert_eq!(matrix.loader_outcome, Some(LoaderOutcome::Cold));
    let result: serde_json::Value = serde_json::from_str(&matrix.body).unwrap();
    assert_eq!(result["initialCount"], 0);
    assert_eq!(result["initialOldestUndefined"], true);
    assert_eq!(result["backlogCount"], 7);
    assert_eq!(result["oldestIsDate"], true);
    assert_eq!(result["bytesDetached"], true);
    assert_eq!(result["v8RoundTrip"], true);
    assert_eq!(
        result["rejections"],
        serde_json::json!({
            "unsupportedType": true,
            "oversizedMessage": true,
            "invalidDelay": true,
            "emptyBatch": true,
            "oversizedBatch": true,
            "undefinedBody": true,
        })
    );
    assert_eq!(result["extraOptionsCount"], 8);

    let named = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        Some("Named"),
        "/",
    )
    .await;
    assert_eq!(named.status, 200, "{}", named.body);
    assert_eq!(named.body, "named:9:true");
    assert_eq!(named.loader_outcome, Some(LoaderOutcome::Cold));
    let warm = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        None,
        "/operator/metrics",
    )
    .await;
    assert_eq!(warm.loader_outcome, Some(LoaderOutcome::Warm));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&warm.body).unwrap()["backlogCount"],
        9
    );
    assert_persisted_frames(&storage.data_dir().scheduler_db_path());
    let v8_body = persisted_v8_body(&storage.data_dir().scheduler_db_path());
    let catalog_queue = QueueRepository::new(storage.db())
        .get(account, queue)
        .unwrap();
    let live_metrics = scheduler
        .queue_metrics(
            queue,
            catalog_queue.lifecycle_generation,
            catalog_queue.config_generation,
        )
        .unwrap();
    let consumer = transport
        .dispatch_queue(
            &DispatchTarget {
                instance_id: account,
                worker_id: worker.id,
                version_id: version.id,
                worker_code_sha256: hex::encode(version.worker_code_sha256),
                entrypoint: None,
                route_generation: generation,
                request_id: RequestId::generate(),
            },
            &QueueDispatchRequest {
                queue_name: "events".to_owned(),
                messages: vec![
                    QueueDispatchMessage {
                        id: QueueMessageId::generate().to_string(),
                        timestamp_ms: 1_700_000_000_000,
                        attempts: 2,
                        content_type: QueueContentType::Text,
                        body_base64: base64::engine::general_purpose::STANDARD.encode("retry-me"),
                    },
                    QueueDispatchMessage {
                        id: QueueMessageId::generate().to_string(),
                        timestamp_ms: 1_700_000_000_001,
                        attempts: 1,
                        content_type: QueueContentType::V8,
                        body_base64: base64::engine::general_purpose::STANDARD.encode(&v8_body),
                    },
                ],
                metadata: QueueDispatchMetadata::from_queue_metrics(live_metrics),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("native Queue consumer custom event");
    assert_eq!(consumer.outcome, "ok");
    assert_eq!(consumer.retry_messages.len(), 1);
    assert_eq!(consumer.retry_messages[0].delay_seconds, Some(4));
    assert!(consumer.ack_all);
    let thrown = transport
        .dispatch_queue(
            &DispatchTarget {
                instance_id: account,
                worker_id: worker.id,
                version_id: version.id,
                worker_code_sha256: hex::encode(version.worker_code_sha256),
                entrypoint: None,
                route_generation: generation,
                request_id: RequestId::generate(),
            },
            &QueueDispatchRequest {
                queue_name: "events".to_owned(),
                messages: vec![QueueDispatchMessage {
                    id: QueueMessageId::generate().to_string(),
                    timestamp_ms: 1_700_000_000_002,
                    attempts: 1,
                    content_type: QueueContentType::Text,
                    body_base64: base64::engine::general_purpose::STANDARD.encode("throw"),
                }],
                metadata: Default::default(),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("native Queue consumer throw");
    assert_eq!(thrown.outcome, "exception");

    let before_restart = supervisor.snapshot().pid.unwrap();
    supervisor.force_restart_for_test();
    wait_pid_change(&supervisor, before_restart, Duration::from_secs(30)).await;
    let restored = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        None,
        "/operator/metrics",
    )
    .await;
    assert_eq!(restored.status, 200, "{}", restored.body);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&restored.body).unwrap()["backlogCount"],
        9
    );

    let catalog = QueueRepository::new(storage.db());
    let current = catalog.get(account, queue).unwrap();
    scheduler
        .begin_queue_config(
            queue,
            current.lifecycle_generation,
            current.config_generation,
            40,
        )
        .unwrap();
    let mut config = current.config;
    config.delivery_delay_seconds = 11;
    catalog
        .write_config_pending(account, queue, current.config_generation, config, 41)
        .unwrap();
    let fenced = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        None,
        "/send-one",
    )
    .await;
    assert_eq!(fenced.status, 500);
    assert!(
        fenced.body.contains("QUEUE_CONFIG_PENDING"),
        "{}",
        fenced.body
    );
    assert_eq!(scheduler.queue_backlog_totals().unwrap().0, 9);
    assert_eq!(
        QueueController::new(&storage, scheduler.clone())
            .reconcile_pending(16, 42)
            .unwrap(),
        1
    );
    let after_reconcile = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        None,
        "/send-one",
    )
    .await;
    assert_eq!(after_reconcile.status, 200, "{}", after_reconcile.body);
    assert_eq!(scheduler.queue_backlog_totals().unwrap().0, 10);

    let referenced = QueueController::new(&storage, scheduler.clone())
        .delete(account, queue, 1, true, RequestId::generate(), 43)
        .unwrap_err();
    assert_eq!(referenced.code(), ErrorCode::QueueReferenced);

    let max_expiry = max_expiry(&storage.data_dir().scheduler_db_path());
    let deleted = scheduler
        .sweep_queue_retention(max_expiry.saturating_add(1), 256, 4 * 1024 * 1024)
        .unwrap();
    assert_eq!(deleted.messages, 10);
    assert_eq!(scheduler.queue_backlog_totals().unwrap(), (0, 0));
    let empty = dispatch(
        &transport,
        account,
        worker.id,
        &version,
        generation,
        None,
        "/operator/metrics",
    )
    .await;
    assert_eq!(empty.status, 200, "{}", empty.body);
    let empty_metrics: serde_json::Value = serde_json::from_str(&empty.body).unwrap();
    assert_eq!(empty_metrics["backlogCount"], 0);
    assert!(empty_metrics.get("oldestMessageTimestamp").is_none());

    let plain = deploy(
        &versions,
        version_request(account, worker.id, queue, "queue-plain", false, false, 50),
    )
    .await;
    assert_ne!(plain.id, version.id);
    workers
        .prune_expired_idempotency(24 * 60 * 60 * 1_000 + 100, 100)
        .unwrap();
    workers
        .begin_version_delete(account, worker.id, version.id)
        .unwrap();
    workers
        .finalize_version_delete(account, worker.id, version.id, RequestId::generate(), 51)
        .unwrap();
    let retired = QueueController::new(&storage, scheduler.clone())
        .delete(account, queue, 1, false, RequestId::generate(), 52)
        .unwrap();
    assert_eq!(retired.purged_messages, 0);

    let diagnostics = format!("{:?}", supervisor.last_diagnostics());
    assert!(!diagnostics.contains("matrix-json-body"));
    supervisor.shutdown().await;
    assert_eq!(supervisor.owner_registry_len(), 0);
    let _ = shutdown_tx.send(true);
    source_task.await.unwrap().unwrap();
    binding_task.await.unwrap().unwrap();
    println!("P2.2 producer/consumer matrix pending frozen Gate");
}

fn create_queue(
    storage: &PlatformStorage,
    scheduler: Arc<SchedulerStore>,
    account_id: InstanceId,
) -> QueueId {
    let config = QueueConfig {
        delivery_delay_seconds: 5,
        retention_seconds: 60,
        ..QueueConfig::default()
    };
    match QueueController::new(storage, scheduler)
        .create(&CreateQueueRequest {
            instance_id: account_id,
            name: "events".to_owned(),
            config,
            idempotency_key: "queue-create".to_owned(),
            request_id: RequestId::generate(),
            now_ms: 1,
        })
        .unwrap()
    {
        CreateQueueOutcome::Applied(result) => result.queue.id,
        CreateQueueOutcome::Replay(_) => panic!("unexpected Queue create replay"),
    }
}

pub(crate) async fn deploy(
    controller: &VersionController<'_>,
    request: CreateVersionRequest,
) -> VersionRecord {
    match controller.create_version(request).await.unwrap() {
        CreateVersionOutcome::Applied(result) => result.version,
        CreateVersionOutcome::Replay(_) => panic!("unexpected version replay"),
    }
}

fn version_request(
    account_id: InstanceId,
    worker_id: open_compute_core::WorkerId,
    queue_id: QueueId,
    key: &str,
    bound: bool,
    collision: bool,
    now_ms: i64,
) -> CreateVersionRequest {
    let bundle = CanonicalBundle::build(
        "index.js",
        vec![ModuleInput {
            name: "index.js".to_owned(),
            module_type: ModuleType::EsModule,
            bytes: matrix_source().as_bytes().to_vec(),
        }],
        BundleLimits::default(),
    )
    .unwrap();
    let mut vars = BTreeMap::new();
    if collision {
        vars.insert("EVENTS".to_owned(), serde_json::json!("collision"));
    }
    let mut bindings = BTreeMap::new();
    if bound {
        bindings.insert(
            "EVENTS".to_owned(),
            VersionBindingInput {
                kind: BindingKind::QueueProducer,
                id: ResourceId::from_uuid(queue_id.as_uuid()).unwrap(),
                permissions: CanonicalPermissions::default(),
                config: CanonicalBindingConfig::default(),
            },
        );
    }
    CreateVersionRequest {
        instance_id: account_id,
        worker_id,
        idempotency_key: key.to_owned(),
        content: open_compute_workers::VersionContent::Worker {
            bundle: bundle.into_bytes().into(),
            assets: None,
        },
        vars,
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
        now_ms,
    }
}

pub(crate) struct DispatchResponse {
    status: u16,
    body: String,
    loader_outcome: Option<LoaderOutcome>,
}

pub(crate) async fn dispatch(
    transport: &WorkerdTransport,
    account_id: InstanceId,
    worker_id: open_compute_core::WorkerId,
    version: &VersionRecord,
    route_generation: i64,
    entrypoint: Option<&str>,
    path: &str,
) -> DispatchResponse {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::HOST, "queue.test")
        .body(Body::empty())
        .unwrap();
    let response = transport
        .dispatch(
            DispatchTarget {
                instance_id: account_id,
                worker_id,
                version_id: version.id,
                worker_code_sha256: hex::encode(version.worker_code_sha256),
                entrypoint: entrypoint.map(str::to_owned),
                route_generation,
                request_id: RequestId::generate(),
            },
            request,
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let loader_outcome = response.extensions().get::<LoaderOutcome>().copied();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    DispatchResponse {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
        loader_outcome,
    }
}

pub(crate) async fn wait_running(supervisor: &WorkerdSupervisor, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut receiver = supervisor.subscribe();
    loop {
        let snapshot = receiver.borrow().clone();
        if snapshot.state == SupervisorState::Running {
            return;
        }
        assert_ne!(snapshot.state, SupervisorState::Failed, "{snapshot:?}");
        assert!(Instant::now() < deadline, "runtime did not become ready");
        let _ = tokio::time::timeout(Duration::from_millis(250), receiver.changed()).await;
    }
}

pub(crate) async fn wait_pid_change(
    supervisor: &WorkerdSupervisor,
    previous: i32,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let mut receiver = supervisor.subscribe();
    loop {
        let snapshot = receiver.borrow().clone();
        if snapshot.state == SupervisorState::Running && snapshot.pid != Some(previous) {
            return;
        }
        assert!(Instant::now() < deadline, "runtime did not restart");
        let _ = tokio::time::timeout(Duration::from_millis(250), receiver.changed()).await;
    }
}

pub(crate) fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        startup_timeout_ms: 20_000,
        shutdown_grace_ms: 500,
        drain_timeout_ms: 100,
        kill_timeout_ms: 500,
        restart_budget: 3,
        restart_window_ms: 60_000,
        restart_backoff_initial_ms: 10,
        restart_backoff_max_ms: 100,
        ..RuntimeConfig::default()
    }
}

pub(crate) fn storage_config(root: &Path) -> DataConfig {
    DataConfig {
        path: root.to_owned(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

pub(crate) fn artifact_store(mock: &MockS3) -> ArtifactStore {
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
        data_path = common::DUMMY_DATA_PATH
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

pub(crate) fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
}
