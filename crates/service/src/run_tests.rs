use super::*;

#[cfg(unix)]
#[test]
fn scoped_daemon_requires_nonroot_user() {
    if rustix::process::getuid().is_root() {
        assert_eq!(
            validate_runtime_user().unwrap_err().code(),
            ErrorCode::PathInvalid
        );
    } else {
        validate_runtime_user().unwrap();
    }
}

#[test]
fn do_storage_health_tracks_watermarks_and_component_state() {
    let health = HealthCoordinator::new();
    let metrics = MetricsRegistry::new(
        &open_compute_core::MetricsConfig::default(),
        "test",
        "workerd",
    )
    .unwrap();
    let component = || {
        health
            .snapshot()
            .components
            .into_iter()
            .find(|component| component.name == ComponentName::DataDir)
            .unwrap()
    };

    let config = open_compute_core::DurableObjectsConfig::default();
    let stop = config.disk_stop_writes_free_bytes;
    let degraded = config.disk_degraded_free_bytes;
    for (available, state, reason, active_label) in [
        (
            stop - 1,
            ComponentState::Degraded,
            ReadinessReason::DiskHardLimit,
            "stop",
        ),
        (
            stop,
            ComponentState::Degraded,
            ReadinessReason::DiskSoftLimit,
            "high",
        ),
        (
            stop + 1,
            ComponentState::Degraded,
            ReadinessReason::DiskSoftLimit,
            "high",
        ),
        (
            degraded - 1,
            ComponentState::Degraded,
            ReadinessReason::DiskSoftLimit,
            "high",
        ),
        (
            degraded,
            ComponentState::Healthy,
            ReadinessReason::Ready,
            "normal",
        ),
        (
            degraded + 1,
            ComponentState::Healthy,
            ReadinessReason::Ready,
            "normal",
        ),
        (
            stop - 1,
            ComponentState::Degraded,
            ReadinessReason::DiskHardLimit,
            "stop",
        ),
        (
            degraded,
            ComponentState::Healthy,
            ReadinessReason::Ready,
            "normal",
        ),
    ] {
        report_do_storage_health(&config, available, &health, &metrics).unwrap();
        assert_eq!(component().state, state, "{available} bytes");
        assert_eq!(component().reason, Some(reason), "{available} bytes");
        let rendered = metrics.render(&health.snapshot());
        for label in ["normal", "high", "stop"] {
            let value = u8::from(label == active_label);
            assert!(rendered.lines().any(|line| {
                line == format!("oc_do_storage_watermark{{state=\"{label}\"}} {value}")
            }));
        }
    }
}

