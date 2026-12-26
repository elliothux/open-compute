//! Windows host-path I/O, bounded asset reads, and atomic publication.

use super::{
    MAX_ASSET_FILE_BYTES, MAX_ASSETS_TOTAL_BYTES, MAX_WALK_DEPTH, max_asset_entries,
    max_asset_files, path_invalid, require_absolute, run_publish_hook,
};
use open_compute_core::{ErrorCode, PlatformError};
use open_compute_host::{
    atomic_replace_file, create_dir_private, is_reparse_point, open_dir_nofollow,
    open_regular_nofollow, publish_no_overwrite, set_private_dir_permissions,
    set_private_file_permissions, sync_dir, validate_host_path_syntax,
};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(crate) fn normalize_disk_path(path: &Path) -> PathBuf {
    // Rust's `fs::canonicalize` returns `\\?\C:\...` verbatim disk prefixes on Windows;
    // unwrap only plain verbatim disk prefixes so `open_compute_host::validate_host_path_syntax`
    // accepts canonicalized paths while still rejecting `\\.\`, `\\?\UNC\`, and device namespaces.
    let mut comps = path.components();
    if let Some(std::path::Component::Prefix(prefix)) = comps.next()
        && let std::path::Prefix::VerbatimDisk(drive) = prefix.kind()
    {
        let mut out = PathBuf::from(format!("{}:\\", drive as char));
        for comp in comps {
            if !matches!(comp, std::path::Component::RootDir) {
                out.push(comp.as_os_str());
            }
        }
        return out;
    }
    path.to_path_buf()
}

fn validate_path(path: &Path) -> Result<PathBuf, PlatformError> {
    let normalized = normalize_disk_path(path);
    require_absolute(&normalized)?;
    validate_host_path_syntax(&normalized).map_err(|_| path_invalid("path syntax is invalid"))?;
    Ok(normalized)
}

pub(crate) fn open_dir(path: &Path) -> Result<File, PlatformError> {
    let path = validate_path(path)?;
    open_dir_nofollow(&path).map_err(|_| path_invalid("failed to open runtime directory"))
}

/// Open an existing absolute host directory.
pub fn open_host_directory(path: &Path) -> Result<File, PlatformError> {
    open_dir(path)
}

pub(crate) fn open_file(path: &Path, write: bool, create: bool) -> Result<File, PlatformError> {
    let path = validate_path(path)?;
    open_regular_nofollow(&path, create, write, create)
        .map_err(|_| path_invalid("failed to open path"))
}

