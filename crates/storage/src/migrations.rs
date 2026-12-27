//! Refinery-backed control database migrations and current-schema invariants.

use crate::control_db::ControlDb;
use crate::schema_migrations::{self, DatabaseKind};
use open_compute_core::clock::Clock;
use open_compute_core::{ErrorCode, PlatformError};
use rusqlite::{OptionalExtension as _, Transaction};

include!(concat!(env!("OUT_DIR"), "/migration_hashes.rs"));

#[cfg(any(test, feature = "test-support"))]
const LEGACY_MIGRATION_SQL: &[(&str, &[u8])] = &[
    ("001_init", include_bytes!("../migrations/001_init.sql")),
    (
        "002_workers_runtime",
        include_bytes!("../migrations/002_workers_runtime.sql"),
    ),
    (
        "003_resource_bindings",
        include_bytes!("../migrations/003_resource_bindings.sql"),
    ),
    ("004_kv", include_bytes!("../migrations/004_kv.sql")),
    ("005_r2", include_bytes!("../migrations/005_r2.sql")),
    ("006_d1", include_bytes!("../migrations/006_d1.sql")),
    (
        "007_durable_objects",
        include_bytes!("../migrations/007_durable_objects.sql"),
    ),
    ("008_queues", include_bytes!("../migrations/008_queues.sql")),
    (
        "009_queue_consumers",
        include_bytes!("../migrations/009_queue_consumers.sql"),
    ),
    (
        "010_cron_triggers",
        include_bytes!("../migrations/010_cron_triggers.sql"),
    ),
    (
        "011_workflows",
        include_bytes!("../migrations/011_workflows.sql"),
    ),
    (
        "012_static_assets",
        include_bytes!("../migrations/012_static_assets.sql"),
    ),
    (
        "013_service_bindings",
        include_bytes!("../migrations/013_service_bindings.sql"),
    ),
    (
        "014_cache_images",
        include_bytes!("../migrations/014_cache_images.sql"),
    ),
    (
        "015_vectorize",
        include_bytes!("../migrations/015_vectorize.sql"),
    ),
    (
        "016_ai_search",
        include_bytes!("../migrations/016_ai_search.sql"),
    ),
    (
        "017_system_owned_workers",
        include_bytes!("../migrations/017_system_owned_workers.sql"),
    ),
    (
        "018_cloudflare_artifacts",
        include_bytes!("../migrations/018_cloudflare_artifacts.sql"),
    ),
    (
        "019_ai_search_r2_sources",
        include_bytes!("../migrations/019_ai_search_r2_sources.sql"),
    ),
];

/// Test-only deterministic fault injection points.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationFault {
    /// Fail before Refinery begins the first transaction.
    BeforeExecution,
    /// Fail immediately after all migrations commit.
    AfterCommit,
}

/// Apply pending control migrations and verify the resulting Day 1 schema.
pub fn apply(db: &ControlDb, clock: &dyn Clock) -> Result<(), PlatformError> {
    apply_inner(db, clock, None)
}

/// Apply control migrations with test-only fault injection.
#[cfg(any(test, feature = "test-support"))]
pub fn apply_with_fault(
    db: &ControlDb,
    clock: &dyn Clock,
    fault: Option<MigrationFault>,
) -> Result<(), PlatformError> {
    apply_inner(db, clock, fault)
}

fn apply_inner(
    db: &ControlDb,
    clock: &dyn Clock,
    #[cfg(any(test, feature = "test-support"))] fault: Option<MigrationFault>,
    #[cfg(not(any(test, feature = "test-support")))] _fault: Option<()>,
) -> Result<(), PlatformError> {
    #[cfg(any(test, feature = "test-support"))]
    if fault == Some(MigrationFault::BeforeExecution) {
        return Err(migration_failed());
    }
    db.with_connection_mut(|connection| {
        schema_migrations::migrate(connection, DatabaseKind::Control)
    })?;
    let now_ms = clock
        .now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_else(open_compute_core::wall_time_ms);
    db.with_exclusive(|tx| {
        crate::resources::backfill_public_ids(tx)?;
        crate::workflows::reclaim_abandoned_upload_state(tx, now_ms)?;
        run_invariants(tx)
    })?;
    db.quick_check()?;
    #[cfg(any(test, feature = "test-support"))]
    if fault == Some(MigrationFault::AfterCommit) {
        return Err(migration_failed());
    }
    Ok(())
}

