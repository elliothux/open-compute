//! P1 release identity and queryable capability output.

use crate::config_load::LoadedConfig;
use crate::embedded_dashboard::embedded_dashboard_assets_sha256;
use open_compute_core::config::ObservabilityConfig;
use open_compute_core::{
    CacheConfig, CapabilityInventoryV1, CfCapabilitiesV1, D1Config, DurableObjectsConfig,
    ErrorCode, HardeningConfig, KvConfig, ManagementApiCapabilitiesV1, PlatformCapabilitiesV1,
    PlatformConfig, PlatformError, PlatformReleaseIdentityV1, PlatformReleaseMetadataV1,
    ProductCapabilityV1, R2Config, RuntimeCapabilityV1, SchedulerConfig, TypeSourceIdentityV1,
    WorkersConfig, WorkersObservabilityCapabilitiesV1,
};
use open_compute_runtime::{embedded_runtime_assets_sha256, embedded_runtime_lock};
use open_compute_storage::queues::{
    QUEUE_MAX_BATCH_BYTES, QUEUE_MAX_BATCH_MESSAGES, QUEUE_MAX_DELAY_SECONDS,
    QUEUE_MAX_MESSAGE_BYTES,
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;

const FACADE_CAPABILITY_VERSION: u32 = 1;
const SNAPSHOT_FORMAT_VERSION: u32 = 1;

#[derive(Serialize)]
struct SnapshotPolicyV1<'a> {
    schema_version: u32,
    sqlite_busy_timeout_ms: u64,
    free_space_soft_bytes: u64,
    free_space_hard_bytes: u64,
    hardening: &'a HardeningConfig,
    workers: &'a WorkersConfig,
    kv: &'a KvConfig,
    r2: &'a R2Config,
    d1: &'a D1Config,
    artifacts: &'a open_compute_core::ArtifactsConfig,
    durable_objects: &'a DurableObjectsConfig,
    scheduler: &'a SchedulerConfig,
    workflows: &'a open_compute_core::WorkflowsConfig,
    cache: &'a CacheConfig,
    response_cache: &'a open_compute_core::ResponseCacheConfig,
    images: &'a open_compute_core::ImagesConfig,
    document_parser: &'a open_compute_core::DocumentParserConfig,
    observability: &'a ObservabilityConfig,
}

type ProductRegistry = (
    TypeSourceIdentityV1,
    BTreeMap<String, ProductCapabilityV1>,
    ManagementApiCapabilitiesV1,
    WorkersObservabilityCapabilitiesV1,
    CfCapabilitiesV1,
);

/// Build the complete production capability registry from embedded release inputs.
pub fn platform_capabilities(
    config: &PlatformConfig,
) -> Result<PlatformCapabilitiesV1, PlatformError> {
    let (runtime_lock, lock_bytes) = embedded_runtime_lock()?;
    let (compatibility, system_workers) = open_compute_runtime::embedded_runtime_compatibility()?;
    let lock_sha256 = hex::encode(Sha256::digest(lock_bytes));
    let assets_sha256 = embedded_runtime_assets_sha256().to_owned();
    let release = PlatformReleaseIdentityV1 {
        schema_version: 1,
        platform_version: env!("CARGO_PKG_VERSION").to_owned(),
        git_revision: option_env!("OPEN_COMPUTE_GIT_REVISION")
            .unwrap_or("unknown")
            .to_owned(),
        rust_msrv: "1.100.1".to_owned(),
        workerd_version: runtime_lock.expected_version_output.clone(),
        workerd_lock_sha256: lock_sha256.clone(),
        runtime_assets_sha256: assets_sha256,
        dashboard_assets_sha256: embedded_dashboard_assets_sha256().to_owned(),
        facade_capability_version: FACADE_CAPABILITY_VERSION,
        snapshot_format_version: SNAPSHOT_FORMAT_VERSION,
    };
    let (type_source, products, management_api, workers_observability, cf) = product_registry()?;
    let limits = limit_registry(config);
    let capabilities = PlatformCapabilitiesV1 {
        schema_version: 1,
        release,
        runtime: RuntimeCapabilityV1 {
            compatibility,
            system_workers,
            workerd_lock_sha256: lock_sha256,
            workers_types_version: type_source.workers_types_version,
            workers_types_git_head: type_source.git_head,
            workers_types_package_sha256: type_source.package_sha256,
            workers_types_index_sha256: type_source.index_sha256,
            workers_types_ast_sha256: type_source.ast_sha256,
        },
        products,
        management_api,
        workers_observability,
        cf,
        limits,
    };
    if !capabilities.validate() {
        return Err(capability_invalid());
    }
    Ok(capabilities)
}

