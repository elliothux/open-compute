//! Workers Logs ingestion, persistence, and process-local realtime tail authority.

use crate::metrics::MetricsRegistry;
use crate::observability_filter::{Combination, FilterNode};
use base64::Engine as _;
use hmac::{Hmac, Mac as _};
use open_compute_core::config::ObservabilityConfig;
use open_compute_core::{InstanceId, PlatformError, SecretString, VersionId, WorkerId};
use open_compute_storage::PlatformStorage;
use open_compute_storage::observability::{
    NewObservabilityInvocation, ObservabilityEventCursor, ObservabilityStore,
};
use open_compute_storage::worker_repository::{
    WorkerObservabilitySettings, WorkerRecord, WorkerRepository,
};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, interval, timeout_at};

#[path = "observability_session.rs"]
mod session;

#[path = "observability_model.rs"]
mod model;

pub(crate) use model::workers_logs_dataset;
use model::{
    canonical_invocation, constant_time_equal, enqueue_overload, format_timestamp, invalid,
    live_event, loader_identity, matches_tail, not_found, now_ms, sampled, stale, ticket_claim,
    unavailable, validate_filters,
};

const MAX_INGEST_BYTES: usize = 256 * 1024;
const MAX_BATCH_ITEMS: usize = 128;
const MAX_FILTERS: usize = 8;
const MAX_FILTER_VALUES: usize = 16;
const MAX_FILTER_TEXT: usize = 512;
const MAX_DROP_STREAK: u32 = 64;
const LIVE_TAIL_ELIGIBILITY_MS: u64 = 45_000;
const DATASET: &str = "cloudflare-workers";

type HmacSha256 = Hmac<Sha256>;

/// A validated fixed-Wrangler Script Tail filter.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TailFilter {
    /// Stable per-session invocation sampling.
    Sampling(f64),
    /// Workerd outcome allowlist.
    Outcome(Vec<String>),
    /// HTTP method allowlist.
    Method(Vec<String>),
    /// Redacted request-header substring match.
    Header { key: String, query: String },
    /// Trusted ingress client addresses.
    ClientIp(Vec<IpAddr>),
    /// Console message substring.
    Query(String),
    /// Exact immutable Cloudflare Version identity.
    ScriptVersion(VersionId),
}

/// Script Tail object returned by the official REST endpoints.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct TailView {
    /// Opaque process-local session identity.
    pub id: String,
    /// RFC 3339 expiry.
    pub expires_at: String,
    /// Signed opaque WebSocket URL.
    pub url: String,
}

/// One byte-accounted frame delivered to a connected Script Tail.
pub(crate) struct TailFrame {
    pub(crate) text: String,
    pub(crate) bytes: usize,
    queued_bytes: Arc<AtomicUsize>,
}