pub(crate) fn run_invariants(tx: &Transaction<'_>) -> Result<(), PlatformError> {
    let unsupported_loader: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM worker_versions
             WHERE state IN ('staging','validating','ready') AND loader_schema_version!=?1)",
            [crate::worker_repository::LOADER_SCHEMA_VERSION],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())?;
    if unsupported_loader {
        return Err(PlatformError::new(
            ErrorCode::MigrationFailed,
            "stored Worker loader schema is not supported by this release",
        ));
    }
    for table in [
        "refinery_schema_history",
        "platform_meta",
        "instance_identity",
        "workers",
        "worker_versions",
        "version_legacy_digests",
        "version_python_prepared",
        "browser_sessions",
        "container_images",
        "container_snapshots",
        "container_applications",
        "container_application_targets",
        "version_containers",
        "container_instance_leases",
        "container_application_settings",
        "container_rollouts",
        "container_rollout_members",
        "container_registry_tokens",
        "container_registry_uploads",
        "container_registry_blobs",
        "container_registry_tags",
        "container_registry_manifests",
        "container_target_configuration",
        "version_vars",
        "version_secrets",
        "hostname_claims",
        "worker_host_routes",
        "public_gateway_domains",
        "public_gateway_namespaces",
        "control_idempotency",
        "version_referrers",
        "control_audit_events",
        "resources",
        "version_bindings",
        "resource_referrers",
        "kv_namespaces",
        "kv_backups",
        "r2_buckets",
        "r2_multipart_uploads",
        "r2_multipart_parts",
        "d1_databases",
        "d1_backups",
        "d1_snapshots",
        "d1_transfer_sessions",
        "d1_restore_intents",
        "do_namespaces",
        "do_objects",
        "queues",
        "queue_producer_bindings",
        "queue_referrers",
        "version_queue_consumers",
        "queue_consumers",
        "version_cron_configs",
        "version_cron_declarations",
        "cron_activations",
        "workflow_definitions",
        "workflow_versions",
        "workflow_bindings",
        "workflow_referrers",
        "workflow_instance_referrers",
        "workflow_instance_operations",
        "version_assets",
        "version_object_refs",
        "version_uploads",
        "version_upload_objects",
        "version_services",
        "version_cache_policies",
        "version_builtin_bindings",
        "ai_search_r2_sources",
        "deploy_operations",
        "artifact_push_intents",
        "artifact_outbox_events",
        "deploy_hooks",
        "build_connections",
        "build_jobs",
        "build_external_deliveries",
        "worker_preview_routes",
        "version_provenance",
    ]
    .into_iter()
    .chain(crate::scheduler_import::TABLES.iter().copied())
    {
        let sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| migration_failed())?;
        let Some(sql) = sql else {
            return Err(migration_failed());
        };
        if table != "refinery_schema_history" && !sql.to_ascii_uppercase().contains("STRICT") {
            return Err(migration_failed());
        }
    }
    for (index, fragment) in [
        ("instance_identity_singleton", "UNIQUE"),
        ("workers_live_name", "UNIQUE"),
        ("active_hostname_claims", "UNIQUE"),
        ("hostname_claim_authority_instance", "UNIQUE"),
        ("active_worker_origin", "UNIQUE"),
        ("resources_live_name", "tombstoned"),
        ("resources_public_id", "UNIQUE"),
        ("queues_live_name", "tombstoned"),
    ] {
        let sql: String = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1",
                [index],
                |row| row.get(0),
            )
            .map_err(|_| migration_failed())?;
        if !sql.contains(fragment) {
            return Err(migration_failed());
        }
    }
    let missing_public_ids: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM resources
             WHERE kind IN ('kv_namespace', 'd1_database', 'do_namespace')
               AND public_id IS NULL)",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())?;
    if missing_public_ids {
        return Err(migration_failed());
    }
    let invalid_snapshot_sizes: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM container_snapshots WHERE image_size<0
             OR (image_size IS NULL)!=(captured_at_ms IS NULL)
             OR (state='ready' AND image_size IS NULL))",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())?;
    if invalid_snapshot_sizes {
        return Err(migration_failed());
    }
    let invalid_origins: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM workers w
                WHERE w.ownership = 'tenant' AND w.deleted_at_ms IS NULL
                  AND (SELECT COUNT(*) FROM worker_host_routes r
                       JOIN hostname_claims c ON c.id = r.claim_id
                       WHERE r.worker_id = w.id
                         AND r.exposure = 'local' AND r.state = 'active'
                         AND c.state = 'active') != 1
                UNION ALL
                SELECT 1 FROM worker_host_routes r
                JOIN hostname_claims c ON c.id = r.claim_id
                JOIN workers w ON w.id = r.worker_id
                WHERE r.state != c.state OR r.exposure != c.exposure
                   OR r.namespace != c.namespace
                   OR (r.state = 'active' AND w.deleted_at_ms IS NOT NULL)
                UNION ALL
                SELECT 1 FROM worker_host_routes r
                JOIN hostname_claims c ON c.id = r.claim_id
                LEFT JOIN public_gateway_domains d ON d.id = 1
                LEFT JOIN public_gateway_namespaces n
                  ON n.domain_id = d.id AND n.name = 'worker'
                WHERE r.transport = 'managed_gateway' AND r.state = 'active'
                  AND (d.id IS NULL OR n.name IS NULL
                       OR d.state IN ('disabling', 'disabled')
                       OR n.state IN ('disabling', 'disabled') OR
                       substr(c.hostname_ascii, -length(d.base_domain_ascii) - 1)
                           != '.' || d.base_domain_ascii)
                UNION ALL
                SELECT 1 FROM worker_host_routes r
                JOIN hostname_claims c ON c.id = r.claim_id
                JOIN public_gateway_domains d ON d.id = 1
                WHERE r.transport = 'external_proxy' AND r.state = 'active'
                  AND (c.hostname_ascii = d.base_domain_ascii OR
                       substr(c.hostname_ascii, -length(d.base_domain_ascii) - 1)
                           = '.' || d.base_domain_ascii)
                UNION ALL
                SELECT 1 FROM public_gateway_domains d
                LEFT JOIN public_gateway_namespaces n
                  ON n.domain_id = d.id AND n.name = 'worker'
                WHERE n.name IS NULL
            )",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())?;
    if invalid_origins {
        return Err(migration_failed());
    }
    let missing_python_artifacts: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM worker_versions v
             WHERE v.state='ready' AND v.content_kind='worker'
               AND substr(v.main_module,-3)='.py'
               AND NOT EXISTS(SELECT 1 FROM version_python_prepared p WHERE p.version_id=v.id))",
            [],
            |row| row.get(0),
        )
        .map_err(|_| migration_failed())?;
    if missing_python_artifacts {
        return Err(migration_failed());
    }
    crate::workflows::integrity::verify_catalog(tx).map_err(|_| migration_failed())?;
    crate::workflows::operations::verify_operations(tx).map_err(|_| migration_failed())
}

