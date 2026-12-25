//! Path validation and same-filesystem atomic file replacement.

use open_compute_core::{ErrorCode, PlatformError};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Require `path` to be an already-validated absolute path without `..`.
pub(crate) fn require_absolute(path: &Path) -> Result<(), PlatformError> {
    if !path.is_absolute() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "storage path must be an absolute path",
        ));
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "storage path must not contain '..'",
        ));
    }
    open_compute_host::validate_host_path_syntax(path).map_err(|_| {
        PlatformError::new(ErrorCode::PathInvalid, "storage path syntax is invalid")
    })?;
    Ok(())
}

/// Canonicalize `path` while stripping Windows `\\?\` verbatim disk prefixes
/// produced by `std::fs::canonicalize` so results match standard `C:\...` paths.
pub(crate) fn canonicalize_local(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = canonical.components();
        if let Some(Component::Prefix(prefix)) = components.next()
            && let Prefix::VerbatimDisk(drive) = prefix.kind()
        {
            let mut normalized = PathBuf::from(format!("{}:\\", char::from(drive)));
            for component in components {
                if !matches!(component, Component::RootDir) {
                    normalized.push(component.as_os_str());
                }
            }
            return Ok(normalized);
        }
    }
    Ok(canonical)
}

pub(crate) fn create_dir_secure(path: &Path) -> Result<(), PlatformError> {
    match open_compute_host::create_dir_private(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => {
            return Err(PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to create owned directory",
            ));
        }
    }
    validate_owned_dir(path)
}

pub(crate) fn ensure_file_secure(path: &Path) -> Result<(), PlatformError> {
    if path.exists() {
        return validate_owned_file(path);
    }
    let file = open_compute_host::open_regular_nofollow(path, true, true, true)
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to create owned file"))?;
    drop(file);
    validate_owned_file(path)
}

/// Verify an existing data root without creating or modifying it.
pub fn validate_root(path: &Path) -> Result<(), PlatformError> {
    require_absolute(path)?;
    let meta = fs::symlink_metadata(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "data directory root is not accessible",
        )
    })?;
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "data directory root must be a directory",
        ));
    }
    Ok(())
}

pub(crate) fn create_root_first_run(path: &Path) -> Result<(), PlatformError> {
    require_absolute(path)?;
    let parent = path.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "data directory root must have a parent",
        )
    })?;
    if !parent.is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "data directory parent must already exist",
        ));
    }
    open_compute_host::create_dir_private(path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to create data directory root",
        )
    })?;
    validate_root(path)
}

pub(crate) fn validate_owned_dir(path: &Path) -> Result<(), PlatformError> {
    let meta = inspect(path)?;
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_dir() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "owned path must be a directory",
        ));
    }
    Ok(())
}

/// Require a regular file at the selected path.
pub fn validate_owned_file(path: &Path) -> Result<(), PlatformError> {
    let meta = inspect(path)?;
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "owned path must be a regular file",
        ));
    }
    Ok(())
}

pub(crate) fn inspect(path: &Path) -> Result<fs::Metadata, PlatformError> {
    fs::symlink_metadata(path)
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "owned path is not accessible"))
}

/// Open `path` without following symlinks or reparse points; newly created files are private.
pub(crate) fn open_file(path: &Path, create: bool, write: bool) -> Result<File, PlatformError> {
    require_absolute(path)?;
    open_compute_host::open_regular_nofollow(path, create, write, false).map_err(|err| {
        #[cfg(unix)]
        if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return PlatformError::new(ErrorCode::PathInvalid, "owned path must not be a symlink");
        }
        let message = err.to_string();
        if message.contains("reparse") || message.contains("symlink") {
            PlatformError::new(ErrorCode::PathInvalid, "owned path must not be a symlink")
        } else {
            PlatformError::new(
                ErrorCode::PathInvalid,
                "failed to open path without following",
            )
        }
    })
}

/// Require an already-opened regular file.
pub(crate) fn validate_authority_fd(file: &File) -> Result<(), PlatformError> {
    let meta = file.metadata().map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to fstat opened authority file",
        )
    })?;
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_file() {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "owned path must be a regular file",
        ));
    }
    Ok(())
}

pub(crate) fn fsync_dir(path: &Path) -> Result<(), PlatformError> {
    open_compute_host::sync_dir(path)
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to fsync parent directory"))
}

