//! Supervised long-lived execution of an already-opened host executable.

#[cfg(unix)]
#[path = "persistent_process_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "persistent_process_windows.rs"]
mod platform;

pub use platform::{
    PersistentHostProcess, PersistentHostProcessOutcome, PersistentHostProcessSpec,
};
