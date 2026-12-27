//! Single serialized D1 management, transfer, migration, and Time Travel authority routed through `WorkerdTransport`.

mod lanes;
mod migrations;
mod transfer;

use crate::metrics::{D1Operation as D1MetricOperation, MetricsRegistry};
use crate::runtime_bridge::{
    D1AdminExportResponse, D1AdminQueryLimits, D1AdminStatsResponse, WorkerdTransport,
    d1_admin_database_name,
};
pub(crate) use lanes::D1HandleManager;
use lanes::D1LaneLease;
use open_compute_core::{
    D1Config, ErrorCode, InstanceId, OperationClass, PlatformError, ResourceAvailability,
    ResourceId, ResourceState,
};
use open_compute_storage::PlatformStorage;
use open_compute_storage::d1::{
    D1DatabaseRecord, D1DatabaseRepository, D1ExportOptions, D1Statement, D1StatementResult,
};
use open_compute_workers::{ResourcePin, ResourcePins};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
pub use transfer::{D1TimeTravelRestoreResult, D1TimeTravelTarget, D1TransferGrant};

/// One owner for per-database management lanes, `WorkerdTransport` D1 admin RPCs, and completed history.
#[derive(Clone)]
pub struct D1Coordinator {
    storage: Arc<PlatformStorage>,
    pins: ResourcePins,
    transport: WorkerdTransport,
    config: D1Config,
    handles: D1HandleManager,
    metrics: Arc<Mutex<Option<Arc<MetricsRegistry>>>>,
}