pub(crate) fn open_optional_file(path: &Path) -> Result<Option<File>, PlatformError> {
    let path = validate_path(path)?;
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(meta) => {
            if is_reparse_point(&meta) {
                return Err(path_invalid("refusing to follow reparse point"));
            }
            open_regular_nofollow(&path, false, false, false)
                .map(Some)
                .map_err(|_| path_invalid("failed to open path"))
        }
        Err(_) => Err(path_invalid("failed to open path")),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn require_regular_file(path: &Path) -> Result<fs::Metadata, PlatformError> {
    let file = open_file(path, false, false)?;
    let meta = file
        .metadata()
        .map_err(|_| path_invalid("path is not accessible"))?;
    if !meta.file_type().is_file() {
        return Err(path_invalid("path must be a regular file"));
    }
    Ok(meta)
}

pub(crate) fn chmod(path: &Path, _mode: u32) -> Result<(), PlatformError> {
    let path = validate_path(path)?;
    let meta =
        fs::symlink_metadata(&path).map_err(|_| path_invalid("failed to set permissions"))?;
    if is_reparse_point(&meta) {
        return Err(path_invalid(
            "refusing to change permissions on reparse point",
        ));
    }
    if meta.is_dir() {
        return set_private_dir_permissions(&path)
            .map_err(|_| path_invalid("failed to set permissions"));
    }
    if meta.is_file() {
        return set_private_file_permissions(&path)
            .map_err(|_| path_invalid("failed to set permissions"));
    }
    Err(path_invalid("failed to set permissions"))
}

pub(crate) fn create_dir_secure(path: &Path) -> Result<(), PlatformError> {
    let path = validate_path(path)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if !is_reparse_point(&meta) && meta.is_dir() => Ok(()),
        Ok(_) => Err(path_invalid("runtime data path is not a regular directory")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => create_dir_private(&path)
            .map_err(|_| path_invalid("failed to create runtime data directory")),
        Err(_) => Err(path_invalid("failed to inspect runtime data directory")),
    }
}

pub(crate) fn fsync_dir(path: &Path) -> Result<(), PlatformError> {
    let path = validate_path(path)?;
    sync_dir(&path).map_err(|_| path_invalid("failed to fsync parent directory"))
}

pub(crate) fn write_atomic_replace(
    dest: &Path,
    contents: &[u8],
    _mode: u32,
) -> Result<(), PlatformError> {
    let dest = validate_path(dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| path_invalid("destination must have a parent"))?;
    let tmp_path = parent.join(format!(".partial.{}", uuid::Uuid::now_v7()));
    let result = (|| {
        let mut file = open_file(&tmp_path, true, true)?;
        file.write_all(contents)
            .map_err(|_| path_invalid("failed to write temporary file"))?;
        file.sync_all()
            .map_err(|_| path_invalid("failed to fsync temporary file"))?;
        drop(file);
        set_private_file_permissions(&tmp_path)
            .map_err(|_| path_invalid("failed to set permissions"))?;
        atomic_replace_file(&tmp_path, &dest)
            .map_err(|_| path_invalid("failed to publish atomically"))?;
        fsync_dir(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

pub(crate) fn rename_noreplace(old: &Path, new: &Path) -> Result<(), PlatformError> {
    run_publish_hook(new);
    let old = validate_path(old)?;
    let new = validate_path(new)?;
    let meta =
        fs::symlink_metadata(&old).map_err(|_| path_invalid("failed to publish atomically"))?;
    if meta.is_dir() {
        if fs::symlink_metadata(&new).is_ok() {
            return Err(path_invalid("refusing to overwrite an existing path"));
        }
        // On Windows, hard_link rejects directories, while rename refuses to replace an existing
        // directory.
        return fs::rename(&old, &new).map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                path_invalid("refusing to overwrite an existing path")
            } else {
                path_invalid("failed to publish atomically")
            }
        });
    }
    publish_no_overwrite(&old, &new).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            path_invalid("refusing to overwrite an existing path")
        } else {
            path_invalid("failed to publish atomically")
        }
    })
}