#[tokio::test]
async fn worker_maintenance_recovers_a_timed_out_delete_and_reclaims_only_its_artifact() {
    use open_compute_artifacts::ObjectBackend;
    use open_compute_core::{PlatformConfig, VersionId};
    use open_compute_storage::worker_repository::{
        EffectiveResourceLimits, NewVersion, NewVersionProducts, VersionContentKind, VersionState,
        idempotency_ref_id,
    };
    use sha2::{Digest, Sha256};

    let temporary = tempfile::tempdir().unwrap();
    let mut config = PlatformConfig::local_test_config();
    config.data.path = temporary.path().join("data");
    config.data.master_key_file = config.data.path.join("keys/master.key");
    let open_storage = || Arc::new(PlatformStorage::bootstrap(&config.data, &SystemClock).unwrap());
    let storage = open_storage();
    let instance = storage.identity().instance_id;
    let store = ArtifactStore::new(
        ObjectBackend::open_local(
            &open_compute_core::LocalObjectStorageConfig {
                path: config.data.path.join("objects"),
                free_space_hard_bytes: 1,
                free_space_soft_bytes: 1,
                ..Default::default()
            },
            instance,
            1_000_000,
        )
        .unwrap(),
    );
    let cache = Arc::new(
        ArtifactCache::open(
            storage.data_dir().artifact_cache_dir(),
            config.cache.clone(),
            StartupId::generate(),
        )
        .unwrap(),
    );
    let response_cache =
        Arc::new(CacheManager::open(&config.data.path, config.response_cache.clone()).unwrap());
    let metrics = Arc::new(MetricsRegistry::new(&config.metrics, "test", "workerd").unwrap());
    let policy = open_compute_core::WorkersConfig {
        retain_ready_versions: 1,
        retain_rejected_versions: 1,
        version_min_retention_ms: 1,
        artifact_gc_grace_ms: 0,
        delete_drain_timeout_ms: 0,
        delete_recovery_batch: 4,
        ..config.workers.clone()
    };
    let pins = VersionPins::new();
    let repo = WorkerRepository::new(storage.db());
    let request = RequestId::generate();
    let (worker, _) = repo
        .create_worker(instance, "maintenance-fixture", request, 1, 4)
        .unwrap();

    let mut versions = Vec::new();
    for (payload, created_at_ms) in [
        (b"pinned old bundle".as_slice(), 10),
        (b"unpinned old bundle".as_slice(), 20),
        (b"retained bundle".as_slice(), 30),
    ] {
        let digest: [u8; 32] = Sha256::digest(payload).into();
        let size = payload.len() as u64;
        let artifact = store
            .put_verified(
                futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                    payload,
                ))]),
                &hex::encode(digest),
                size,
            )
            .await
            .unwrap();
        let id = VersionId::generate();
        repo.insert_staging_version(
            &NewVersion {
                id,
                instance_id: instance,
                worker_id: worker.id,
                content_kind: VersionContentKind::Worker,
                artifact_sha256: Some(digest),
                artifact_size: Some(size),
                artifact_schema_version: Some(1),
                main_module: Some("index.js".to_owned()),
                worker_code_sha256: digest,
                compatibility_date: "2026-09-08".into(),
                compatibility_flags: Vec::new(),
                resource_limits: EffectiveResourceLimits::standard_defaults(),
                vars: Default::default(),
                secrets: Default::default(),
                request_id: request,
                now_ms: created_at_ms,
            },
            &NewVersionProducts::default(),
            4,
        )
        .unwrap();
        repo.begin_validation(id).unwrap();
        repo.mark_ready(id, created_at_ms + 1).unwrap();
        versions.push((id, artifact));
    }
    let [
        (old, old_artifact),
        (unpinned, unpinned_artifact),
        (retained, retained_artifact),
    ]: [(VersionId, ArtifactRef); 3] = versions.try_into().unwrap();
    for (key, expiry) in [("expired", 100), ("live", i64::MAX)] {
        repo.reserve_idempotency(instance, "version", key, "fixture", &[3; 32], 30, expiry)
            .unwrap();
        repo.complete_idempotency_with_version_ref(
            instance,
            "version",
            key,
            &[3; 32],
            b"{}",
            retained,
            &idempotency_ref_id(instance, "version", key),
            31,
        )
        .unwrap();
    }

    let in_flight = pins.pin(old).unwrap();
    run_worker_maintenance(
        &storage,
        &store,
        &cache,
        &response_cache,
        &pins,
        &policy,
        &SnapshotPins::Unavailable,
        &metrics,
    )
    .await;

    assert_eq!(repo.deleting_versions().unwrap(), [old]);
    assert_eq!(
        repo.get_version(instance, worker.id, unpinned)
            .unwrap()
            .state,
        VersionState::Tombstoned
    );
    assert_eq!(
        pins.pin(old).unwrap_err().code(),
        ErrorCode::VersionNotReady
    );
    let referrers = repo.version_referrers(retained).unwrap();
    assert_eq!(
        referrers
            .iter()
            .map(|reference| reference.ref_id.as_str())
            .collect::<Vec<_>>(),
        [idempotency_ref_id(instance, "version", "live")]
    );
    assert_eq!(
        store.open(&old_artifact).await.unwrap().as_ref(),
        b"pinned old bundle"
    );
    assert!(!store.is_absent(&unpinned_artifact).await.unwrap());
    drop(in_flight);
    drop(pins);
    drop(storage);

    let storage = open_storage();
    let repo = WorkerRepository::new(storage.db());
    assert_eq!(repo.recover_deleting_versions(request, 101, 4).unwrap(), 1);
    assert_eq!(
        repo.get_version(instance, worker.id, old).unwrap().state,
        VersionState::Tombstoned
    );
    assert_eq!(
        repo.get_version(instance, worker.id, retained)
            .unwrap()
            .state,
        VersionState::Ready
    );

    let snapshot_pins = SnapshotPins::Verified {
        artifact_refs: HashSet::from([old_artifact.clone()]),
        object_keys: HashSet::new(),
    };
    for (snapshot_pins, expected, old_absent) in [
        (snapshot_pins, 1, false),
        (SnapshotPins::empty(), 1, true),
        (SnapshotPins::empty(), 0, true),
    ] {
        assert_eq!(
            gc_worker_artifacts(
                &storage,
                &store,
                &policy,
                &snapshot_pins,
                Some(response_cache.clone())
            )
            .await
            .unwrap(),
            expected
        );
        assert!(store.is_absent(&unpinned_artifact).await.unwrap());
        assert_eq!(store.is_absent(&old_artifact).await.unwrap(), old_absent);
    }
    assert_eq!(
        store.open(&retained_artifact).await.unwrap().as_ref(),
        b"retained bundle"
    );
}