impl std::fmt::Debug for D1Coordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D1Coordinator")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl D1Coordinator {
    /// Bind persisted authority, resource pins, `WorkerdTransport`, and validated D1 limits.
    #[must_use]
    pub fn new(
        storage: Arc<PlatformStorage>,
        pins: ResourcePins,
        transport: WorkerdTransport,
        config: D1Config,
    ) -> Self {
        Self {
            handles: D1HandleManager::new(
                config.max_open_databases,
                config.max_queued_operations_per_database,
                Duration::from_millis(config.idle_handle_ttl_ms),
            ),
            storage,
            pins,
            transport,
            config,
            metrics: Arc::new(Mutex::new(None)),
        }
    }

    /// Attach the process fixed-series metrics registry.
    pub fn set_metrics(&self, metrics: Arc<MetricsRegistry>) {
        self.handles.set_metrics(metrics.clone());
        *self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(metrics);
    }

    /// Borrow the underlying `WorkerdTransport`.
    #[must_use]
    pub(crate) fn transport(&self) -> &WorkerdTransport {
        &self.transport
    }

    /// Execute one official `/client/v4` D1 query or atomic batch through `WorkerdTransport`.
    pub(crate) async fn cloudflare_v4_query(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        statements: Vec<D1Statement>,
        raw: bool,
    ) -> Result<Vec<D1StatementResult>, PlatformError> {
        if statements.is_empty() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 query batch must not be empty",
            ));
        }
        let op = if statements.len() > 1 {
            D1MetricOperation::Batch
        } else {
            D1MetricOperation::Query
        };
        let started = Instant::now();
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let result = async {
            let (_pin, _lane, catalog) =
                self.acquire_lane(instance_id, resource_id, timeout).await?;
            let _admission =
                self.reserve_d1_mutation(self.config.max_result_bytes.saturating_add(64 * 1024))?;
            ensure_d1_storage_headroom(&self.storage)?;
            let db_name = d1_admin_database_name(instance_id, resource_id);
            let results = self
                .transport
                .d1_query_with_limits(
                    &db_name,
                    &statements,
                    raw,
                    timeout,
                    D1AdminQueryLimits {
                        max_result_rows: Some(u64::from(self.config.max_result_rows)),
                        max_result_bytes: Some(self.config.max_result_bytes),
                        max_database_bytes: Some(catalog.quota_bytes),
                    },
                )
                .await?;
            let total_rows = results
                .iter()
                .map(|r| u64::try_from(r.rows.len()).unwrap_or(u64::MAX))
                .fold(0_u64, u64::saturating_add);
            if total_rows > u64::from(self.config.max_result_rows) {
                return Err(PlatformError::new(
                    ErrorCode::D1LimitError,
                    "D1 query result exceeded max_result_rows",
                ));
            }
            let max_size_after = results.iter().map(|r| r.meta.size_after).max().unwrap_or(0);
            if max_size_after > catalog.quota_bytes {
                return Err(PlatformError::new(
                    ErrorCode::D1DatabaseFull,
                    "D1 database exceeded configured quota_bytes",
                ));
            }
            let encoded_bytes = serde_json::to_vec(&results)
                .map(|bytes| bytes.len() as u64)
                .map_err(|_| protocol_error())?;
            if encoded_bytes > self.config.max_result_bytes {
                return Err(PlatformError::new(
                    ErrorCode::D1LimitError,
                    "D1 query result exceeded max_result_bytes",
                ));
            }
            Ok(results)
        }
        .await;
        self.observe_query_result(op, started, &result);
        result
    }

    /// Execute one bounded SQL statement for tests/operator flows through `WorkerdTransport`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn operator_query(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        sql: String,
    ) -> Result<D1StatementResult, PlatformError> {
        if sql.trim().is_empty() {
            return Err(PlatformError::new(
                ErrorCode::ConfigInvalid,
                "D1 SQL must not be empty",
            ));
        }
        let results = self
            .cloudflare_v4_query(
                instance_id,
                resource_id,
                vec![D1Statement {
                    sql,
                    params: vec![],
                }],
                false,
            )
            .await?;
        results.into_iter().next().ok_or_else(|| {
            PlatformError::new(
                ErrorCode::D1InternalProtocolError,
                "D1 query returned no statement results",
            )
        })
    }

    /// Read table count and database size via `WorkerdTransport`.
    pub(crate) async fn stats(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
    ) -> Result<D1AdminStatsResponse, PlatformError> {
        let timeout = Duration::from_millis(self.config.query_timeout_ms);
        let (_pin, _lane, _catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let db_name = d1_admin_database_name(instance_id, resource_id);
        self.transport.d1_stats(&db_name).await
    }

    /// Best-effort wipe of a deleted database's DO schema objects via `WorkerdTransport`.
    pub(crate) async fn delete_database_data(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
    ) -> Result<(), PlatformError> {
        if !self.transport.is_runtime_attached() {
            return Ok(());
        }
        let db_name = d1_admin_database_name(instance_id, resource_id);
        let _ = self.transport.d1_delete(&db_name).await?;
        Ok(())
    }

    /// Export live database SQL through its serialized operation lane.
    pub(crate) async fn export_live_sql(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        options: &D1ExportOptions,
    ) -> Result<D1AdminExportResponse, PlatformError> {
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, _catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let db_name = d1_admin_database_name(instance_id, resource_id);
        self.transport.d1_export(&db_name, options).await
    }

    pub(super) async fn acquire_lane(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        timeout: Duration,
    ) -> Result<(ResourcePin, D1LaneLease, D1DatabaseRecord), PlatformError> {
        let pin = self.pins.try_pin(resource_id)?;
        let lane = self.handles.acquire(resource_id, timeout).await?;
        let storage = self.storage.clone();
        let catalog = tokio::task::spawn_blocking(move || {
            let record = D1DatabaseRepository::new(storage.db()).get(instance_id, resource_id)?;
            if record.resource.state != ResourceState::Ready {
                return Err(PlatformError::new(
                    ErrorCode::ResourceNotReady,
                    "D1 database is not ready",
                ));
            }
            if record.resource.availability != ResourceAvailability::Healthy {
                return Err(PlatformError::new(
                    ErrorCode::ResourceUnavailable,
                    "D1 database is quarantined",
                ));
            }
            Ok(record)
        })
        .await
        .map_err(|_| protocol_error())??;
        Ok((pin, lane, catalog))
    }

    pub(super) fn reserve_d1_mutation(
        &self,
        bytes: u64,
    ) -> Result<open_compute_core::admission::AdmissionReservation, PlatformError> {
        let result = self.storage.reserve_mutation(bytes);
        if let Some(metrics) = self.metrics_snapshot() {
            metrics.observe_admission(
                OperationClass::D1,
                result.as_ref().err().map(PlatformError::code),
            );
        }
        result
    }

    pub(super) fn metrics_snapshot(&self) -> Option<Arc<MetricsRegistry>> {
        self.metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn observe_query_result(
        &self,
        operation: D1MetricOperation,
        started: Instant,
        result: &Result<Vec<D1StatementResult>, PlatformError>,
    ) {
        let Some(metrics) = self.metrics_snapshot() else {
            return;
        };
        match result {
            Ok(results) => {
                let readonly = results.iter().all(|r| !r.meta.changed_db);
                let rows_output = results
                    .iter()
                    .map(|r| r.meta.rows_read)
                    .fold(0_u64, u64::saturating_add);
                let rows_written = results
                    .iter()
                    .map(|r| r.meta.rows_written)
                    .fold(0_u64, u64::saturating_add);
                let result_bytes = results.iter().map(|r| r.meta.size_after).max().unwrap_or(0);
                metrics.observe_d1_operation(
                    operation,
                    readonly,
                    true,
                    started.elapsed(),
                    rows_output,
                    rows_written,
                    result_bytes,
                );
            }
            Err(error) => {
                metrics.observe_product_error(OperationClass::D1, error.code());
                metrics.observe_d1_operation(operation, false, false, started.elapsed(), 0, 0, 0);
                metrics.inc_d1_error(operation, error.code());
            }
        }
    }
}

/// Ensure D1 filesystem free space stays above the configured safety floor before mutating.
pub(crate) fn ensure_d1_storage_headroom(storage: &PlatformStorage) -> Result<(), PlatformError> {
    let (available, _total) = open_compute_host::filesystem_space(storage.data_dir().root())
        .map_err(|_| {
            PlatformError::new(
                ErrorCode::ResourceUnavailable,
                "D1 filesystem capacity is unavailable",
            )
        })?;
    if available < storage.free_space_hard_bytes() {
        return Err(PlatformError::new(
            ErrorCode::D1DatabaseFull,
            "D1 filesystem free-space safety floor was reached",
        ));
    }
    Ok(())
}

pub(super) fn checked_wall_now_ms() -> i64 {
    open_compute_core::wall_time_ms()
}

pub(super) fn protocol_error() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1InternalProtocolError,
        "D1 execution task failed",
    )
}

#[cfg(test)]
#[path = "d1_coordinator_tests.rs"]
mod tests;
