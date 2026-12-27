//! Pinned workerd supply chain, binary verification, static config cache, and supervisor.
//!
//! The executable always contains the verified runtime payload; startup never downloads.

pub mod browser;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod capnp_inject;
pub mod compile;
mod container_provider;
mod embedded;
mod launch_resources;
mod lease;
pub mod lock;
pub mod mtls;
mod persistent_process;
pub mod process;
pub mod supervisor;
mod verify;
#[rustfmt::skip]
#[allow(clippy::unwrap_used)]
mod workerd_capnp;

mod digest;
mod fsutil;

pub use compile::{
    CompileRequest, CompiledConfig, ConfigRole, PlatformReleaseMeta, compile_static_config,
};
pub use container_provider::ContainerProviderConfig;
pub use digest::runtime_assets_sha256;
pub use embedded::{
    RuntimeCacheCleanReport, RuntimePackage, clean_embedded_runtime_cache, embedded_browser_view,
    embedded_caddy_lock, embedded_payload_sha256, embedded_runtime_assets_sha256,
    embedded_runtime_compatibility, embedded_runtime_lock, inspect_embedded_runtime,
    materialize_embedded_runtime, open_materialized_runtime,
};
pub use fsutil::open_host_directory;
pub use lease::assert_no_live_orphan;
#[cfg(any(test, feature = "test-support"))]
pub use lease::{recover_orphan_for_test, set_lease_write_fail};
#[cfg(any(test, feature = "test-support"))]
pub use lock::load_runtime_lock;
pub use lock::{CompatibilityCatalogPin, RuntimeLock, RuntimeSourcePin, RuntimeTarget};
pub use persistent_process::{
    PersistentHostProcess, PersistentHostProcessOutcome, PersistentHostProcessSpec,
};
pub use process::{BoundedOutput, HostProcessSpec, VerifiedLaunchImage, run_host_process};
#[cfg(any(test, feature = "test-support"))]
pub use process::{clear_signal_log, set_reap_probe_fail, take_signal_log};
#[cfg(any(test, feature = "test-support"))]
pub use supervisor::FnCompiler;
pub use supervisor::{
    ASSETS_DISK_SERVICE_NAME, ActiveWorkGuard, CACHE_DIR_SERVICE_NAME, ConfigCompiler,
    D1_DO_STORAGE_SERVICE_NAME, DirectoryServicePath, ExternalServiceAddress,
    HostExtensionBrokerRegistry, IngressEndpoint, JitterRng, KV_BLOBS_SERVICE_NAME,
    KV_DO_STORAGE_SERVICE_NAME, LIVE_PATH, OsJitter, ProcessDiagnostics, PythonPreparationOptions,
    PythonPreparationProcess, READY_PATH, RuntimeFailureEvidence, StaticConfigCompiler,
    SupervisorSnapshot, SupervisorState, WatchdogConfig, WorkerdEndpoint, WorkerdSupervisor,
    WorkerdSupervisorOptions, probe_ready, probe_ready_endpoint, serve_argv,
};
pub use verify::VerifiedRuntime;
#[cfg(any(test, feature = "test-support"))]
pub use verify::verify_runtime_binary;

#[cfg(any(test, feature = "test-support"))]
pub use supervisor::{
    SequenceJitter, blocking_spawn_is_waiting, clear_blocking_spawn_hold, hold_blocking_spawn,
    last_spawned_pid, release_blocking_spawn, set_reader_fail_point, set_spawn_fail_point,
    take_owner_wait_count, take_reader_join_errors,
};

#[cfg(test)]
mod tests;

pub use digest::validate_socket_path;