impl Drop for TailFrame {
    fn drop(&mut self) {
        self.queued_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Result of authenticating and attaching one WebSocket connection.
pub(crate) struct TailConnection {
    pub(crate) receiver: mpsc::Receiver<TailFrame>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CursorClaims {
    schema_version: u8,
    instance_id: String,
    query_id: String,
    from_ms: i64,
    to_ms: i64,
    timestamp_ms: i64,
    event_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectorEnvelope {
    schema_version: u8,
    collector_event_id: String,
    identity: CollectorIdentity,
    items: Vec<Value>,
    #[serde(default)]
    batch_truncated: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectorIdentity {
    schema_version: u8,
    instance_id: String,
    worker_id: String,
    script_name: String,
    version_id: String,
    deployment_id: Option<String>,
    route_generation: u64,
    observability_generation: u64,
    enabled: bool,
    logs_enabled: bool,
    head_sampling_rate: f64,
    invocation_logs: bool,
    persist: bool,
}

#[derive(Clone)]
struct EffectiveIdentity {
    instance_id: InstanceId,
    worker: WorkerRecord,
    version_id: VersionId,
    deployment_id: Option<String>,
    settings: WorkerObservabilitySettings,
    secret_values: Arc<Vec<SecretString>>,
}

struct TailSession {
    id: String,
    instance_id: InstanceId,
    worker_id: WorkerId,
    expires_at_ms: i64,
    ticket: String,
    protocol: TailProtocol,
    connected: bool,
    sender: Option<mpsc::Sender<TailFrame>>,
    queued_bytes: Arc<AtomicUsize>,
    overloaded: bool,
    drop_streak: u32,
}

enum TailProtocol {
    Script(Vec<TailFilter>),
    Live {
        combination: Combination,
        filters: Vec<FilterNode>,
    },
}

/// WebSocket location returned by Telemetry Live Tail prepare.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LiveTailView {
    /// Opaque signed WebSocket location.
    pub(crate) ws_url: String,
}

/// One process owns all Workers Logs and Script Tail state.
pub(crate) struct ObservabilityService {
    storage: Arc<PlatformStorage>,
    store: Option<Arc<ObservabilityStore>>,
    config: ObservabilityConfig,
    signing_key: [u8; 32],
    sessions: Mutex<HashMap<String, TailSession>>,
    persistence: mpsc::Sender<NewObservabilityInvocation>,
    metrics: Arc<MetricsRegistry>,
}

impl std::fmt::Debug for ObservabilityService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObservabilityService")
            .field("store_available", &self.store.is_some())
            .field("session_count", &self.session_count())
            .finish_non_exhaustive()
    }
}

impl ObservabilityService {
    /// Construct the bounded ingest queue and its single SQLite writer.
    #[must_use]
    pub(crate) fn new(
        storage: Arc<PlatformStorage>,
        store: Option<Arc<ObservabilityStore>>,
        config: ObservabilityConfig,
        metrics: Arc<MetricsRegistry>,
    ) -> Arc<Self> {
        let capacity = usize::try_from(config.ingest_queue_events)
            .unwrap_or(1)
            .max(1);
        let (persistence, receiver) = mpsc::channel(capacity);
        let mut signing_key = [0_u8; 32];
        rand::rng().fill_bytes(&mut signing_key);
        let service = Arc::new(Self {
            storage,
            store,
            config,
            signing_key,
            sessions: Mutex::new(HashMap::new()),
            persistence,
            metrics,
        });
        service.spawn_writer(receiver);
        service
    }

    fn spawn_writer(self: &Arc<Self>, mut receiver: mpsc::Receiver<NewObservabilityInvocation>) {
        // Hold weak handles so the background writer never outlives the service
        // or pins SQLite files open after shutdown/drop (critical on Windows).
        let store = self.store.as_ref().map(Arc::downgrade);
        let storage = Arc::downgrade(&self.storage);
        let metrics = self.metrics.clone();
        let batch_limit = usize::try_from(self.config.ingest_batch_events)
            .unwrap_or(1)
            .max(1);
        let flush_delay = Duration::from_millis(self.config.ingest_flush_ms);
        let maintenance_period =
            Duration::from_millis(self.config.retention_ms.clamp(1_000, 60_000));
        tokio::spawn(async move {
            let mut maintenance = interval(maintenance_period);
            maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            maintenance.tick().await;
            loop {
                let first = tokio::select! {
                    value = receiver.recv() => value,
                    _ = maintenance.tick() => {
                        let Some(weak_store) = store.as_ref() else { continue; };
                        let Some(store) = weak_store.upgrade() else { break; };
                        let now = now_ms();
                        let maintenance_store = store.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            maintenance_store.prune(now, 100_000)
                        }).await;
                        if matches!(result, Ok(Err(_)) | Err(_)) {
                            tracing::warn!("Workers Logs retention maintenance failed");
                        }
                        if let (Ok(bytes), Ok(oldest)) =
                            (store.accounted_bytes(), store.oldest_event_ms())
                        {
                            let age_ms = oldest.map_or(0, |value| now.saturating_sub(value));
                            metrics.set_observability_storage(
                                bytes,
                                Duration::from_millis(u64::try_from(age_ms).unwrap_or(0)),
                            );
                        }
                        continue;
                    }
                };
                let Some(first) = first else {
                    break;
                };
                let Some(weak_store) = store.as_ref() else {
                    continue;
                };
                let Some(store) = weak_store.upgrade() else {
                    break;
                };
                let mut batch = Vec::with_capacity(batch_limit);
                batch.push(first);
                let deadline = Instant::now() + flush_delay;
                while batch.len() < batch_limit {
                    match timeout_at(deadline, receiver.recv()).await {
                        Ok(Some(invocation)) => batch.push(invocation),
                        Ok(None) | Err(_) => break,
                    }
                }
                let Some(write_storage) = storage.upgrade() else {
                    break;
                };
                let write_store = store.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let encoded_bytes =
                        batch.iter().try_fold(0_u64, |total, invocation| {
                            let encoded = serde_json::to_vec(invocation).map_err(|_| invalid())?;
                            Ok::<_, PlatformError>(total.saturating_add(
                                u64::try_from(encoded.len()).map_err(|_| invalid())?,
                            ))
                        })?;
                    let reserved_bytes = encoded_bytes
                        .saturating_mul(2)
                        .saturating_add(64 * 1024)
                        .max(1);
                    let _reservation = write_storage.reserve_mutation(reserved_bytes)?;
                    write_store.insert_batch(&batch)
                })
                .await;
                metrics.set_observability_ingest_queue_depth(
                    receiver.max_capacity().saturating_sub(receiver.capacity()),
                );
                if matches!(&result, Ok(Ok(_)))
                    && let (Ok(bytes), Ok(oldest)) =
                        (store.accounted_bytes(), store.oldest_event_ms())
                {
                    let now = now_ms();
                    let age_ms = oldest.map_or(0, |value| now.saturating_sub(value));
                    metrics.set_observability_storage(
                        bytes,
                        Duration::from_millis(u64::try_from(age_ms).unwrap_or(0)),
                    );
                }
                if let Ok(Err(error)) = result {
                    tracing::warn!(
                        code = error.code().as_str(),
                        "Workers Logs persistence dropped an invocation batch"
                    );
                } else if result.is_err() {
                    tracing::warn!("Workers Logs persistence task failed");
                }
            }
        });
    }

    /// Whether the independent Workers Logs database passed startup validation.
    #[must_use]
    pub(crate) fn store(&self) -> Option<&Arc<ObservabilityStore>> {
        self.store.as_ref()
    }

    /// Borrow the immutable installation-local observability limits.
    #[must_use]
    pub(crate) const fn config(&self) -> &ObservabilityConfig {
        &self.config
    }

    /// Record a collector request after generation authentication.
    pub(crate) fn observe_ingest_result(&self, success: bool) {
        self.metrics.observe_observability_ingest(success);
    }

    /// Record one public Telemetry query without tenant-valued labels.
    pub(crate) fn observe_query(&self, invocations: bool, success: bool, duration: Duration) {
        self.metrics
            .observe_observability_query(invocations, success, duration);
    }

    /// Sign an event pagination boundary to its instance, query, and timeframe.
    pub(crate) fn encode_cursor(
        &self,
        instance_id: InstanceId,
        query_id: &str,
        from_ms: i64,
        to_ms: i64,
        cursor: &ObservabilityEventCursor,
    ) -> Result<String, PlatformError> {
        let claims = CursorClaims {
            schema_version: 1,
            instance_id: instance_id.to_string(),
            query_id: query_id.to_owned(),
            from_ms,
            to_ms,
            timestamp_ms: cursor.timestamp_ms,
            event_id: cursor.event_id.clone(),
        };
        let payload = serde_json::to_vec(&claims).map_err(|_| invalid())?;
        let mut mac = HmacSha256::new_from_slice(&self.signing_key).map_err(|_| unavailable())?;
        mac.update(&payload);
        let signature = mac.finalize().into_bytes();
        Ok(format!(
            "{}.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature)
        ))
    }

    /// Verify and decode one event pagination boundary.
    pub(crate) fn decode_cursor(
        &self,
        encoded: &str,
        instance_id: InstanceId,
        query_id: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<ObservabilityEventCursor, PlatformError> {
        let (payload, signature) = encoded.split_once('.').ok_or_else(invalid)?;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| invalid())?;
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| invalid())?;
        let mut mac = HmacSha256::new_from_slice(&self.signing_key).map_err(|_| unavailable())?;
        mac.update(&payload);
        mac.verify_slice(&signature).map_err(|_| invalid())?;
        let claims: CursorClaims = serde_json::from_slice(&payload).map_err(|_| invalid())?;
        if claims.schema_version != 1
            || claims.instance_id != instance_id.to_string()
            || claims.query_id != query_id
            || claims.from_ms != from_ms
            || claims.to_ms != to_ms
            || claims.event_id.is_empty()
        {
            return Err(invalid());
        }
        Ok(ObservabilityEventCursor {
            timestamp_ms: claims.timestamp_ms,
            event_id: claims.event_id,
        })
    }

    /// Current process-local Script Tail count after expiry collection.
    pub(crate) fn session_count(&self) -> usize {
        let now = now_ms();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, session| session.expires_at_ms > now);
        let count = sessions.len();
        drop(sessions);
        self.metrics.set_observability_tail_sessions(count);
        count
    }

    /// Return closed-client and overload drop counters without tenant labels.
    pub(crate) fn tail_drop_counts(&self) -> [u64; 2] {
        self.metrics.observability_tail_dropped()
    }

    /// Validate, canonicalize, fan out, and enqueue one collector envelope.
    pub(crate) fn ingest(&self, bytes: &[u8]) -> Result<(), PlatformError> {
        if bytes.is_empty() || bytes.len() > MAX_INGEST_BYTES {
            return Err(invalid());
        }
        let envelope: CollectorEnvelope = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if envelope.schema_version != 1
            || envelope.collector_event_id.is_empty()
            || envelope.collector_event_id.len() > 128
            || envelope.items.is_empty()
            || envelope.items.len() > MAX_BATCH_ITEMS
        {
            return Err(invalid());
        }
        let collector = self.authorize_collector(&envelope.identity)?;
        let received_at_ms = now_ms();
        if envelope.batch_truncated {
            self.metrics.inc_observability_truncated(false);
        }
        let mut accepted = 0_usize;
        for (index, item) in envelope.items.into_iter().enumerate() {
            let Ok(identity) = self.identity_for_item(&collector, &item) else {
                self.metrics.observe_observability_event(0, false);
                continue;
            };
            let Ok(invocation) = canonical_invocation(
                &envelope.collector_event_id,
                index,
                item,
                &identity,
                received_at_ms,
                envelope.batch_truncated,
                self.config.max_invocation_log_bytes,
            ) else {
                self.metrics.observe_observability_event(0, false);
                continue;
            };
            accepted = accepted.saturating_add(1);
            if invocation.truncated {
                self.metrics.inc_observability_truncated(true);
            }
            for event in &invocation.events {
                let kind = if event.metadata_type == "cf-worker-event" {
                    0
                } else if event.level.as_deref() == Some("error") {
                    2
                } else {
                    1
                };
                self.metrics.observe_observability_event(kind, true);
            }
            self.fan_out(&identity, &invocation);
            if identity.settings.enabled
                && identity.settings.logs_enabled
                && identity.settings.persist
                && !invocation.events.is_empty()
                && sampled(
                    &invocation.invocation_id,
                    &format!("persistence/{}", identity.settings.generation),
                    identity.settings.effective_head_sampling_rate(),
                )
            {
                if self.persistence.try_send(invocation).is_err() {
                    self.metrics.observe_observability_event(0, false);
                }
                self.metrics.set_observability_ingest_queue_depth(
                    self.persistence
                        .max_capacity()
                        .saturating_sub(self.persistence.capacity()),
                );
            }
        }
        if accepted == 0 {
            Err(invalid())
        } else {
            Ok(())
        }
    }

    fn authorize_collector(
        &self,
        identity: &CollectorIdentity,
    ) -> Result<EffectiveIdentity, PlatformError> {
        if identity.schema_version != 1
            || identity.script_name.is_empty()
            || identity.script_name.len() > 63
            || !identity.head_sampling_rate.is_finite()
            || !(0.0..=1.0).contains(&identity.head_sampling_rate)
        {
            return Err(invalid());
        }
        let instance_id = identity
            .instance_id
            .parse::<InstanceId>()
            .map_err(|_| invalid())?;
        let worker_id = identity
            .worker_id
            .parse::<WorkerId>()
            .map_err(|_| invalid())?;
        let version_id = identity
            .version_id
            .parse::<VersionId>()
            .map_err(|_| invalid())?;
        let repo = WorkerRepository::new(self.storage.db());
        let worker = repo.get_worker(instance_id, worker_id)?;
        let version = repo.get_worker_version(instance_id, worker_id, version_id)?;
        let settings = repo.get_observability_settings(instance_id, worker_id)?;
        if worker.deleted_at_ms.is_some()
            || version.deleted_at_ms.is_some()
            || worker.name != identity.script_name
            || worker.route_generation != identity.route_generation
            || settings.generation != identity.observability_generation
            || settings.enabled != identity.enabled
            || settings.logs_enabled != identity.logs_enabled
            || settings.invocation_logs != identity.invocation_logs
            || settings.persist != identity.persist
            || (settings.effective_head_sampling_rate() - identity.head_sampling_rate).abs()
                > f64::EPSILON
            || (if worker.active_version_id == Some(version_id) {
                worker.active_deployment_id.map(|value| value.to_string())
            } else {
                None
            }) != identity.deployment_id
        {
            return Err(stale());
        }
        Ok(EffectiveIdentity {
            instance_id,
            worker,
            version_id,
            deployment_id: identity.deployment_id.clone(),
            settings,
            secret_values: self.secret_values(repo, instance_id, worker_id, version_id)?,
        })
    }

    fn identity_for_item(
        &self,
        collector: &EffectiveIdentity,
        item: &Value,
    ) -> Result<EffectiveIdentity, PlatformError> {
        let runtime_name = match item.get("scriptName") {
            None | Some(Value::Null) => return Ok(collector.clone()),
            Some(Value::String(value)) => value,
            Some(_) => return Err(stale()),
        };
        if runtime_name == collector.worker.name.as_str() {
            return Ok(collector.clone());
        }
        let Some((instance_id, worker_id, version_id)) = loader_identity(runtime_name) else {
            return Err(stale());
        };
        if instance_id == collector.instance_id
            && worker_id == collector.worker.id
            && version_id == collector.version_id
        {
            return Ok(collector.clone());
        }
        Err(stale())
    }

    fn secret_values(
        &self,
        repo: WorkerRepository<'_>,
        instance_id: InstanceId,
        worker_id: WorkerId,
        version_id: VersionId,
    ) -> Result<Arc<Vec<SecretString>>, PlatformError> {
        let snapshot = repo.version_snapshot(instance_id, worker_id, version_id, false)?;
        let mut values = Vec::with_capacity(snapshot.secrets.len());
        for secret in snapshot.secrets.values() {
            let plaintext = self.storage.crypto().decrypt(
                &secret.envelope,
                instance_id,
                worker_id,
                version_id,
                &secret.name,
                &secret.revision_id,
            )?;
            let value = std::str::from_utf8(plaintext.expose()).map_err(|_| stale())?;
            if !value.is_empty() {
                values.push(SecretString::new(value));
            }
        }
        Ok(Arc::new(values))
    }

    /// Scrub, fan out to Live/Script Tail, and enqueue persisted container stdout/stderr logs.
    pub(crate) fn ingest_container_logs(
        &self,
        metadata: &ContainerLogBatchMetadata<'_>,
        entries: &[ContainerLogInput],
        redactor: &open_compute_core::Redactor,
    ) -> Result<usize, PlatformError> {
        use open_compute_storage::observability::{NewObservabilityEvent, ObservabilityField};
        use serde_json::{Map, json};
        use sha2::Digest as _;
        use std::collections::BTreeMap;

        if entries.is_empty()
            || metadata.application_name.is_empty()
            || metadata.application_name.len() > 256
            || metadata.container_instance_id.is_empty()
            || metadata.container_instance_id.len() > 256
            || metadata.batch_id.is_empty()
            || metadata.batch_id.len() > 128
        {
            return Err(invalid());
        }
        let repo = WorkerRepository::new(self.storage.db());
        let worker = repo.get_worker(metadata.instance_id, metadata.worker_id)?;
        let version = repo.get_worker_version(
            metadata.instance_id,
            metadata.worker_id,
            metadata.version_id,
        )?;
        let settings = repo.get_observability_settings(metadata.instance_id, metadata.worker_id)?;
        if worker.deleted_at_ms.is_some() || version.deleted_at_ms.is_some() {
            return Err(stale());
        }
        let secret_values = self.secret_values(
            repo,
            metadata.instance_id,
            metadata.worker_id,
            metadata.version_id,
        )?;
        let mut effective_redactor = redactor.clone();
        for secret in secret_values.iter() {
            crate::config_load::register_secret_with_lines(
                &mut effective_redactor,
                secret.expose(),
            );
        }
        if let Some(active_version_id) = worker.active_version_id
            && active_version_id != metadata.version_id
            && let Ok(active_secrets) = self.secret_values(
                repo,
                metadata.instance_id,
                metadata.worker_id,
                active_version_id,
            )
        {
            for secret in active_secrets.iter() {
                crate::config_load::register_secret_with_lines(
                    &mut effective_redactor,
                    secret.expose(),
                );
            }
        }
        let deployment_id = if worker.active_version_id == Some(metadata.version_id) {
            worker.active_deployment_id.map(|value| value.to_string())
        } else {
            None
        };
        let identity = EffectiveIdentity {
            instance_id: metadata.instance_id,
            worker,
            version_id: metadata.version_id,
            deployment_id,
            settings,
            secret_values,
        };
        let received_at_ms = now_ms();
        let min_ts = received_at_ms.saturating_sub(30 * 24 * 60 * 60 * 1_000);
        let max_ts = received_at_ms.saturating_add(24 * 60 * 60 * 1_000);
        let mut total_ingested = 0_usize;

        for (chunk_idx, chunk) in entries.chunks(MAX_BATCH_ITEMS).enumerate() {
            let mut hasher = Sha256::new();
            for part in [
                "container-log-v1",
                metadata.batch_id,
                &chunk_idx.to_string(),
                &identity.worker.id.to_string(),
                &identity.version_id.to_string(),
                &metadata.application_id.to_string(),
                metadata.container_instance_id,
            ] {
                hasher.update(part.as_bytes());
                hasher.update([0]);
            }
            let invocation_id = hex::encode(hasher.finalize());
            let mut truncated = false;
            let mut trace_logs = Vec::with_capacity(chunk.len());
            let mut events = Vec::with_capacity(chunk.len());
            let mut first_timestamp_ms = None;

            for (sequence, entry) in chunk.iter().enumerate() {
                let ts = entry
                    .timestamp_ms
                    .filter(|value| *value >= min_ts && *value <= max_ts)
                    .unwrap_or(received_at_ms);
                if first_timestamp_ms.is_none() {
                    first_timestamp_ms = Some(ts);
                }
                let scrubbed =
                    effective_redactor.redact_conservative(&entry.message, entry.truncated);
                let level = if entry.stream == "stderr" {
                    "error"
                } else {
                    "log"
                };
                truncated |= entry.truncated;
                trace_logs.push(json!({
                    "level": level,
                    "message": [scrubbed],
                    "timestamp": ts,
                    "stream": entry.stream,
                }));
                let seq_u32 = u32::try_from(sequence).map_err(|_| invalid())?;
                let event_id = format!("{invocation_id}:{seq_u32}");
                let source = json!({
                    "message": scrubbed,
                    "stream": entry.stream,
                    "container": {
                        "applicationId": metadata.application_id.to_string(),
                        "applicationName": metadata.application_name,
                        "instanceId": metadata.container_instance_id,
                    }
                });
                let mut event_meta = Map::new();
                event_meta.insert("id".to_owned(), Value::String(event_id.clone()));
                event_meta.insert("type".to_owned(), Value::String("cf-worker-log".to_owned()));
                event_meta.insert(
                    "cloudService".to_owned(),
                    Value::String("containers".to_owned()),
                );
                event_meta.insert(
                    "service".to_owned(),
                    Value::String(identity.worker.name.clone()),
                );
                event_meta.insert("requestId".to_owned(), Value::String(invocation_id.clone()));
                event_meta.insert("origin".to_owned(), Value::String("container".to_owned()));
                event_meta.insert("outcome".to_owned(), Value::String("ok".to_owned()));
                event_meta.insert("cpuTimeMs".to_owned(), json!(0.0));
                event_meta.insert("wallTimeMs".to_owned(), json!(0.0));
                event_meta.insert("level".to_owned(), Value::String(level.to_owned()));
                event_meta.insert("message".to_owned(), Value::String(scrubbed.clone()));
                event_meta.insert("stream".to_owned(), Value::String(entry.stream.to_owned()));
                event_meta.insert(
                    "containerApplicationId".to_owned(),
                    Value::String(metadata.application_id.to_string()),
                );
                event_meta.insert(
                    "containerApplicationName".to_owned(),
                    Value::String(metadata.application_name.to_owned()),
                );
                event_meta.insert(
                    "containerInstanceId".to_owned(),
                    Value::String(metadata.container_instance_id.to_owned()),
                );
                let metadata_value = Value::Object(event_meta);

                let mut fields = BTreeMap::new();
                flatten_container_scalars("$metadata", &metadata_value, &mut fields, 0);
                fields.insert(
                    "$workers.scriptName".to_owned(),
                    Value::String(identity.worker.name.clone()),
                );
                fields.insert(
                    "$workers.scriptVersion.id".to_owned(),
                    Value::String(identity.version_id.to_string()),
                );
                fields.insert(
                    "$workers.eventType".to_owned(),
                    Value::String("container".to_owned()),
                );
                flatten_container_scalars("source", &source, &mut fields, 0);

                events.push(NewObservabilityEvent {
                    event_id,
                    sequence: seq_u32,
                    timestamp_ms: ts,
                    metadata_type: "cf-worker-log".to_owned(),
                    level: Some(level.to_owned()),
                    source,
                    metadata: metadata_value,
                    fields: fields
                        .into_iter()
                        .take(256)
                        .map(|(key, value)| ObservabilityField { key, value })
                        .collect(),
                });
            }

            let event_timestamp_ms = first_timestamp_ms.unwrap_or(received_at_ms);
            let trace_item = json!({
                "outcome": "ok",
                "scriptName": identity.worker.name,
                "scriptVersion": { "id": identity.version_id.to_string() },
                "eventTimestamp": event_timestamp_ms,
                "event": {
                    "type": "container",
                    "container": {
                        "applicationId": metadata.application_id.to_string(),
                        "applicationName": metadata.application_name,
                        "instanceId": metadata.container_instance_id,
                    }
                },
                "logs": trace_logs,
                "exceptions": [],
                "truncated": truncated,
            });
            let invocation = NewObservabilityInvocation {
                invocation_id,
                instance_id: identity.instance_id,
                script_name: identity.worker.name.clone(),
                version_id: identity.version_id.to_string(),
                deployment_id: identity.deployment_id.clone(),
                event_timestamp_ms,
                received_at_ms,
                event_type: "container".to_owned(),
                outcome: "ok".to_owned(),
                cpu_time_ms: 0.0,
                wall_time_ms: 0.0,
                truncated,
                event: trace_item,
                events,
            };
            if invocation.truncated {
                self.metrics.inc_observability_truncated(true);
            }
            for event in &invocation.events {
                let kind = if event.level.as_deref() == Some("error") {
                    2
                } else {
                    1
                };
                self.metrics.observe_observability_event(kind, true);
            }
            self.fan_out(&identity, &invocation);
            if self.store.is_some() && !invocation.events.is_empty() {
                if self.persistence.try_send(invocation).is_err() {
                    self.metrics.observe_observability_event(0, false);
                }
                self.metrics.set_observability_ingest_queue_depth(
                    self.persistence
                        .max_capacity()
                        .saturating_sub(self.persistence.capacity()),
                );
            }
            total_ingested = total_ingested.saturating_add(chunk.len());
        }
        Ok(total_ingested)
    }
}

