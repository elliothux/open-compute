//! workerd supervisor lifecycle tests against the fixture child (Unix) and real workerd.

#[cfg(unix)]
include!("unix_mod.rs");

#[cfg(windows)]
mod windows_suite;
