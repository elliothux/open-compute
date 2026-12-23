//! Host path syntax validation, reparse-point detection, and file identity helpers.

use std::fs::{self, File};
use std::io;
use std::path::Path;

/// Validates host path syntax without touching the filesystem.
///
/// On Windows, rejects NUL bytes, drive-relative paths (`C:foo`), root-relative
/// paths (`\foo`), device namespaces (`\\.\`, `\\?\`), alternate data streams
/// (`:` after a drive prefix), reserved DOS device names (`CON`, `PRN`, `AUX`,
/// `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, with or without extensions), and
/// trailing dots or ASCII spaces in path components. Preserves original case.
///
/// On Unix, rejects NUL bytes.
pub fn validate_host_path_syntax(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if path.as_os_str().as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL byte",
            ));
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        validate_windows_path_syntax(path)
    }
}

/// Returns `true` when `meta` describes a symlink or (on Windows) any reparse point.
#[must_use]
pub fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.file_type().is_symlink()
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
}

/// Returns a stable `(volume_id, file_id)` pair for an open file handle.
///
/// Uses `(dev, ino)` on Unix and `(volume_serial_number, file_index)` on Windows.
pub fn file_identity(file: &File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        Ok((info.volume_serial_number(), info.file_index()))
    }
}

/// Returns the hard-link count for an open file handle.
pub fn file_link_count(file: &File) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink())
    }

    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        Ok(info.number_of_links())
    }
}

/// Returns the hard-link count for the entry at `path` without following a
/// final symlink or reparse point.
pub fn path_link_count(path: &Path) -> io::Result<u64> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::symlink_metadata(path)?.nlink())
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;

        let io_path = crate::fs::extended_io_path(path)?;
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&io_path)?;
        file_link_count(&file)
    }
}

#[cfg(windows)]
fn validate_windows_path_syntax(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL byte",
        ));
    }

    // Reject raw device namespace prefixes even with forward or mixed slashes.
    if wide.len() >= 4
        && is_win_sep(wide[0])
        && is_win_sep(wide[1])
        && (wide[2] == u16::from(b'.') || wide[2] == u16::from(b'?'))
        && is_win_sep(wide[3])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "device namespace paths are not allowed",
        ));
    }

    let mut components = path.components();
    let first = components.next();
    if let Some(first_comp) = first {
        match first_comp {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Verbatim(_)
                | Prefix::VerbatimUNC(_, _)
                | Prefix::VerbatimDisk(_)
                | Prefix::DeviceNS(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "device namespace paths are not allowed",
                    ));
                }
                Prefix::Disk(_) => {
                    if !matches!(components.next(), Some(Component::RootDir)) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "drive-relative paths are not allowed",
                        ));
                    }
                }
                Prefix::UNC(_, _) => {
                    // Consume optional RootDir following UNC prefix.
                    if matches!(components.clone().next(), Some(Component::RootDir)) {
                        let _ = components.next();
                    }
                }
            },
            Component::RootDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "root-relative paths without a drive prefix are not allowed",
                ));
            }
            Component::Normal(name) => validate_windows_component(name)?,
            Component::CurDir | Component::ParentDir => {}
        }
    }

    for comp in components {
        if let Component::Normal(name) = comp {
            validate_windows_component(name)?;
        }
    }

    Ok(())
}

#[cfg(windows)]
fn is_win_sep(unit: u16) -> bool {
    unit == u16::from(b'\\') || unit == u16::from(b'/')
}

#[cfg(windows)]
fn validate_windows_component(name: &std::ffi::OsStr) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = name.encode_wide().collect();
    if wide.is_empty() {
        return Ok(());
    }

    // Alternate data streams (`file.txt:stream`).
    if wide.contains(&u16::from(b':')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "alternate data streams are not allowed",
        ));
    }

    // Trailing dots or ASCII spaces are silently stripped by Win32 normalization.
    let last = wide[wide.len() - 1];
    if last == u16::from(b'.') || last == u16::from(b' ') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component must not end with a dot or space",
        ));
    }

    // Reserved DOS device names (with or without extensions, case-insensitive).
    let stem_end = wide
        .iter()
        .position(|&u| u == u16::from(b'.'))
        .unwrap_or(wide.len());
    let mut stem = &wide[..stem_end];
    while let Some(&last_unit) = stem.last() {
        if last_unit == u16::from(b' ') {
            stem = &stem[..stem.len() - 1];
        } else {
            break;
        }
    }

    if is_reserved_windows_device_stem(stem) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved Windows device name is not allowed",
        ));
    }

    Ok(())
}

#[cfg(windows)]
fn is_reserved_windows_device_stem(stem: &[u16]) -> bool {
    if stem.len() == 3 {
        let b = [
            ascii_upper(stem[0]),
            ascii_upper(stem[1]),
            ascii_upper(stem[2]),
        ];
        return matches!(
            b,
            [b'C', b'O', b'N'] | [b'P', b'R', b'N'] | [b'A', b'U', b'X'] | [b'N', b'U', b'L']
        );
    }
    if stem.len() == 4 {
        let b = [
            ascii_upper(stem[0]),
            ascii_upper(stem[1]),
            ascii_upper(stem[2]),
            ascii_upper(stem[3]),
        ];
        let is_com = b[0] == b'C' && b[1] == b'O' && b[2] == b'M';
        let is_lpt = b[0] == b'L' && b[1] == b'P' && b[2] == b'T';
        return (is_com || is_lpt) && (b'1'..=b'9').contains(&b[3]);
    }
    false
}

#[cfg(windows)]
fn ascii_upper(unit: u16) -> u8 {
    match u8::try_from(unit) {
        Ok(b) => b.to_ascii_uppercase(),
        Err(_) => 0,
    }
}
