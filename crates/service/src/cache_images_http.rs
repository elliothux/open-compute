//! Authenticated operator controls for response-cache lifecycle and Images capacity.

use crate::images_backend::ImageBindingService;
use crate::metrics::MetricsRegistry;
use crate::run::gc_worker_artifacts;
use crate::runtime_bridge::WorkerdTransport;
use crate::snapshot_pins::SnapshotPins;
use open_compute_artifacts::ArtifactStore;
use open_compute_core::{PlatformError, WorkersConfig};
use open_compute_storage::PlatformStorage;
use open_compute_storage::cache::CacheStats;
use std::sync::Arc;

/// Composed operator-only P3.3 authority.
#[derive(Clone)]
pub(crate) struct CacheImagesApiState {
    storage: Arc<PlatformStorage>,
    transport: WorkerdTransport,
    images: Arc<ImageBindingService>,
    artifacts: ArtifactStore,
    workers: WorkersConfig,
    snapshot_pins: Arc<SnapshotPins>,
    metrics: Arc<MetricsRegistry>,
}

impl std::fmt::Debug for CacheImagesApiState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CacheImagesApiState")
            .finish_non_exhaustive()
    }
}

impl CacheImagesApiState {
    /// Compose already-verified local authorities behind the existing admin capability.
    #[must_use]
    pub(crate) fn new(
        storage: Arc<PlatformStorage>,
        transport: WorkerdTransport,
        images: Arc<ImageBindingService>,
        artifacts: ArtifactStore,
        workers: WorkersConfig,
        snapshot_pins: Arc<SnapshotPins>,
        metrics: Arc<MetricsRegistry>,
    ) -> Self {
        Self {
            storage,
            transport,
            images,
            artifacts,
            workers,
            snapshot_pins,
            metrics,
        }
    }

    /// Inspect the process-wide response-cache authority via the private runtime bridge.
    pub(crate) async fn cache_stats(&self) -> Result<CacheStats, PlatformError> {
        let stats = if self.transport.is_runtime_attached() {
            let remote = self.transport.cache_stats(None, None).await?;
            CacheStats {
                entries: remote.entries,
                body_bytes: remote.body_bytes,
                metadata_bytes: remote.metadata_bytes,
                active_refreshes: 0,
                open_databases: 0,
            }
        } else {
            CacheStats::default()
        };
        self.metrics.set_response_cache_stats(stats);
        Ok(stats)
    }

    /// Run the existing artifact garbage-collection workflow.
    pub(crate) async fn garbage_collect(&self) -> Result<u64, PlatformError> {
        gc_worker_artifacts(
            &self.storage,
            &self.artifacts,
            &self.workers,
            &self.snapshot_pins,
        )
        .await
    }

    /// Inspect the bounded native Images admission authority.
    pub(crate) fn image_capacity(
        &self,
    ) -> Result<crate::images_backend::ImageCapacity, PlatformError> {
        self.images.capacity()
    }
}

#[cfg(test)]
#[path = "cache_images_http_tests.rs"]
mod tests;