/// Build the current release metadata from the same production registries.
pub fn platform_release_metadata(
    loaded: &LoadedConfig,
) -> Result<PlatformReleaseMetadataV1, PlatformError> {
    platform_release_metadata_from_release(platform_capabilities(&loaded.config)?.release)
}

/// Build the current release metadata from an already-computed release identity.
pub fn platform_release_metadata_from_release(
    release: PlatformReleaseIdentityV1,
) -> Result<PlatformReleaseMetadataV1, PlatformError> {
    let metadata = PlatformReleaseMetadataV1 {
        schema_version: 1,
        release,
        object_formats: BTreeMap::from([
            ("ai_search_objects".to_owned(), 1),
            ("artifacts".to_owned(), 1),
            ("kv_backups".to_owned(), 1),
            ("d1_backups".to_owned(), 1),
            ("r2".to_owned(), 1),
            ("snapshots".to_owned(), 1),
        ]),
        workerd_local_disk_gate_result: "p0.7-stock-workerd".to_owned(),
        conformance_result: "workflow-current".to_owned(),
        websocket_hibernation_result: "p0.7-stock-workerd".to_owned(),
    };
    if !metadata.validate() {
        return Err(capability_invalid());
    }
    Ok(metadata)
}

/// Hash the redacted storage and product policy that a fresh restore must preserve.
pub fn platform_config_policy_sha256(loaded: &LoadedConfig) -> Result<String, PlatformError> {
    let config = &loaded.config;
    let bytes = serde_json::to_vec(&SnapshotPolicyV1 {
        schema_version: 1,
        sqlite_busy_timeout_ms: config.data.sqlite_busy_timeout_ms,
        free_space_soft_bytes: config.data.free_space_soft_bytes,
        free_space_hard_bytes: config.data.free_space_hard_bytes,
        hardening: &config.hardening,
        workers: &config.workers,
        kv: &config.kv,
        r2: &config.r2,
        d1: &config.d1,
        artifacts: &config.artifacts,
        durable_objects: &config.durable_objects,
        scheduler: &config.scheduler,
        workflows: &config.workflows,
        cache: &config.cache,
        response_cache: &config.response_cache,
        images: &config.images,
        document_parser: &config.document_parser,
        observability: &config.observability,
    })
    .map_err(|_| capability_invalid())?;
    let mut digest = Sha256::new();
    digest.update(b"open-compute/snapshot-config-policy/v1\0");
    digest.update(bytes);
    Ok(hex::encode(digest.finalize()))
}

/// Write deterministic human or versioned JSON capability output.
pub fn write_capabilities(
    capabilities: &PlatformCapabilitiesV1,
    out: &mut impl Write,
    json: bool,
) -> Result<(), PlatformError> {
    if json {
        serde_json::to_writer(&mut *out, capabilities).map_err(|_| capability_invalid())?;
        writeln!(out).map_err(|_| capability_invalid())?;
    } else {
        writeln!(out, "CAPABILITIES V{}", capabilities.schema_version)
            .map_err(|_| capability_invalid())?;
        writeln!(
            out,
            "release={} workerd={}",
            capabilities.release.platform_version, capabilities.release.workerd_version
        )
        .map_err(|_| capability_invalid())?;
        let compatibility = &capabilities.runtime.compatibility;
        let input_flags = compatibility
            .features
            .iter()
            .map(|feature| {
                usize::from(feature.enable_flag.is_some())
                    + usize::from(feature.disable_flag.is_some())
            })
            .sum::<usize>();
        writeln!(
            out,
            "compatibility maximum={} validation={} features={} input_flags={} experimental={}",
            compatibility.binary_maximum_date,
            compatibility.validation,
            compatibility.features.len(),
            input_flags,
            compatibility.experimental_enabled,
        )
        .map_err(|_| capability_invalid())?;
        writeln!(out, "use --json for the complete compatibility catalog")
            .map_err(|_| capability_invalid())?;
        for (name, capability) in &capabilities.products {
            writeln!(
                out,
                "{name} {:?} members={}",
                capability.status,
                capability.members.len()
            )
            .map_err(|_| capability_invalid())?;
        }
    }
    Ok(())
}

