//! Single-owner process-group (Unix) or Job Object (Windows) lease for a spawned runtime child.

#[cfg(unix)]
#[path = "owner_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "owner_windows.rs"]
mod platform;

pub(crate) use platform::{ChildHandle, OwnerCompletion, OwnerRegistry};
#[cfg(any(test, feature = "test-support"))]
pub use platform::{take_owner_wait_count, take_reader_join_errors};
