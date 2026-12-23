use open_compute_artifacts::{
    ArtifactCache, ArtifactStore, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with,
};
use open_compute_core::{
    CacheConfig, DataConfig, InstanceId, PlatformConfig, RequestId, StartupId, SystemClock,
    VersionId, WorkerId,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::runtime_features::{BuiltinBindingKind, version_runtime_features};
use open_compute_storage::worker_repository::WorkerRepository;
use open_compute_workers::{
    BundleLimits, CanonicalBundle, CreateVersionOutcome, CreateVersionRequest, ModuleInput,
    ModuleType, RuntimeValidator, ValidationCandidate, VersionContent, VersionController,
    VersionRuntimeFeatures,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

pub(super) struct RuntimeFeatureFixture {
    pub(super) _temp: tempfile::TempDir,
    pub(super) _mock: MockS3,
    pub(super) storage: Arc<PlatformStorage>,
    pub(super) artifacts: ArtifactStore,
    pub(super) artifact_cache: Arc<ArtifactCache>,
    pub(super) account: InstanceId,
    pub(super) worker: WorkerId,
    pub(super) version: VersionId,
    pub(super) descriptor_sha256: String,
    #[cfg(unix)]
    pub(super) ai_descriptor_sha256: Option<String>,
    pub(super) images_descriptor_sha256: Option<String>,
}

impl RuntimeFeatureFixture {
    pub(super) async fn create(features: VersionRuntimeFeatures) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(
            PlatformStorage::bootstrap(&storage_config(&temp.path().join("data")), &SystemClock)
                .unwrap(),
        );
        let account = storage.identity().instance_id;
        let worker = WorkerRepository::new(storage.db())
            .create_worker(
                account,
                "runtime-features",
                RequestId::generate(),
                1,
                1_000_000,
            )
            .unwrap()
            .0
            .id;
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
        let bundle = CanonicalBundle::build(
            "index.js",
            vec![ModuleInput {
                name: "index.js".to_owned(),
                module_type: ModuleType::EsModule,
                bytes: b"export default { fetch() { return new Response('ok'); } };".to_vec(),
            }],
            BundleLimits::default(),
        )
        .unwrap();
        let request = CreateVersionRequest {
            instance_id: account,
            worker_id: worker,
            idempotency_key: "runtime-features".to_owned(),
            content: VersionContent::Worker {
                bundle: bundle.into_bytes().into(),
                assets: None,
            },
            vars: BTreeMap::new(),
            secrets: BTreeMap::new(),
            bindings: BTreeMap::new(),
            services: BTreeMap::new(),
            runtime_features: features,
            queue_consumers: Vec::new(),
            crons: Vec::new(),
            deployment_source: Some(
                open_compute_storage::worker_repository::DeploymentSource::VersionsApi,
            ),
            observability: None,
            request_id: RequestId::generate(),
            now_ms: 1_000,
        };
        let result = VersionController::new(
            &storage,
            artifacts.clone(),
            Arc::new(AcceptAllValidator),
            BundleLimits::default(),
        )
        .create_version(request)
        .await
        .unwrap();
        let CreateVersionOutcome::Applied(result) = result else {
            panic!("first version unexpectedly replayed");
        };
        let (_, builtins) = version_runtime_features(storage.db(), result.version.id).unwrap();
        let images_descriptor_sha256 = builtins
            .iter()
            .find(|binding| binding.kind == BuiltinBindingKind::Images)
            .map(|binding| hex::encode(binding.descriptor_sha256));
        #[cfg(unix)]
        let ai_descriptor_sha256 = builtins
            .iter()
            .find(|binding| binding.kind == BuiltinBindingKind::Ai)
            .map(|binding| hex::encode(binding.descriptor_sha256));
        Self {
            _temp: temp,
            _mock: mock,
            storage,
            artifacts,
            artifact_cache,
            account,
            worker,
            version: result.version.id,
            descriptor_sha256: hex::encode(result.version.worker_code_sha256),
            #[cfg(unix)]
            ai_descriptor_sha256,
            images_descriptor_sha256,
        }
    }
}

struct AcceptAllValidator;

impl RuntimeValidator for AcceptAllValidator {
    fn validate(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>>
    {
        Box::pin(async { Ok(()) })
    }

    fn validate_deployment(
        &self,
        _candidate: ValidationCandidate,
    ) -> Pin<
        Box<dyn Future<Output = Result<StartupId, open_compute_core::PlatformError>> + Send + '_>,
    > {
        Box::pin(async { Ok(test_startup_id()) })
    }

    fn current_generation(&self) -> Option<StartupId> {
        Some(test_startup_id())
    }

    fn validate_entrypoint(
        &self,
        _candidate: ValidationCandidate,
        _entrypoint: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), open_compute_core::PlatformError>> + Send + '_>>
    {
        Box::pin(async { Ok(()) })
    }
}

fn test_startup_id() -> StartupId {
    "018f47a2-3b4c-7def-8abc-0123456789ab"
        .parse()
        .expect("fixed test startup id")
}

pub(super) fn storage_config(root: &Path) -> DataConfig {
    DataConfig {
        path: root.to_owned(),
        master_key_file: root.join("keys/master.key"),
        master_key_env: None,
        sqlite_busy_timeout_ms: 5_000,
        free_space_soft_bytes: 1_073_741_824,
        free_space_hard_bytes: 268_435_456,
    }
}

pub(super) fn artifact_store(mock: &MockS3) -> ArtifactStore {
    let data_root = if cfg!(windows) {
        r"C:\open-compute"
    } else {
        "/var/lib/open-compute"
    };
    let master_key = if cfg!(windows) {
        r"C:\open-compute\keys\master.key"
    } else {
        "/var/lib/open-compute/keys/master.key"
    };
    let config = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_root}'
master_key_file = '{master_key}'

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
        mock.endpoint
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
