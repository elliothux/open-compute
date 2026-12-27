//! Bounded application container stdout/stderr log collection into Workers Observability.

use super::*;
use crate::container_broker::{BrokerContainerLogEntry, BrokerLogStream, BrokerLogsQuery};
use crate::observability::{ContainerLogBatchMetadata, ContainerLogInput};
use open_compute_storage::{containers::ContainerLease, durable_objects::DurableObjectRepository};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct LogTimestamp {
    ms: i64,
    sub_ms_ns: u32,
}

impl LogTimestamp {
    fn from_entry(entry: &BrokerContainerLogEntry) -> Option<Self> {
        Some(Self {
            ms: entry.timestamp_ms?,
            sub_ms_ns: entry.timestamp_sub_ms_ns.unwrap_or(0),
        })
    }

    fn since_parts(self) -> (i64, u32) {
        let total_ns = i128::from(self.ms)
            .saturating_mul(1_000_000)
            .saturating_add(i128::from(self.sub_ms_ns))
            .max(0);
        let secs = i64::try_from(total_ns.div_euclid(1_000_000_000)).unwrap_or(i64::MAX);
        let ns = u32::try_from(total_ns.rem_euclid(1_000_000_000)).unwrap_or(0);
        (secs, ns)
    }

    fn advance_past(self) -> Self {
        let total_ns = i128::from(self.ms)
            .saturating_mul(1_000_000)
            .saturating_add(i128::from(self.sub_ms_ns))
            .saturating_add(1);
        let ms = i64::try_from(total_ns.div_euclid(1_000_000)).unwrap_or(self.ms);
        let sub_ms_ns = u32::try_from(total_ns.rem_euclid(1_000_000)).unwrap_or(0);
        Self { ms, sub_ms_ns }
    }
}

#[derive(Clone, Default)]
pub(super) struct LogCursor {
    last_timestamp: Option<LogTimestamp>,
    seen_at_last_timestamp: BTreeMap<(BrokerLogStream, [u8; 32]), usize>,
    untimestamped_seen: usize,
    batch_sequence: u64,
}

impl LogCursor {
    fn query(&self) -> BrokerLogsQuery {
        let (since, since_ns) = match self.last_timestamp.map(LogTimestamp::since_parts) {
            Some((secs, ns)) => (Some(secs), (ns > 0).then_some(ns)),
            None => (None, None),
        };
        BrokerLogsQuery {
            since,
            since_ns,
            tail: None,
            max_bytes: None,
            max_lines: None,
        }
    }

    fn advance_past_saturated_watermark(&mut self) {
        if let Some(ts) = self.last_timestamp {
            self.last_timestamp = Some(ts.advance_past());
            self.seen_at_last_timestamp.clear();
        }
    }

    fn filter_and_advance(
        &mut self,
        entries: Vec<BrokerContainerLogEntry>,
    ) -> Vec<ContainerLogInput> {
        let mut fresh = Vec::new();
        let mut remaining_seen = self.seen_at_last_timestamp.clone();
        let mut untimestamped_index = 0_usize;

        for entry in entries {
            let entry_ts = LogTimestamp::from_entry(&entry);
            match (self.last_timestamp, entry_ts) {
                (Some(watermark), Some(ts)) if ts < watermark => continue,
                (Some(watermark), Some(ts)) if ts == watermark => {
                    let digest = line_digest(&entry.message);
                    if let Some(count) = remaining_seen.get_mut(&(entry.stream, digest))
                        && *count > 0
                    {
                        *count -= 1;
                        continue;
                    }
                    *self
                        .seen_at_last_timestamp
                        .entry((entry.stream, digest))
                        .or_insert(0) += 1;
                }
                (_, Some(ts)) => {
                    self.last_timestamp = Some(ts);
                    self.seen_at_last_timestamp.clear();
                    let digest = line_digest(&entry.message);
                    self.seen_at_last_timestamp
                        .insert((entry.stream, digest), 1);
                }
                (_, None) => {
                    untimestamped_index += 1;
                    if untimestamped_index <= self.untimestamped_seen {
                        continue;
                    }
                    self.untimestamped_seen = untimestamped_index;
                }
            }
            fresh.push(ContainerLogInput {
                stream: entry.stream.as_str(),
                timestamp_ms: entry.timestamp_ms,
                message: entry.message,
                truncated: entry.truncated,
            });
        }
        if !fresh.is_empty() {
            self.batch_sequence = self.batch_sequence.saturating_add(1);
        }
        fresh
    }
}

fn line_digest(message: &str) -> [u8; 32] {
    Sha256::digest(message.as_bytes()).into()
}