/// Flush file data and metadata to durable storage without following symlinks.
pub(crate) fn sync_file(path: &Path) -> std::io::Result<()> {
    // Windows `FlushFileBuffers` requires write access even when no bytes are written.
    let write = cfg!(windows);
    let file = open_compute_host::open_regular_nofollow(path, false, write, false)?;
    file.sync_all()
}

pub(crate) fn chmod(path: &Path, mode: u32) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)
            .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to read permissions"))?
            .permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to set secure permissions")
        })
    }

    #[cfg(windows)]
    {
        let result = match mode {
            0o600 => open_compute_host::set_private_file_permissions(path),
            0o700 => open_compute_host::set_private_dir_permissions(path),
            _ => {
                return Err(PlatformError::new(
                    ErrorCode::PathInvalid,
                    "unsupported permission mode",
                ));
            }
        };
        result.map_err(|_| {
            PlatformError::new(ErrorCode::PathInvalid, "failed to set secure permissions")
        })
    }
}

/// Ensure `child` is a canonical descendant of `root` and a regular file or directory.
pub(crate) fn validate_contained(root: &Path, child: &Path) -> Result<(), PlatformError> {
    require_absolute(root)?;
    require_absolute(child)?;
    if !child.starts_with(root) {
        return Err(PlatformError::new(
            ErrorCode::PathInvalid,
            "owned path escapes the data directory",
        ));
    }
    Ok(())
}

/// Write `contents` to `path` via a unique temp file on the same filesystem.
pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), PlatformError> {
    atomic_write_with_on_publish(path, contents, || {})
}

/// Write `contents` to `path` via a unique temp file on the same filesystem,
/// invoking `on_publish` immediately after rename succeeds and before syncing the parent directory.
pub fn atomic_write_with_on_publish<F: FnOnce()>(
    path: &Path,
    contents: &[u8],
    on_publish: F,
) -> Result<(), PlatformError> {
    require_absolute(path)?;
    let parent = path.parent().ok_or_else(|| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "atomic write path must have a parent",
        )
    })?;
    validate_owned_dir(parent)?;
    let temp_name = format!(".tmp-{}", Uuid::now_v7().as_hyphenated());
    let temp_path = parent.join(temp_name);
    let result = write_temp_then_rename(parent, path, &temp_path, contents, on_publish);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Create `path` as a mode `0700` directory, or validate an existing owned directory.
pub fn ensure_dir_secure(path: &Path) -> Result<(), PlatformError> {
    require_absolute(path)?;
    create_dir_secure(path)
}

fn write_temp_then_rename<F: FnOnce()>(
    parent: &Path,
    final_path: &Path,
    temp_path: &Path,
    contents: &[u8],
    on_publish: F,
) -> Result<(), PlatformError> {
    let mut file = open_compute_host::open_regular_nofollow(temp_path, true, true, true)
        .map_err(|_| PlatformError::new(ErrorCode::PathInvalid, "failed to create temp file"))?;
    file.write_all(contents).map_err(|_| {
        PlatformError::new(ErrorCode::PathInvalid, "failed to write atomic temp file")
    })?;
    file.sync_all().map_err(|_| {
        PlatformError::new(ErrorCode::PathInvalid, "failed to fsync atomic temp file")
    })?;
    drop(file);
    open_compute_host::atomic_replace_file(temp_path, final_path).map_err(|_| {
        PlatformError::new(
            ErrorCode::PathInvalid,
            "failed to rename atomic temp file into place",
        )
    })?;
    on_publish();
    fsync_dir(parent)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn assert_private_for_test(path: &Path, expected_mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            expected_mode,
            "{}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        let _ = expected_mode;
        assert!(
            open_compute_host::is_private_permissions(path).unwrap(),
            "{}",
            path.display()
        );
    }
}

#[cfg(test)]
pub(crate) fn create_dir_link_for_test(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // Normalize `/` so `cmd /c mklink /J` does not interpret trailing segments as switches.
        let link_arg = link.to_string_lossy().replace('/', "\\");
        let target_arg = target.to_string_lossy().replace('/', "\\");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J", &link_arg, &target_arg])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
}

#[cfg(test)]
pub(crate) fn remove_dir_link_for_test(link: &Path) {
    #[cfg(unix)]
    fs::remove_file(link).unwrap();
    #[cfg(windows)]
    fs::remove_dir(link).unwrap();
}
