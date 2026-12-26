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

    fn since_seconds(self) -> i64 {
        self.ms.div_euclid(1_000).max(0)
    }
}

#[derive(Default)]
pub(super) struct LogCursor {
    last_timestamp: Option<LogTimestamp>,
    seen_at_last_timestamp: BTreeMap<(BrokerLogStream, [u8; 32]), usize>,
    untimestamped_seen: usize,
    batch_sequence: u64,
}

impl LogCursor {
    fn query(&self) -> BrokerLogsQuery {
        BrokerLogsQuery {
            since: self.last_timestamp.map(LogTimestamp::since_seconds),
            tail: None,
            max_bytes: None,
            max_lines: None,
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
        let query = {
            let cursors = self.log_cursors.lock().await;
            cursors
                .get(&lease.opaque_engine_key)
                .map_or_else(BrokerLogsQuery::default, LogCursor::query)
        };
        let fetched = self
            .provider
            .container_logs(&lease.opaque_engine_key, &query)
            .await?;
        if fetched.entries.is_empty() {
            return Ok(0);
        }
        let (fresh, batch_sequence) = {
            let mut cursors = self.log_cursors.lock().await;
            let cursor = cursors.entry(lease.opaque_engine_key.clone()).or_default();
            let fresh = cursor.filter_and_advance(fetched.entries);
            (fresh, cursor.batch_sequence)
        };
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
        let batch_id = format!("{}:{}", lease.opaque_engine_key, batch_sequence);
        observability.ingest_container_logs(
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
            &self.redactor,
        )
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