/// Metadata identifying the container application and owning Worker for one log batch.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContainerLogBatchMetadata<'a> {
    pub(crate) instance_id: InstanceId,
    pub(crate) worker_id: WorkerId,
    pub(crate) version_id: VersionId,
    pub(crate) application_id: open_compute_core::ResourceId,
    pub(crate) application_name: &'a str,
    pub(crate) container_instance_id: &'a str,
    pub(crate) batch_id: &'a str,
}

/// One demultiplexed container main-process stdout/stderr line awaiting redaction and ingestion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContainerLogInput {
    pub(crate) stream: &'static str,
    pub(crate) timestamp_ms: Option<i64>,
    pub(crate) message: String,
    pub(crate) truncated: bool,
}

fn flatten_container_scalars(
    prefix: &str,
    value: &Value,
    output: &mut std::collections::BTreeMap<String, Value>,
    depth: u8,
) {
    if output.len() >= 256 || depth >= 32 {
        return;
    }
    match value {
        Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            if !prefix.is_empty() && prefix.len() <= 512 {
                output
                    .entry(prefix.to_owned())
                    .or_insert_with(|| value.clone());
            }
        }
        Value::Null | Value::Array(_) => {}
        Value::Object(object) => {
            for (key, value) in object {
                if output.len() >= 256 {
                    break;
                }
                let next = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_container_scalars(&next, value, output, depth + 1);
            }
        }
    }
}
