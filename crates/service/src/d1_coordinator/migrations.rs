//! Ordered D1 vendor schema migration ledger routed through `WorkerdTransport`.

use super::{D1Coordinator, ensure_d1_storage_headroom};
use crate::metrics::{D1Lifecycle, D1LifecycleGuard};
use crate::runtime_bridge::d1_admin_database_name;
use open_compute_core::{ErrorCode, InstanceId, PlatformError, ResourceId};
use open_compute_storage::d1::{D1Migration, D1MigrationRecord, D1Statement, D1Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const D1_MAX_MIGRATIONS: usize = 256;

impl D1Coordinator {
    /// List one database's migration ledger through `WorkerdTransport`.
    pub async fn migrations(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
    ) -> Result<Vec<D1MigrationRecord>, PlatformError> {
        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, _catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        self.read_migrations_locked(instance_id, resource_id, timeout)
            .await
    }

    /// Apply ordered pending migrations atomically through `WorkerdTransport`.
    pub async fn apply_migrations(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        migrations: Vec<D1Migration>,
        now_ms: i64,
    ) -> Result<Vec<D1MigrationRecord>, PlatformError> {
        let mut metric = self
            .metrics_snapshot()
            .map(|metrics| D1LifecycleGuard::new(metrics, D1Lifecycle::Migration));
        let result = self
            .apply_migrations_inner(instance_id, resource_id, &migrations, now_ms)
            .await;
        if result.is_ok()
            && let Some(metric) = metric.take()
        {
            metric.success();
        }
        result
    }

    async fn apply_migrations_inner(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        migrations: &[D1Migration],
        now_ms: i64,
    ) -> Result<Vec<D1MigrationRecord>, PlatformError> {
        if migrations.is_empty() || migrations.len() > D1_MAX_MIGRATIONS {
            return Err(sql_invalid());
        }
        let mut names = BTreeSet::new();
        for (index, migration) in migrations.iter().enumerate() {
            let expected_id = u32::try_from(index + 1).map_err(|_| migration_drift())?;
            if migration.id != expected_id
                || migration.name.is_empty()
                || migration.name.len() > 255
                || !names.insert(migration.name.as_str())
                || Sha256::digest(migration.sql.as_bytes()).as_slice() != migration.sha256
            {
                return Err(migration_drift());
            }
            if migration.sql.trim().is_empty() {
                return Err(sql_invalid());
            }
        }

        let timeout = Duration::from_millis(self.config.batch_timeout_ms);
        let (_pin, _lane, catalog) = self.acquire_lane(instance_id, resource_id, timeout).await?;
        let _admission =
            self.reserve_d1_mutation(self.config.max_result_bytes.saturating_add(64 * 1024))?;
        ensure_d1_storage_headroom(&self.storage)?;

        let existing = self
            .read_migrations_locked(instance_id, resource_id, timeout)
            .await?;
        let mut applied: BTreeMap<u32, D1MigrationRecord> = existing
            .into_iter()
            .map(|record| (record.id, record))
            .collect();
        if applied.len() > migrations.len()
            || applied.iter().any(|(id, existing)| {
                migrations
                    .get(usize::try_from(id.saturating_sub(1)).unwrap_or(usize::MAX))
                    .is_none_or(|migration| {
                        migration.id != *id
                            || migration.name != existing.name
                            || hex::encode(migration.sha256) != existing.sha256
                    })
            })
        {
            return Err(migration_drift());
        }

        let mut pending = Vec::new();
        for migration in migrations {
            if let Some(existing) = applied.get(&migration.id) {
                if existing.name == migration.name
                    && existing.sha256 == hex::encode(migration.sha256)
                {
                    continue;
                }
                return Err(migration_drift());
            }
            if applied
                .values()
                .any(|existing| existing.name == migration.name)
            {
                return Err(migration_drift());
            }
            let expected = applied
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            if migration.id != expected {
                return Err(migration_drift());
            }
            pending.push(migration);
            applied.insert(
                migration.id,
                D1MigrationRecord {
                    id: migration.id,
                    name: migration.name.clone(),
                    sha256: hex::encode(migration.sha256),
                    applied_at_ms: now_ms,
                },
            );
        }
        if pending.is_empty() {
            return Ok(applied.into_values().collect());
        }

        let mut script = String::from(
            "CREATE TABLE IF NOT EXISTS __open_compute_migrations (\
             id INTEGER PRIMARY KEY, \
             name TEXT NOT NULL UNIQUE, \
             sha256 BLOB NOT NULL CHECK(length(sha256) = 32), \
             applied_at_ms INTEGER NOT NULL, \
             UNIQUE(name, sha256)) STRICT;\n",
        );
        for migration in pending {
            let body = migration.sql.trim();
            script.push_str(body);
            script.push_str("\n;\n");
            let escaped_name = migration.name.replace('\'', "''");
            let sha_hex = hex::encode(migration.sha256);
            script.push_str(&format!(
                "INSERT INTO __open_compute_migrations(id, name, sha256, applied_at_ms) \
                 VALUES ({}, '{}', X'{}', {});\n",
                migration.id, escaped_name, sha_hex, now_ms
            ));
        }

        let db_name = d1_admin_database_name(instance_id, resource_id);
        self.transport
            .d1_import_with_limit(
                &db_name,
                script.into_bytes(),
                Some(catalog.quota_bytes),
                None,
            )
            .await?;
        Ok(applied.into_values().collect())
    }

    async fn read_migrations_locked(
        &self,
        instance_id: InstanceId,
        resource_id: ResourceId,
        timeout: Duration,
    ) -> Result<Vec<D1MigrationRecord>, PlatformError> {
        let db_name = d1_admin_database_name(instance_id, resource_id);
        let exists = self
            .transport
            .d1_query(
                &db_name,
                &[D1Statement {
                    sql: "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '__open_compute_migrations'"
                        .to_owned(),
                    params: vec![],
                }],
                true,
                timeout,
            )
            .await?;
        if exists.first().is_none_or(|result| result.rows.is_empty()) {
            return Ok(Vec::new());
        }
        let rows = self
            .transport
            .d1_query(
                &db_name,
                &[D1Statement {
                    sql: "SELECT id, name, sha256, applied_at_ms FROM __open_compute_migrations ORDER BY id"
                        .to_owned(),
                    params: vec![],
                }],
                true,
                timeout,
            )
            .await?;
        let Some(result) = rows.into_iter().next() else {
            return Ok(Vec::new());
        };
        result
            .rows
            .into_iter()
            .map(|row| {
                if row.len() != 4 {
                    return Err(migration_internal());
                }
                let id = match &row[0] {
                    D1Value::Integer(n) => u32::try_from(*n).map_err(|_| migration_internal())?,
                    _ => return Err(migration_internal()),
                };
                let name = match &row[1] {
                    D1Value::Text(s) => s.clone(),
                    _ => return Err(migration_internal()),
                };
                let sha256 = match &row[2] {
                    D1Value::Text(s) => s.clone(),
                    D1Value::Blob(bytes) => hex::encode(bytes),
                    _ => return Err(migration_internal()),
                };
                let applied_at_ms = match &row[3] {
                    D1Value::Integer(n) => *n,
                    _ => return Err(migration_internal()),
                };
                Ok(D1MigrationRecord {
                    id,
                    name,
                    sha256,
                    applied_at_ms,
                })
            })
            .collect()
    }
}

fn migration_drift() -> PlatformError {
    PlatformError::new(
        ErrorCode::D1MigrationDrift,
        "D1 migration list drifts from applied migration history",
    )
}

fn sql_invalid() -> PlatformError {
    PlatformError::new(ErrorCode::D1SqlInvalid, "D1 migration SQL is invalid")
}

fn migration_internal() -> PlatformError {
    PlatformError::new(ErrorCode::Internal, "D1 migration ledger could not be read")
}
