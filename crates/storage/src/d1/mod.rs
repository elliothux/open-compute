//! Product-owned D1 catalog, secure paths, and hardened SQLite engine.

mod backup;
mod catalog;
mod engine;
mod execution;
mod hardening;
mod history;
mod paths;
mod transfer;
mod workerd_migrate;

pub use catalog::{D1BackupRecord, D1BackupState, D1DatabaseRecord, D1DatabaseRepository};
pub use engine::{
    D1_DATABASE_SCHEMA_VERSION, D1_MAX_BATCH_STATEMENTS, D1_MAX_BOUND_PARAMS, D1_MAX_COLUMNS,
    D1_MAX_EXEC_STATEMENTS, D1_MAX_SQL_BYTES, D1_MAX_TRANSFER_SQL_BYTES, D1_MAX_VALUE_OR_ROW_BYTES,
    D1Engine, D1ExecResult, D1Meta, D1Migration, D1MigrationRecord, D1QueryLimits, D1QueryTimings,
    D1Statement, D1StatementResult, D1Value,
};
pub(crate) use hardening::check_d1_compound_select_snapshot;
pub use hardening::{
    D1_LEGACY_COMPOUND_SELECT_LIMIT, D1_TARGET_COMPOUND_SELECT_LIMIT, D1CompoundSelectOffender,
    D1CompoundSelectReport, check_d1_compound_select_compatibility,
};
pub use history::{
    D1RestoreIntent, D1SnapshotRecord, D1SnapshotRepository, D1TransferAction, D1TransferKind,
    D1TransferRecord, D1TransferState, NewD1Transfer,
};
pub use paths::D1Paths;
pub use transfer::{D1ExportOptions, D1ImportResult};
pub use workerd_migrate::{
    D1_DO_STORAGE_SUBDIR, D1_DO_UNIQUE_KEY, D1DoDatabaseMigrationOutcome,
    D1DoDatabaseMigrationRequest, D1DoMigrationSummary, migrate_instance_legacy_d1_to_workerd_do,
    migrate_legacy_d1_database_to_workerd_do, migrate_storage_legacy_d1_to_workerd_do,
    workerd_actor_id_hex, workerd_d1_actor_sqlite_path, workerd_d1_database_name,
    workerd_d1_do_storage_root,
};
pub(crate) use workerd_migrate::{
    cleanup_staged_workerd_d1_wal_sidecars, copy_workerd_d1_database_to_staging,
};

#[cfg(test)]
mod tests;