fn product_registry() -> Result<ProductRegistry, PlatformError> {
    let inventory: CapabilityInventoryV1 = serde_json::from_slice(include_bytes!(
        "../../../share/cloudflare-capabilities.json"
    ))
    .map_err(|_| capability_invalid())?;
    if !inventory.validate() {
        return Err(capability_invalid());
    }
    Ok((
        inventory.source,
        inventory.products,
        inventory.management_api,
        inventory.workers_observability,
        inventory.cf,
    ))
}

fn limit_registry(config: &PlatformConfig) -> BTreeMap<String, u64> {
    let mut limits = workflow_limits(config);
    limits.extend(platform_limits(config));
    limits.extend(queue_and_cache_limits(config));
    limits.extend(media_limits(config));
    if let Some(browser) = &config.browser {
        for (name, value) in [
            ("max_sessions", u64::from(browser.max_sessions)),
            (
                "max_history_entries",
                u64::from(browser.max_history_entries),
            ),
            ("history_retention_ms", browser.history_retention_ms),
            (
                "max_pending_acquires",
                u64::from(browser.max_pending_acquires),
            ),
            ("acquire_timeout_ms", browser.acquire_timeout_ms),
            ("command_timeout_ms", browser.command_timeout_ms),
            ("max_connections", u64::from(browser.max_connections)),
            (
                "max_frontend_requests",
                u64::from(browser.max_frontend_requests),
            ),
            ("max_actions", u64::from(browser.max_actions)),
            ("max_body_bytes", browser.max_body_bytes),
            ("max_download_bytes", browser.max_download_bytes),
            ("max_download_files", u64::from(browser.max_download_files)),
            ("max_result_bytes", browser.max_result_bytes),
            ("max_message_bytes", browser.max_message_bytes),
            (
                "max_queued_messages",
                u64::from(browser.max_queued_messages),
            ),
        ] {
            limits.insert(format!("browser.{name}"), value);
        }
    }
    limits
}

fn workflow_limits(config: &PlatformConfig) -> BTreeMap<String, u64> {
    BTreeMap::from([
        (
            "workflows.max_json_bytes".to_owned(),
            open_compute_core::workflow::WORKFLOW_VALUE_MAX_BYTES as u64,
        ),
        (
            "workflows.max_steps".to_owned(),
            u64::from(config.workflows.max_steps),
        ),
        (
            "workflows.max_state_bytes".to_owned(),
            config.workflows.max_state_bytes,
        ),
        (
            "workflows.max_total_state_bytes".to_owned(),
            config.workflows.max_total_state_bytes,
        ),
        (
            "workflows.max_instances".to_owned(),
            u64::from(config.workflows.max_instances),
        ),
        (
            "workflows.max_instances_per_definition".to_owned(),
            u64::from(config.workflows.max_instances_per_definition),
        ),
        (
            "workflows.max_active".to_owned(),
            u64::from(config.workflows.max_active),
        ),
        ("workflows.lease_ms".to_owned(), config.workflows.lease_ms),
        (
            "workflows.heartbeat_ms".to_owned(),
            config.workflows.heartbeat_ms,
        ),
        (
            "workflows.dispatch_timeout_ms".to_owned(),
            config.workflows.dispatch_timeout_ms,
        ),
        (
            "workflows.max_parallel_steps".to_owned(),
            u64::from(config.workflows.max_parallel_steps),
        ),
        (
            "workflows.max_buffered_events".to_owned(),
            u64::from(config.workflows.max_buffered_events),
        ),
        (
            "workflows.max_event_bytes".to_owned(),
            config.workflows.max_event_bytes,
        ),
        (
            "workflows.default_success_retention_ms".to_owned(),
            config.workflows.default_retention.success_retention_ms,
        ),
        (
            "workflows.default_error_retention_ms".to_owned(),
            config.workflows.default_retention.error_retention_ms,
        ),
        (
            "workflows.max_attempt_ms".to_owned(),
            config
                .workflows
                .dispatch_timeout_ms
                .saturating_sub(open_compute_core::workflow::WORKFLOW_DRAIN_MARGIN_MS)
                .min(open_compute_core::workflow::WORKFLOW_MAX_ATTEMPT_MS),
        ),
        (
            "workflows.max_retry_delay_ms".to_owned(),
            open_compute_core::workflow::WORKFLOW_MAX_RETRY_DELAY_MS,
        ),
        (
            "workflows.max_duration_ms".to_owned(),
            open_compute_core::workflow::WORKFLOW_MAX_DURATION_MS,
        ),
        (
            "scheduler.pools.workflow.max_in_flight".to_owned(),
            u64::from(
                config
                    .scheduler
                    .pool(open_compute_core::SchedulerKind::Workflow)
                    .max_in_flight,
            ),
        ),
    ])
}

