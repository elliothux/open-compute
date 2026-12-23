//! workerd supervisor lifecycle tests against the fixture child (Unix) and real workerd.

#[cfg(unix)]
#[path = "unix_mod.rs"]
mod unix;

#[cfg(windows)]
mod windows_suite;