/// Current control migration head implemented by this binary.
#[must_use]
pub fn current_schema_version() -> i64 {
    schema_migrations::current_version(DatabaseKind::Control)
}

/// Frozen identities and SHA-256 checksums of the published pre-Refinery migrations.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn legacy_migration_registry() -> Vec<(i64, &'static str, [u8; 32])> {
    use sha2::{Digest as _, Sha256};

    LEGACY_MIGRATION_SQL
        .iter()
        .enumerate()
        .map(|(index, (name, sql))| ((index + 1) as i64, *name, Sha256::digest(sql).into()))
        .collect()
}

#[cfg(test)]
pub(crate) fn expected_checksum(version: i64) -> Result<[u8; 32], PlatformError> {
    use sha2::{Digest as _, Sha256};

    usize::try_from(version)
        .ok()
        .and_then(|value| value.checked_sub(1))
        .and_then(|index| LEGACY_MIGRATION_SQL.get(index))
        .map(|(_, sql)| Sha256::digest(sql).into())
        .ok_or_else(migration_failed)
}

/// Read-only control migration inspection used by doctor and snapshot validation.
pub fn inspect_schema(db: &ControlDb) -> Result<i64, PlatformError> {
    db.with_connection_mut(|connection| {
        schema_migrations::inspect(connection, DatabaseKind::Control)
    })
}

fn migration_failed() -> PlatformError {
    PlatformError::new(
        ErrorCode::MigrationFailed,
        "control database migration history or schema is invalid",
    )
}

#[cfg(test)]
#[path = "migrations_tests.rs"]
mod coverage_tests;