fn platform_limits(config: &PlatformConfig) -> BTreeMap<String, u64> {
    let alarm = config
        .scheduler
        .pool(open_compute_core::SchedulerKind::Alarm);
    let queue = config
        .scheduler
        .pool(open_compute_core::SchedulerKind::Queue);
    let cron = config
        .scheduler
        .pool(open_compute_core::SchedulerKind::Cron);
    BTreeMap::from([
        (
            "workers.official_max_total_module_bytes".to_owned(),
            WorkersConfig::OFFICIAL_MAX_TOTAL_MODULE_BYTES,
        ),
        (
            "workers.max_total_module_bytes".to_owned(),
            config.workers.max_total_module_bytes,
        ),
        (
            "observability.retention_ms".to_owned(),
            config.observability.retention_ms,
        ),
        (
            "observability.max_database_bytes".to_owned(),
            config.observability.max_database_bytes,
        ),
        (
            "observability.max_invocation_log_bytes".to_owned(),
            config.observability.max_invocation_log_bytes,
        ),
        (
            "observability.max_tail_sessions_per_script".to_owned(),
            u64::from(config.observability.max_tail_sessions_per_script),
        ),
        (
            "observability.query_max_events".to_owned(),
            u64::from(config.observability.query_max_events),
        ),
        (
            "observability.query_max_timeframe_ms".to_owned(),
            config.observability.query_max_timeframe_ms,
        ),
        (
            "kv.namespace_quota_bytes".to_owned(),
            config.kv.namespace_quota_bytes,
        ),
        ("r2.max_object_bytes".to_owned(), config.r2.max_object_bytes),
        (
            "r2.max_staging_bytes".to_owned(),
            config.r2.max_staging_bytes,
        ),
        (
            "d1.database_quota_bytes".to_owned(),
            config.d1.database_quota_bytes,
        ),
        (
            "artifacts.max_request_bytes".to_owned(),
            config.artifacts.max_request_bytes,
        ),
        (
            "artifacts.max_repository_bytes".to_owned(),
            config.artifacts.max_repository_bytes,
        ),
        (
            "artifacts.max_object_response_bytes".to_owned(),
            config.artifacts.max_object_response_bytes,
        ),
        (
            "artifacts.lease_drain_timeout_ms".to_owned(),
            config.artifacts.lease_drain_timeout_ms,
        ),
        (
            "artifacts.import_timeout_ms".to_owned(),
            config.artifacts.import_timeout_ms,
        ),
        (
            "artifacts.token_ttl_seconds".to_owned(),
            u64::from(config.artifacts.token_ttl_seconds),
        ),
        (
            "artifacts.max_token_ttl_seconds".to_owned(),
            u64::from(config.artifacts.max_token_ttl_seconds),
        ),
        (
            "durable_objects.max_in_flight_dispatches".to_owned(),
            u64::from(config.durable_objects.max_in_flight_dispatches),
        ),
        (
            "durable_objects.disk_stop_writes_free_bytes".to_owned(),
            config.durable_objects.disk_stop_writes_free_bytes,
        ),
        (
            "durable_objects.disk_degraded_free_bytes".to_owned(),
            config.durable_objects.disk_degraded_free_bytes,
        ),
        (
            "scheduler.max_in_flight".to_owned(),
            u64::from(config.scheduler.max_in_flight),
        ),
        (
            "scheduler.pools.alarm.max_in_flight".to_owned(),
            u64::from(alarm.max_in_flight),
        ),
        (
            "scheduler.pools.alarm.claim_batch".to_owned(),
            u64::from(alarm.claim_batch),
        ),
        (
            "scheduler.pools.alarm.weight".to_owned(),
            u64::from(alarm.weight),
        ),
        (
            "scheduler.pools.queue.max_in_flight".to_owned(),
            u64::from(queue.max_in_flight),
        ),
        (
            "scheduler.pools.queue.claim_batch".to_owned(),
            u64::from(queue.claim_batch),
        ),
        (
            "scheduler.pools.queue.weight".to_owned(),
            u64::from(queue.weight),
        ),
        (
            "scheduler.pools.cron.max_in_flight".to_owned(),
            u64::from(cron.max_in_flight),
        ),
        (
            "scheduler.pools.cron.claim_batch".to_owned(),
            u64::from(cron.claim_batch),
        ),
        (
            "scheduler.pools.cron.weight".to_owned(),
            u64::from(cron.weight),
        ),
        (
            "scheduler.cron_misfire_grace_ms".to_owned(),
            config.scheduler.cron_misfire_grace_ms,
        ),
        (
            "scheduler.cron_max_retries".to_owned(),
            u64::from(config.scheduler.cron_max_retries),
        ),
        (
            "scheduler.cron_history_limit".to_owned(),
            u64::from(config.scheduler.cron_history_limit),
        ),
    ])
}

