//! Platform-specific user and system data and binary directory paths.

use std::io;
use std::path::PathBuf;

/// Returns the per-user mutable data root directory.
///
/// - Windows: `%LOCALAPPDATA%\OpenCompute`
/// - Unix: `$XDG_DATA_HOME/open-compute`, or `$HOME/.local/share/open-compute`
pub fn user_data_root() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(env_abs_path("LOCALAPPDATA")?.join("OpenCompute"))
    }

    #[cfg(unix)]
    {
        if let Some(xdg) = optional_env_abs_path("XDG_DATA_HOME")? {
            return Ok(xdg.join("open-compute"));
        }
        Ok(env_abs_path("HOME")?.join(".local/share/open-compute"))
    }
}

/// Returns the machine-wide mutable data root directory.
///
/// - Windows: `%ProgramData%\OpenCompute`
/// - Unix: `/var/lib/open-compute`
pub fn system_data_root() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(env_abs_path("ProgramData")?.join("OpenCompute"))
    }

    #[cfg(unix)]
    {
        Ok(PathBuf::from("/var/lib/open-compute"))
    }
}

/// Returns the per-user executable installation directory.
///
/// - Windows: `%LOCALAPPDATA%\OpenCompute\bin`
/// - Unix: `$HOME/.local/bin`
pub fn user_bin_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(user_data_root()?.join("bin"))
    }

    #[cfg(unix)]
    {
        Ok(env_abs_path("HOME")?.join(".local/bin"))
    }
}

/// Returns the machine-wide executable installation directory.
///
/// - Windows: `%ProgramFiles%\OpenCompute`
/// - Unix: `/usr/local/bin`
pub fn system_bin_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(env_abs_path("ProgramFiles")?.join("OpenCompute"))
    }

    #[cfg(unix)]
    {
        Ok(PathBuf::from("/usr/local/bin"))
    }
}

fn env_abs_path(var: &str) -> io::Result<PathBuf> {
    let raw = std::env::var_os(var).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("required environment variable {var} is not set"),
        )
    })?;
    validate_abs_env_path(var, raw)
}

#[cfg(unix)]
fn optional_env_abs_path(var: &str) -> io::Result<Option<PathBuf>> {
    match std::env::var_os(var) {
        None => Ok(None),
        Some(raw) if raw.is_empty() => Ok(None),
        Some(raw) => Ok(Some(validate_abs_env_path(var, raw)?)),
    }
}

fn validate_abs_env_path(var: &str, raw: std::ffi::OsString) -> io::Result<PathBuf> {
    if raw.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("environment variable {var} is empty"),
        ));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("environment variable {var} must be an absolute path"),
        ));
    }
    Ok(path)
}
