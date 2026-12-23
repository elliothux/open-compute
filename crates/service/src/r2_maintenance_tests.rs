use super::*;
use open_compute_artifacts::{Fault, MapEnv, MockS3, ObjectBackend, resolve_s3_credentials_with};
use open_compute_core::config::DataConfig;
use open_compute_core::{
    BindingKind, PlatformConfig, RequestId, ResourceAvailability, SystemClock,
};
use open_compute_storage::resources::{
    ReserveResourceCreate, ResourceCreateReservation, ResourceRepository,
};
use std::time::Duration;

#[tokio::test]
async fn probes_debounce_provider_failures_isolate_collision_and_recover() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("data");
    let storage = Arc::new(
        PlatformStorage::bootstrap(
            &DataConfig {
                path: root.clone(),
                master_key_file: root.join("keys/master.key"),
                master_key_env: None,
                sqlite_busy_timeout_ms: 5_000,
                free_space_soft_bytes: 1_073_741_824,
                free_space_hard_bytes: 1,
            },
            &SystemClock,
        )
        .unwrap(),
    );
    let mock = MockS3::spawn("open-compute").await;
    let (data_path, master_key) = if cfg!(windows) {
        (r"C:\open-compute", r"C:\open-compute\keys\master.key")
    } else {
        (
            "/var/lib/open-compute",
            "/var/lib/open-compute/keys/master.key",
        )
    };
    let s3 = PlatformConfig::from_toml_str(&format!(
        r#"
[data]
path = '{data_path}'
master_key_file = '{master_key}'

[storage]
backend = "s3"
endpoint = "{}"
bucket = "open-compute"
prefix = "system/"
r2_prefix = "tenant/r2/"
connect_timeout_ms = 100
request_timeout_ms = 1000
"#,
        mock.endpoint
    ))
    .unwrap()
    .object_storage
    .as_s3()
    .expect("S3 config")
    .clone();
    let credentials = resolve_s3_credentials_with(
        &s3,
        &MapEnv::new()
            .with("S3_ACCESS_KEY_ID", "test-access")
            .with("S3_SECRET_ACCESS_KEY", "test-secret"),
    )
    .unwrap();
    let objects =
        R2ObjectStore::new(ObjectBackend::connect_s3(&s3, &credentials, 1024 * 1024).unwrap());
    let config = R2Config {
        operation_timeout_ms: 500,
        ..R2Config::default()
    };
    let account = storage.identity().instance_id;
    let resource_id = ResourceId::generate();
    let fingerprint = storage.crypto().fingerprint_request(b"r2-maintenance");
    let ResourceCreateReservation::Reserved(resource) = ResourceRepository::new(storage.db())
        .reserve_create(
            &ReserveResourceCreate {
                instance_id: account,
                kind: BindingKind::R2Bucket,
                name: "maintenance",
                idempotency_key: "r2-maintenance",
                fingerprint_key_id: storage.crypto().fingerprint_key_id(),
                request_fingerprint: &fingerprint,
                resource_id,
                driver_schema_version: open_compute_storage::r2::R2_SCHEMA_VERSION,
                request_id: RequestId::generate(),
                now_ms: 10,
                expires_at_ms: 10_000,
            },
            1_000_000,
        )
        .unwrap()
    else {
        panic!("expected reserved R2 resource")
    };
    let pins = ResourcePins::new();
    R2Controller::new(&storage, objects.clone(), pins.clone(), config.clone())
        .reconcile(&resource, 11)
        .await
        .unwrap();

    let health = HealthCoordinator::new();
    health
        .set_component(
            ComponentName::ObjectStorage,
            ComponentState::Healthy,
            Some(ReadinessReason::Ready),
        )
        .unwrap();
    let mut maintenance = R2Maintenance::default();
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert!(
        R2BucketRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .last_probe_at_ms
            .is_some()
    );

    mock.set_fault(Fault::NotFound);
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Unavailable
    );

    mock.set_fault(Fault::None);
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Healthy
    );

    mock.set_fault(Fault::Auth);
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Healthy
    );
    maintenance.provider_failures.insert(
        resource_id,
        Instant::now() - MIN_PROVIDER_DEBOUNCE - Duration::from_secs(1),
    );
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Degraded
    );
    assert_eq!(
        health
            .snapshot()
            .components
            .into_iter()
            .find(|component| component.name == ComponentName::ObjectStorage)
            .unwrap()
            .state,
        ComponentState::Degraded
    );
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Unavailable
    );

    mock.set_fault(Fault::None);
    maintenance
        .run(&storage, &objects, &pins, &config, &health)
        .await;
    assert_eq!(
        ResourceRepository::new(storage.db())
            .get(account, resource_id)
            .unwrap()
            .availability,
        ResourceAvailability::Healthy
    );
    assert_eq!(
        health
            .snapshot()
            .components
            .into_iter()
            .find(|component| component.name == ComponentName::ObjectStorage)
            .unwrap()
            .state,
        ComponentState::Healthy
    );
}