fn queue_and_cache_limits(config: &PlatformConfig) -> BTreeMap<String, u64> {
    BTreeMap::from([
        (
            "queues.max_message_bytes".to_owned(),
            QUEUE_MAX_MESSAGE_BYTES,
        ),
        (
            "queues.max_batch_messages".to_owned(),
            u64::from(QUEUE_MAX_BATCH_MESSAGES),
        ),
        ("queues.max_batch_bytes".to_owned(), QUEUE_MAX_BATCH_BYTES),
        (
            "queues.max_delay_seconds".to_owned(),
            u64::from(QUEUE_MAX_DELAY_SECONDS),
        ),
        (
            "queues.default_max_backlog_bytes".to_owned(),
            config.queues.default_max_backlog_bytes,
        ),
        (
            "queues.max_in_flight_requests".to_owned(),
            u64::from(config.queues.max_in_flight_requests),
        ),
        (
            "queues.max_in_flight_requests_per_binding".to_owned(),
            u64::from(config.queues.max_in_flight_requests_per_binding),
        ),
        (
            "queues.max_consumer_concurrency".to_owned(),
            u64::from(config.queues.max_consumer_concurrency),
        ),
        (
            "hardening.max_workers".to_owned(),
            u64::from(config.hardening.max_workers),
        ),
        (
            "hardening.max_routes".to_owned(),
            u64::from(config.hardening.max_routes),
        ),
        (
            "hardening.max_versions_per_worker".to_owned(),
            u64::from(config.hardening.max_versions_per_worker),
        ),
        (
            "hardening.max_resources_per_kind".to_owned(),
            u64::from(config.hardening.max_resources_per_kind),
        ),
        (
            "hardening.max_snapshot_total_bytes".to_owned(),
            config.hardening.max_snapshot_total_bytes,
        ),
        (
            "response_cache.max_object_bytes".to_owned(),
            config.response_cache.max_object_bytes,
        ),
        (
            "response_cache.max_bytes_per_worker".to_owned(),
            config.response_cache.max_bytes_per_worker,
        ),
        (
            "response_cache.max_header_bytes".to_owned(),
            u64::from(config.response_cache.max_header_bytes),
        ),
        (
            "response_cache.max_variants_per_key".to_owned(),
            u64::from(config.response_cache.max_variants_per_key),
        ),
        (
            "response_cache.max_tags_per_entry".to_owned(),
            u64::from(config.response_cache.max_tags_per_entry),
        ),
        (
            "response_cache.max_cache_name_bytes".to_owned(),
            u64::from(config.response_cache.max_cache_name_bytes),
        ),
        (
            "response_cache.max_url_bytes".to_owned(),
            u64::from(config.response_cache.max_url_bytes),
        ),
        (
            "response_cache.max_connections".to_owned(),
            u64::from(config.response_cache.max_connections),
        ),
        (
            "response_cache.busy_timeout_ms".to_owned(),
            config.response_cache.busy_timeout_ms,
        ),
        (
            "response_cache.request_timeout_ms".to_owned(),
            config.response_cache.request_timeout_ms,
        ),
        (
            "response_cache.refresh_lease_ms".to_owned(),
            config.response_cache.refresh_lease_ms,
        ),
        (
            "response_cache.max_ttl_seconds".to_owned(),
            config.response_cache.max_ttl_seconds,
        ),
        (
            "response_cache.fail_open".to_owned(),
            u64::from(config.response_cache.fail_open),
        ),
    ])
}

