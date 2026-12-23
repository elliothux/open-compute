//! Spawn a verified workerd (or fixture) with stdin config and private control channels.

#[cfg(unix)]
#[path = "spawn_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "spawn_windows.rs"]
mod platform;

#[cfg(windows)]
pub(crate) use platform::ControlChunk;
pub use platform::serve_argv;
pub(crate) use platform::{LiveRuntime, SpawnFailure, SpawnRequest, spawn_child, wait_ready};
#[cfg(any(test, feature = "test-support"))]
pub use platform::{
    blocking_spawn_is_waiting, clear_blocking_spawn_hold, hold_blocking_spawn, last_spawned_pid,
    release_blocking_spawn, set_spawn_fail_point,
};
