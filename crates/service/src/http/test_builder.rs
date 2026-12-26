//! Unified test state construction for [`HttpState`].

use super::state::{HttpProducts, ProductState};
use super::*;
use crate::cache_backend::CacheBindingService;
use crate::d1_backend::D1BindingService;
use crate::images_backend::ImageBindingService;
use crate::kv_backend::SqliteKvBindingExecutor;
use crate::runtime_bridge::WorkerdTransport;
use crate::snapshot_pins::SnapshotPins;
use open_compute_artifacts::{
    ArtifactCache, ArtifactStore, ObjectBackend, R2_MAX_MULTIPART_OBJECT_BYTES, R2ObjectStore,
};
use open_compute_core::config::{
    ArtifactsConfig, CacheConfig, D1Config, DataConfig, ImagesConfig, KvConfig,
    LocalObjectStorageConfig, R2Config, ResponseCacheConfig, SchedulerConfig, WorkersConfig,
};
use open_compute_core::{StartupId, SystemClock, SystemSchedulerClock, WorkflowsConfig};
use open_compute_storage::scheduler::SchedulerStore;
use open_compute_workers::{BundleLimits, ResourcePins, VersionPins};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Semaphore;

pub(super) fn default_test_products(
    metrics: &Arc<MetricsRegistry>,
) -> (ProductState, Arc<tempfile::TempDir>) {
    let temp = Arc::new(tempfile::tempdir().expect("create test HttpState temp dir"));
    let data = temp.path().join("data");
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: data.clone(),
                master_key_file: data.join("keys/master.key"),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 1_073_741_824,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .expect("bootstrap test PlatformStorage"),
    );
    let products = products_for_storage(storage, metrics, temp.path());
    (ProductState::from_required(products), temp)
}

pub(super) fn products_for_storage(
    storage: Arc<PlatformStorage>,
    metrics: &Arc<MetricsRegistry>,
    scratch_root: &std::path::Path,
) -> HttpProducts {
    let instance_id = storage.identity().instance_id;
    let v4_instance_context = Arc::new(V4InstanceContext::new(
        instance_id,
        storage.identity().created_at_ms,
    ));
    let backend = ObjectBackend::open_local(
        &LocalObjectStorageConfig {
            path: scratch_root.join("objects"),
            ..Default::default()
        },
        instance_id,
        R2_MAX_MULTIPART_OBJECT_BYTES,
    )
    .expect("open test local ObjectBackend");
    let store = ArtifactStore::new(backend.clone());
    let r2_objects = R2ObjectStore::new(backend);
    let pins = ResourcePins::new();
    let transport = WorkerdTransport::new(Arc::new(Mutex::new(None)));
    let scheduler_store = Arc::new(
        SchedulerStore::open(
            &storage
                .data_dir()
                .ensure_scheduler_db()
                .expect("ensure test scheduler db"),
            5_000,
            open_compute_core::wall_time_ms(),
            instance_id,
        )
        .expect("open test SchedulerStore"),
    );
    let scheduler = Arc::new(SchedulerService::new(
        scheduler_store.clone(),
        storage.clone(),
        transport.clone(),
        SchedulerConfig::default(),
        WorkflowsConfig::default(),
        Arc::new(SystemSchedulerClock),
    ));
    let worker_api = Arc::new(WorkerApiState::new(
        storage.clone(),
        store.clone(),
        transport.clone(),
        VersionPins::new(),
        BundleLimits::default(),
        Duration::from_secs(5),
    ));
    let kv_api = Arc::new(KvApiState::new(
        storage.clone(),
        store.clone(),
        pins.clone(),
        Arc::new(SqliteKvBindingExecutor::new(
            storage.clone(),
            Arc::new(SystemClock),
        )),
        KvConfig::default(),
        100,
        Duration::from_secs(5),
    ));
    let r2_api = Arc::new(R2ApiState::new(
        storage.clone(),
        r2_objects,
        pins.clone(),
        R2Config::default(),
        Duration::from_secs(5),
    ));
    let d1_backend = Arc::new(D1BindingService::new(
        storage.clone(),
        pins.clone(),
        D1Config::default(),
    ));
    let d1_api = Arc::new(D1ApiState::new(
        storage.clone(),
        store.clone(),
        pins.clone(),
        d1_backend,
        D1Config::default(),
        100,
        Duration::from_secs(5),
    ));
    let artifact_api = Arc::new(
        ArtifactApiState::new(
            storage.clone(),
            ArtifactsConfig::default(),
            Arc::new(Semaphore::new(4)),
        )
        .expect("create test ArtifactApiState"),
    );
    let queue_api = Arc::new(QueueApiState::new(storage.clone(), scheduler.clone(), 4));
    let workflow_api = Arc::new(WorkflowApiState::new(
        storage.clone(),
        scheduler_store,
        transport,
        WorkflowsConfig::default(),
    ));
    let cache = Arc::new(
        ArtifactCache::open(
            storage.data_dir().artifact_cache_dir(),
            CacheConfig::default(),
            StartupId::generate(),
        )
        .expect("open test ArtifactCache"),
    );
    let response_cache = CacheBindingService::new(
        storage.clone(),
        store.clone(),
        cache,
        ResponseCacheConfig::default(),
    )
    .expect("create test CacheBindingService");
    let images = Arc::new(ImageBindingService::new(
        storage.clone(),
        ImagesConfig::default(),
    ));
    let cache_images_api = Arc::new(CacheImagesApiState::new(
        storage.clone(),
        response_cache.manager(),
        images,
        store,
        WorkersConfig::default(),
        Arc::new(SnapshotPins::empty()),
        metrics.clone(),
    ));
    let search_api = Arc::new(SearchApiState::new(
        storage.clone(),
        pins,
        5_000,
        Duration::from_secs(5),
    ));

    HttpProducts {
        v4_instance_context,
        platform_storage: storage,
        worker_api,
        kv_api,
        r2_api,
        d1_api,
        artifact_api,
        queue_api,
        workflow_api,
        scheduler,
        cache_images_api,
        search_api,
    }
}
