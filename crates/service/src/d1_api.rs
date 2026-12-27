//! Shared D1 service composition without an HTTP transport contract.

use crate::d1_coordinator::D1Coordinator;
use crate::runtime_bridge::WorkerdTransport;
use open_compute_artifacts::ArtifactStore;
use open_compute_core::D1Config;
use open_compute_storage::PlatformStorage;
use open_compute_workers::ResourcePins;
use std::sync::Arc;
use std::time::Duration;

/// Shared D1 domain composition consumed by current API adapters.
#[derive(Clone)]
pub struct D1ApiState {
    pub(crate) storage: Arc<PlatformStorage>,
    pub(crate) artifacts: ArtifactStore,
    pins: ResourcePins,
    pub(crate) coordinator: Arc<D1Coordinator>,
    pub(crate) config: D1Config,
    pub(crate) max_resources_per_instance: u32,
    delete_drain_timeout: Duration,
}

impl std::fmt::Debug for D1ApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D1ApiState")
            .field("artifacts", &self.artifacts)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl D1ApiState {
    /// Bind central authority, system backup storage, `WorkerdTransport`, and limits.
    #[must_use]
    pub fn new(
        storage: Arc<PlatformStorage>,
        artifacts: ArtifactStore,
        pins: ResourcePins,
        transport: WorkerdTransport,
        config: D1Config,
        max_resources_per_instance: u32,
        delete_drain_timeout: Duration,
    ) -> Self {
        let coordinator = Arc::new(D1Coordinator::new(
            storage.clone(),
            pins.clone(),
            transport,
            config.clone(),
        ));
        Self {
            storage,
            artifacts,
            pins,
            coordinator,
            config,
            max_resources_per_instance,
            delete_drain_timeout,
        }
    }

    /// Attach the process fixed-series metrics registry to the D1 coordinator.
    #[must_use]
    pub fn with_metrics(self, metrics: Arc<crate::metrics::MetricsRegistry>) -> Self {
        self.coordinator.set_metrics(metrics);
        self
    }

    pub(crate) fn storage(&self) -> &Arc<PlatformStorage> {
        &self.storage
    }

    pub(crate) fn pins(&self) -> &ResourcePins {
        &self.pins
    }

    /// Borrow the shared `WorkerdTransport`-backed D1 management coordinator.
    #[must_use]
    pub(crate) fn coordinator(&self) -> &Arc<D1Coordinator> {
        &self.coordinator
    }

    /// Borrow the underlying `WorkerdTransport`.
    #[must_use]
    pub(crate) fn transport(&self) -> &WorkerdTransport {
        self.coordinator.transport()
    }

    pub(crate) const fn config(&self) -> &D1Config {
        &self.config
    }

    pub(crate) const fn delete_drain_timeout(&self) -> Duration {
        self.delete_drain_timeout
    }
}