fn build_lease_redactor(
    base: &open_compute_core::Redactor,
    environment_variables: &[String],
) -> open_compute_core::Redactor {
    let mut redactor = base.clone();
    for entry in environment_variables {
        if let Some((_, value)) = entry.split_once('=')
            && !value.is_empty()
        {
            crate::config_load::register_secret_with_lines(&mut redactor, value);
        }
    }
    redactor
}

impl ContainerService {
    /// Collect, scrub, and ingest stdout/stderr logs for one active or stopping lease.
    pub(crate) async fn collect_lease_logs(
        &self,
        lease: &ContainerLease,
    ) -> Result<usize, PlatformError> {
        let Some(observability) = self.observability.as_ref() else {
            return Ok(0);
        };
        let options = self.start_options(lease)?;
        if !options.observability_logs {
            return Ok(0);
        }
        let base_cursor = {
            let cursors = self.log_cursors.lock().await;
            cursors
                .get(&lease.opaque_engine_key)
                .cloned()
                .unwrap_or_default()
        };
        let mut query = base_cursor.query();
        let mut fetched = self
            .provider
            .container_logs(&lease.opaque_engine_key, &query)
            .await?;
        let mut next_cursor = base_cursor.clone();
        let mut fresh = next_cursor.filter_and_advance(fetched.entries);
        // If a busy timestamp filled the default window with already-seen rows, escalate
        // once to the broker ceiling and, if still stalled, advance past the saturated watermark.
        if fresh.is_empty() && fetched.truncated {
            query.max_lines = Some(crate::container_broker::MAX_LOG_LINES);
            query.max_bytes = Some(crate::container_broker::MAX_LOG_BYTES);
            fetched = self
                .provider
                .container_logs(&lease.opaque_engine_key, &query)
                .await?;
            next_cursor = base_cursor.clone();
            fresh = next_cursor.filter_and_advance(fetched.entries);
            if fresh.is_empty() && fetched.truncated {
                next_cursor.advance_past_saturated_watermark();
                self.log_cursors
                    .lock()
                    .await
                    .insert(lease.opaque_engine_key.clone(), next_cursor);
                return Ok(0);
            }
        }
        if fresh.is_empty() {
            return Ok(0);
        }
        let repo = ContainerAuthority::new(self.storage.db());
        let app = repo
            .applications(self.instance_id())?
            .into_iter()
            .find(|app| app.id == lease.application_id)
            .ok_or_else(unavailable)?;
        let target = repo.target(self.instance_id(), app.id, lease.target_generation)?;
        let namespace = DurableObjectRepository::new(&self.storage)
            .get_namespace(self.instance_id(), app.namespace_resource_id)?;
        let container_instance_id = lease.identity.object_id.to_string();
        let batch_id = format!("{}:{}", lease.opaque_engine_key, next_cursor.batch_sequence);
        let lease_redactor = build_lease_redactor(&self.redactor, &options.environment_variables);
        let ingested = observability.ingest_container_logs(
            &ContainerLogBatchMetadata {
                instance_id: self.instance_id(),
                worker_id: namespace.owner_worker_id,
                version_id: target.spec.worker_version_id,
                application_id: app.id,
                application_name: &app.name,
                container_instance_id: &container_instance_id,
                batch_id: &batch_id,
            },
            &fresh,
            &lease_redactor,
        )?;
        // Commit cursor advancement only after ingestion succeeded.
        self.log_cursors
            .lock()
            .await
            .insert(lease.opaque_engine_key.clone(), next_cursor);
        Ok(ingested)
    }

    /// Poll all active leases with `observability_logs == true` and prune stopped cursors.
    pub(crate) async fn collect_active_logs(&self) -> Result<usize, PlatformError> {
        if self.observability.is_none() {
            return Ok(0);
        }
        let repo = ContainerAuthority::new(self.storage.db());
        let mut active_keys = std::collections::HashSet::new();
        let mut total = 0_usize;
        for app in repo.applications(self.instance_id())? {
            for lease in repo.application_leases(self.instance_id(), app.id)? {
                if !matches!(
                    lease.state,
                    ContainerLeaseState::Starting | ContainerLeaseState::Running
                ) {
                    continue;
                }
                let Ok(options) = self.start_options(&lease) else {
                    continue;
                };
                if !options.observability_logs {
                    continue;
                }
                active_keys.insert(lease.opaque_engine_key.clone());
                if let Ok(count) = self.collect_lease_logs(&lease).await {
                    total = total.saturating_add(count);
                }
            }
        }
        self.log_cursors
            .lock()
            .await
            .retain(|key, _| active_keys.contains(key));
        Ok(total)
    }

    pub(super) async fn drop_log_cursor(&self, lease_key: &str) {
        self.log_cursors.lock().await.remove(lease_key);
    }
}