pub(crate) fn write_atomic_new(
    dest: &Path,
    contents: &[u8],
    _mode: u32,
) -> Result<(), PlatformError> {
    let dest = validate_path(dest)?;
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(path_invalid("refusing to overwrite an existing path"));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| path_invalid("destination must have a parent"))?;
    let tmp_path = parent.join(format!(".partial.{}", uuid::Uuid::now_v7()));
    let result = (|| {
        let mut file = open_file(&tmp_path, true, true)?;
        file.write_all(contents)
            .map_err(|_| path_invalid("failed to write temporary file"))?;
        file.sync_all()
            .map_err(|_| path_invalid("failed to fsync temporary file"))?;
        drop(file);
        set_private_file_permissions(&tmp_path)
            .map_err(|_| path_invalid("failed to set permissions"))?;
        rename_noreplace(&tmp_path, &dest)?;
        fsync_dir(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

pub(crate) fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, PlatformError> {
    let mut file = open_file(path, false, false)?;
    let meta = file
        .metadata()
        .map_err(|_| path_invalid("failed to stat opened file"))?;
    if !meta.file_type().is_file() {
        return Err(path_invalid("path must be a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(path_invalid("file exceeds the configured size bound"));
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|_| path_invalid("failed to read regular file"))?;
    if buf.len() as u64 > max_bytes {
        return Err(path_invalid("file exceeds the configured size bound"));
    }
    Ok(buf)
}

pub(crate) fn read_regular_file(path: &Path) -> Result<Vec<u8>, PlatformError> {
    read_regular_file_bounded(path, MAX_ASSET_FILE_BYTES)
}

pub(crate) fn list_files_sorted(dir: &Path) -> Result<Vec<PathBuf>, PlatformError> {
    let dir = validate_path(dir)?;
    let mut files = 0usize;
    let mut entries = 0usize;
    let mut total = 0u64;
    list_files_sorted_inner(&dir, 0, &mut files, &mut entries, &mut total)
}

fn list_files_sorted_inner(
    dir: &Path,
    depth: usize,
    files: &mut usize,
    entries: &mut usize,
    total: &mut u64,
) -> Result<Vec<PathBuf>, PlatformError> {
    if depth > MAX_WALK_DEPTH {
        return Err(path_invalid(
            "assets directory exceeds the maximum walk depth",
        ));
    }
    let _dir = open_dir(dir)?;
    let mut dirents = Vec::new();
    for entry in fs::read_dir(dir).map_err(|_| path_invalid("failed to read assets directory"))? {
        let entry = entry.map_err(|_| path_invalid("failed to read assets directory entry"))?;
        *entries = entries.saturating_add(1);
        if *entries > max_asset_entries() {
            return Err(path_invalid(
                "assets directory exceeds the maximum entry count",
            ));
        }
        dirents.push(entry.file_name());
    }
    dirents.sort();
    let mut names = Vec::new();
    for name in dirents {
        let path = dir.join(&name);
        let meta =
            fs::symlink_metadata(&path).map_err(|_| path_invalid("failed to stat asset entry"))?;
        if is_reparse_point(&meta) {
            return Err(path_invalid("path must not be a special file"));
        }
        if meta.is_dir() {
            names.extend(list_files_sorted_inner(
                &path,
                depth + 1,
                files,
                entries,
                total,
            )?);
        } else if meta.is_file() {
            *files = files.saturating_add(1);
            if *files > max_asset_files() {
                return Err(path_invalid(
                    "assets directory exceeds the maximum file count",
                ));
            }
            if meta.len() > MAX_ASSET_FILE_BYTES {
                return Err(path_invalid("file exceeds the configured size bound"));
            }
            *total = total.saturating_add(meta.len());
            if *total > MAX_ASSETS_TOTAL_BYTES {
                return Err(path_invalid("file exceeds the configured size bound"));
            }
            names.push(path);
        } else {
            return Err(path_invalid("path must not be a special file"));
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) fn remove_file_strict(path: &Path) -> Result<(), PlatformError> {
    let Ok(path) = validate_path(path) else {
        return Ok(());
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(PlatformError::new(
            ErrorCode::CacheEntryCorrupt,
            "failed to remove a corrupt cache entry",
        )),
    }
}

pub(crate) fn remove_file_nofollow(path: &Path) -> Result<(), PlatformError> {
    let path = validate_path(path)?;
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(meta) if is_reparse_point(&meta) => {
            return Err(path_invalid("refusing to remove reparse point"));
        }
        Ok(_) => {}
        Err(_) => return Err(path_invalid("failed to remove runtime staging file")),
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(path_invalid("failed to remove runtime staging file")),
    }
}

pub(crate) fn remove_empty_dir_nofollow(path: &Path) -> Result<(), PlatformError> {
    let path = validate_path(path)?;
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(meta) if is_reparse_point(&meta) => {
            return Err(path_invalid("refusing to remove reparse point"));
        }
        Ok(_) => {}
        Err(_) => return Err(path_invalid("failed to remove runtime staging directory")),
    }
    match fs::remove_dir(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(path_invalid("failed to remove runtime staging directory")),
    }
}