fn media_limits(config: &PlatformConfig) -> BTreeMap<String, u64> {
    BTreeMap::from([
        (
            "images.max_input_bytes".to_owned(),
            config.images.max_input_bytes,
        ),
        (
            "images.max_output_bytes".to_owned(),
            config.images.max_output_bytes,
        ),
        ("images.max_pixels".to_owned(), config.images.max_pixels),
        (
            "images.max_dimension".to_owned(),
            u64::from(config.images.max_dimension),
        ),
        (
            "images.max_operations".to_owned(),
            u64::from(config.images.max_operations),
        ),
        (
            "images.max_overlays".to_owned(),
            u64::from(config.images.max_overlays),
        ),
        (
            "images.max_frames".to_owned(),
            u64::from(config.images.max_frames),
        ),
        (
            "images.max_sessions".to_owned(),
            u64::from(config.images.max_sessions),
        ),
        (
            "images.max_temp_bytes".to_owned(),
            config.images.max_temp_bytes,
        ),
        (
            "images.session_ttl_ms".to_owned(),
            config.images.session_ttl_ms,
        ),
        (
            "images.max_concurrency".to_owned(),
            u64::from(config.images.max_concurrency),
        ),
        (
            "images.request_timeout_ms".to_owned(),
            config.images.request_timeout_ms,
        ),
        (
            "document_parser.max_input_bytes".to_owned(),
            config.document_parser.max_input_bytes,
        ),
        (
            "document_parser.max_batch_bytes".to_owned(),
            config.document_parser.max_batch_bytes,
        ),
        (
            "document_parser.max_batch_files".to_owned(),
            u64::from(config.document_parser.max_batch_files),
        ),
        (
            "document_parser.max_output_bytes".to_owned(),
            config.document_parser.max_output_bytes,
        ),
        (
            "document_parser.max_concurrency".to_owned(),
            u64::from(config.document_parser.max_concurrency),
        ),
        (
            "document_parser.max_concurrency_per_version".to_owned(),
            u64::from(config.document_parser.max_concurrency_per_version),
        ),
        (
            "document_parser.request_timeout_ms".to_owned(),
            config.document_parser.request_timeout_ms,
        ),
        (
            "document_parser.max_address_space_bytes".to_owned(),
            config.document_parser.max_address_space_bytes,
        ),
        (
            "document_parser.max_cpu_seconds".to_owned(),
            config.document_parser.max_cpu_seconds,
        ),
        (
            "document_parser.max_stderr_bytes".to_owned(),
            config.document_parser.max_stderr_bytes,
        ),
        (
            "hardening.snapshot_stale_after_ms".to_owned(),
            config.hardening.snapshot_stale_after_ms,
        ),
    ])
}
fn capability_invalid() -> PlatformError {
    PlatformError::new(
        ErrorCode::ConfigInvalid,
        "platform capability registry is invalid",
    )
}

#[cfg(test)]
#[path = "capabilities_tests.rs"]
mod tests;
