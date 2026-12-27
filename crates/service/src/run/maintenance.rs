use super::*;

pub(super) async fn run_worker_maintenance(
    storage: &Arc<PlatformStorage>,
    store: &ArtifactStore,
    cache: &Arc<ArtifactCache>,
    transport: &WorkerdTransport,
    pins: &VersionPins,
    config: &open_compute_core::WorkersConfig,
    snapshot_pins: &SnapshotPins,
    metrics: &Arc<MetricsRegistry>,
) {
    let now = open_compute_core::wall_time_ms();
    let storage_for_db = storage.clone();
    let batch = config.delete_recovery_batch;
    let policy = config.clone();
    let pass = tokio::task::spawn_blocking(move || {
        let repo = WorkerRepository::new(storage_for_db.db());
        let _ = repo.prune_expired_idempotency(now, batch)?;
        let candidates = repo.retention_candidates(
            now,
            policy.version_min_retention_ms,
            policy.retain_ready_versions,
            policy.retain_rejected_versions,
            batch,
        )?;
        Ok::<_, PlatformError>(candidates)
    })
    .await;
    let candidates = match pass {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            tracing::warn!(
                code = error.code().as_str(),
                "Worker maintenance DB pass failed"
            );
            return;
        }
        Err(_) => {
            tracing::warn!("Worker maintenance DB task failed");
            return;
        }
    };
    let rollback_policy = open_compute_storage::worker_repository::VersionRollbackPolicy {
        now_ms: now,
        min_age_ms: config.version_min_retention_ms,
        retain_ready: config.retain_ready_versions,
        retain_rejected: config.retain_rejected_versions,
    };
    for candidate in candidates {
        let storage_for_begin = storage.clone();
        let begin = tokio::task::spawn_blocking(move || {
            WorkerRepository::new(storage_for_begin.db()).begin_version_delete_checked(
                candidate.instance_id,
                candidate.worker_id,
                candidate.version_id,
                Some(rollback_policy),
            )
        })
        .await;
        if !matches!(begin, Ok(Ok(()))) {
            pins.unfence(candidate.version_id);
            continue;
        }
        if pins
            .fence_and_wait(
                candidate.version_id,
                Duration::from_millis(config.delete_drain_timeout_ms),
            )
            .await
            .is_err()
        {
            // Keep both the SQLite deleting state and memory fence. A future
            // process restart has no surviving in-flight pins and recovers it.
            continue;
        }
        let storage_for_finish = storage.clone();
        let finish = tokio::task::spawn_blocking(move || {
            WorkerRepository::new(storage_for_finish.db()).finalize_version_delete_checked(
                candidate.instance_id,
                candidate.worker_id,
                candidate.version_id,
                Some(rollback_policy),
                RequestId::generate(),
                now,
            )
        })
        .await;
        if matches!(finish, Ok(Ok(()))) {
            pins.retire_fence(candidate.version_id);
        } else {
            tracing::warn!("Worker retention finalization failed");
        }
    }
    if let Err(error) = gc_worker_artifacts(storage, store, config, snapshot_pins).await {
        tracing::warn!(
            code = error.code().as_str(),
            "Worker artifact GC pass failed"
        );
    }
    if let Err(error) = cache.evict_if_needed().await {
        tracing::warn!(
            code = error.code().as_str(),
            "Worker cache eviction pass failed"
        );
    }
    if transport.is_runtime_running() {
        match transport.cache_stats(None, None).await {
            Ok(stats) => {
                metrics.set_response_cache_stats(open_compute_storage::cache::CacheStats {
                    entries: stats.entries,
                    body_bytes: stats.body_bytes,
                    metadata_bytes: stats.metadata_bytes,
                    active_refreshes: 0,
                    open_databases: 0,
                });
            }
            Err(error) => tracing::warn!(
                code = error.code().as_str(),
                "Response cache metrics inspection failed"
            ),
        }
    }
}

pub(crate) async fn gc_worker_artifacts(
    storage: &Arc<PlatformStorage>,
    store: &ArtifactStore,
    config: &open_compute_core::WorkersConfig,
    snapshot_pins: &SnapshotPins,
) -> Result<u64, PlatformError> {
    let gc_fence = store.fence_version_gc().await;
    let storage_for_refs = storage.clone();
    let references = match tokio::task::spawn_blocking(move || {
        WorkerRepository::new(storage_for_refs.db()).referenced_artifacts()
    })
    .await
    {
        Ok(Ok(references)) => references,
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::ArtifactUnavailable,
                "artifact reference inspection failed",
            ));
        }
    };
    let mut retained = HashSet::new();
    for (digest, size) in references {
        if let Ok(reference) = ArtifactRef::new(ARTIFACT_KEY_VERSION, &hex::encode(digest), size) {
            retained.insert(reference);
        }
    }
    snapshot_pins.extend_artifacts(&mut retained)?;
    let grace = SystemTime::now()
        .checked_sub(Duration::from_millis(config.artifact_gc_grace_ms))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let removed = store.gc_unreferenced(&gc_fence, &retained, grace).await?;
    let retained_sha256s: HashSet<String> = retained
        .iter()
        .map(|artifact| artifact.sha256_hex().to_owned())
        .collect();
    let data_root = storage.data_dir().root().to_path_buf();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        crate::workerd_assets::gc_unreferenced_workerd_assets(&data_root, &retained_sha256s, grace)
    })
    .await
    .map_err(|_| {
        PlatformError::new(
            ErrorCode::AssetStorageUnavailable,
            "workerd assets GC task failed",
        )
    })
    .and_then(|res| res)
    {
        tracing::warn!(
            code = error.code().as_str(),
            "Materialized workerd Static Assets GC failed"
        );
    }
    Ok(removed)
}
