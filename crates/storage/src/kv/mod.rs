//! Workers KV catalog, secure paths, and namespace-local SQLite engine.

mod catalog;
mod engine;
mod paths;
mod workerd_migrate;

pub use catalog::{KvBackupRecord, KvBackupState, KvNamespaceRecord, KvNamespaceRepository};
pub use engine::{
    KV_MAX_LIST_LIMIT, KV_MAX_METADATA_BYTES, KV_SCHEMA_VERSION, KvConnectionPool, KvEngine,
    KvEntry, KvListPage, KvListRow, KvPutOptions, canonical_metadata, validate_key,
};
pub use paths::KvPaths;
pub use workerd_migrate::{
    KV_BLOBS_SUBDIR, KV_DO_INLINE_LIMIT_BYTES, KV_DO_STORAGE_SUBDIR, KV_DO_UNIQUE_KEY,
    KvDoMigrationSummary, KvDoNamespaceMigrationOutcome, KvDoNamespaceMigrationRequest,
    migrate_instance_legacy_kv_to_workerd_do, migrate_legacy_kv_namespace_to_workerd_do,
    migrate_storage_legacy_kv_to_workerd_do, workerd_actor_id_hex, workerd_kv_actor_sqlite_path,
    workerd_kv_alarm_metadata_path, workerd_kv_blobs_root, workerd_kv_do_storage_root,
    workerd_kv_namespace_name,
};
pub(crate) use workerd_migrate::{
    cleanup_staged_workerd_kv_wal_sidecars, copy_workerd_kv_namespace_to_staging,
    verify_workerd_kv_do_preflight_snapshot,
};
