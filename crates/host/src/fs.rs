//! Host filesystem primitives: private directories/ACLs, no-follow opens,
//! durable atomic replacement, non-overwriting publish, and positional reads.

use crate::path::{is_reparse_point, validate_host_path_syntax};
use std::fs::{self, File};
use std::io;
use std::path::Path;

/// Creates a directory with owner-private permissions (`0o700` on Unix;
/// protected owner/SYSTEM/Administrators DACL on Windows).
///
/// Rejects reparse points on the path or its existing ancestors.
pub fn create_dir_private(path: &Path) -> io::Result<()> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)?;
        set_private_dir_permissions(path)
    }

    #[cfg(windows)]
    {
        let io_path = extended_io_path(path)?;
        reject_reparse_components(&io_path)?;
        fs::create_dir(&io_path)?;
        let meta = fs::symlink_metadata(&io_path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "created directory is unexpectedly a reparse point",
            ));
        }
        windows_acl_impl::set_private_dacl(&io_path, true)
    }
}

/// Applies owner-private permissions to an existing regular file.
pub fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to change permissions on a symlink",
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[cfg(windows)]
    {
        let io_path = extended_io_path(path)?;
        windows_acl_impl::set_private_dacl(&io_path, false)
    }
}

/// Applies owner-private permissions to an existing directory.
pub fn set_private_dir_permissions(path: &Path) -> io::Result<()> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to change permissions on a symlink",
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }

    #[cfg(windows)]
    {
        let io_path = extended_io_path(path)?;
        windows_acl_impl::set_private_dacl(&io_path, true)
    }
}

/// Applies a Windows DACL granting `FILE_ALL_ACCESS` only to `service_account`,
/// `SYSTEM` (`S-1-5-18`), and `BUILTIN\Administrators` (`S-1-5-32-544`),
/// removing all other SIDs (including the caller's personal SID).
#[cfg(windows)]
pub fn set_service_account_permissions(
    path: &Path,
    service_account: &str,
    inheritable: bool,
) -> io::Result<()> {
    validate_host_path_syntax(path)?;
    if service_account.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service account name must not be empty",
        ));
    }
    let io_path = extended_io_path(path)?;
    windows_acl_impl::set_service_account_dacl(&io_path, service_account, inheritable)
}

/// Checks whether `path` has private permissions.
///
/// On Unix, verifies no group/other permission bits are set (`mode & 0o077 == 0`).
/// On Windows, verifies the DACL has no `AccessAllow` ACEs outside the current
/// user, `SYSTEM` (`S-1-5-18`), and `BUILTIN\Administrators` (`S-1-5-32-544`),
/// and that the current user retains access.
pub fn is_private_permissions(path: &Path) -> io::Result<bool> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to inspect permissions on a symlink",
            ));
        }
        Ok((meta.permissions().mode() & 0o077) == 0)
    }

    #[cfg(windows)]
    {
        let io_path = extended_io_path(path)?;
        windows_acl_impl::is_private_dacl(&io_path)
    }
}

/// Checks whether `path` has a Windows DACL restricted strictly to
/// `service_account`, `SYSTEM` (`S-1-5-18`), and `BUILTIN\Administrators`
/// (`S-1-5-32-544`), with `service_account` allowed, and verifies that the
/// caller is either `service_account` itself or an elevated Administrator.
#[cfg(windows)]
pub fn is_private_service_permissions(path: &Path, service_account: &str) -> io::Result<bool> {
    validate_host_path_syntax(path)?;
    if service_account.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service account name must not be empty",
        ));
    }
    let io_path = extended_io_path(path)?;
    windows_acl_impl::is_private_service_dacl(&io_path, service_account)
}

/// Opens a regular disk file without following symlinks or reparse points.
///
/// Applies owner-private permissions when creating a new file.
pub fn open_regular_nofollow(
    path: &Path,
    create: bool,
    write: bool,
    create_new: bool,
) -> io::Result<File> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let flags =
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::CLOEXEC.bits() as i32;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(write)
            .create(create && !create_new)
            .create_new(create_new)
            .mode(0o600)
            .custom_flags(flags)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        Ok(file)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u64 = 0x0400;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let io_path = extended_io_path(path)?;
        reject_reparse_components(&io_path)?;

        let (file, created) = if create_new {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(write)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&io_path)?;
            (file, true)
        } else if create {
            match fs::OpenOptions::new()
                .read(true)
                .write(write)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&io_path)
            {
                Ok(file) => (file, true),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let file = fs::OpenOptions::new()
                        .read(true)
                        .write(write)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&io_path)?;
                    (file, false)
                }
                Err(err) => return Err(err),
            }
        } else {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(write)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&io_path)?;
            (file, false)
        };

        let typ = winapi_util::file::typ(&file)?;
        if !typ.is_disk() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular disk file",
            ));
        }
        let info = winapi_util::file::information(&file)?;
        let attrs = info.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a reparse point",
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a directory, not a regular file",
            ));
        }

        if created {
            windows_acl_impl::set_private_dacl(&io_path, false)?;
        }

        Ok(file)
    }
}

/// Opens a directory without following symlinks or reparse points.
pub fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    validate_host_path_syntax(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let flags = rustix::fs::OFlags::DIRECTORY.bits() as i32
            | rustix::fs::OFlags::NOFOLLOW.bits() as i32
            | rustix::fs::OFlags::CLOEXEC.bits() as i32;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u64 = 0x0400;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let io_path = extended_io_path(path)?;
        reject_reparse_components(&io_path)?;

        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&io_path)?;
        let info = winapi_util::file::information(&file)?;
        let attrs = info.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory path is a reparse point",
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a directory",
            ));
        }
        Ok(file)
    }
}

/// Flushes directory metadata to durable storage.
///
/// On Unix, opens the directory without following symlinks and calls `sync_all`.
/// On Windows, verifies that `path` is a valid non-reparse directory (NTFS
/// does not expose a user-space directory `FlushFileBuffers` no-write contract).
pub fn sync_dir(path: &Path) -> io::Result<()> {
    let dir = open_dir_nofollow(path)?;

    #[cfg(unix)]
    {
        dir.sync_all()
    }

    #[cfg(windows)]
    {
        drop(dir);
        Ok(())
    }
}

/// Atomically replaces `final_path` with `temp_path` without ever deleting
/// `final_path` first.
///
/// On Windows, retries transient `ERROR_SHARING_VIOLATION` (32) and
/// `ERROR_ACCESS_DENIED` (5) errors with bounded backoff.
pub fn atomic_replace_file(temp_path: &Path, final_path: &Path) -> io::Result<()> {
    validate_host_path_syntax(temp_path)?;
    validate_host_path_syntax(final_path)?;

    #[cfg(unix)]
    {
        fs::rename(temp_path, final_path)
    }

    #[cfg(windows)]
    {
        use std::thread;
        use std::time::Duration;

        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const BACKOFF_MS: [u64; 5] = [10, 20, 40, 80, 160];

        let temp_io = extended_io_path(temp_path)?;
        let final_io = extended_io_path(final_path)?;

        let mut attempt = 0;
        loop {
            match fs::rename(&temp_io, &final_io) {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt < BACKOFF_MS.len()
                        && matches!(
                            err.raw_os_error(),
                            Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                        ) =>
                {
                    thread::sleep(Duration::from_millis(BACKOFF_MS[attempt]));
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Moves `temp_path` into `final_path` only if `final_path` does not exist.
///
/// Returns `ErrorKind::AlreadyExists` if `final_path` already exists.
pub fn publish_no_overwrite(temp_path: &Path, final_path: &Path) -> io::Result<()> {
    validate_host_path_syntax(temp_path)?;
    validate_host_path_syntax(final_path)?;

    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        match renameat_with(CWD, temp_path, CWD, final_path, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(
                rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::INVAL,
            ) => {
                fs::hard_link(temp_path, final_path)?;
                fs::remove_file(temp_path)
            }
            Err(err) => Err(err.into()),
        }
    }

    #[cfg(windows)]
    {
        let temp_io = extended_io_path(temp_path)?;
        let final_io = extended_io_path(final_path)?;
        fs::hard_link(&temp_io, &final_io)?;
        fs::remove_file(&temp_io)
    }
}

/// Reads bytes from `file` starting at `offset`.
///
/// Uses `FileExt::read_at` on Unix and `FileExt::seek_read` on Windows.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
}

/// Converts a Windows path at or above 240 UTF-16 code units to its verbatim
/// extended-length (`\\?\` or `\\?\UNC\`) form for Win32 filesystem APIs.
#[cfg(windows)]
pub fn extended_io_path(path: &Path) -> io::Result<std::path::PathBuf> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, PathBuf, Prefix};

    const MAX_STANDARD_PATH_UTF16: usize = 240;

    if path.as_os_str().encode_wide().count() < MAX_STANDARD_PATH_UTF16 {
        return Ok(path.to_path_buf());
    }

    let abs = std::path::absolute(path)?;
    let mut wide: Vec<u16> = Vec::with_capacity(abs.as_os_str().encode_wide().count() + 8);
    let push_normalized = |out: &mut Vec<u16>, s: &OsStr| {
        for u in s.encode_wide() {
            out.push(if u == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                u
            });
        }
    };

    match abs.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => {
                wide.extend(r"\\?\".encode_utf16());
                push_normalized(&mut wide, abs.as_os_str());
                Ok(PathBuf::from(OsString::from_wide(&wide)))
            }
            Prefix::UNC(server, share) => {
                wide.extend(r"\\?\UNC\".encode_utf16());
                push_normalized(&mut wide, server);
                wide.push(u16::from(b'\\'));
                push_normalized(&mut wide, share);
                for comp in abs.components().skip(1) {
                    if !matches!(comp, Component::RootDir) {
                        wide.push(u16::from(b'\\'));
                        push_normalized(&mut wide, comp.as_os_str());
                    }
                }
                Ok(PathBuf::from(OsString::from_wide(&wide)))
            }
            Prefix::Verbatim(_)
            | Prefix::VerbatimUNC(_, _)
            | Prefix::VerbatimDisk(_)
            | Prefix::DeviceNS(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "device namespace paths are not allowed",
            )),
        },
        _ => Ok(abs),
    }
}

#[cfg(windows)]
fn reject_reparse_components(path: &Path) -> io::Result<()> {
    use std::path::{Component, PathBuf};

    let mut current = PathBuf::new();
    for comp in path.components() {
        current.push(comp.as_os_str());
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if is_reparse_point(&meta) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path traverses a reparse point",
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(windows)]
mod windows_acl_impl {
    use crate::path::is_reparse_point;
    use std::collections::BTreeSet;
    use std::fs;
    use std::io;
    use std::path::Path;
    use windows_acl::acl::{ACL, AceType};
    use windows_acl::helper::{name_to_sid, sid_to_string, string_to_sid};

    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const SYSTEM_SID: &str = "S-1-5-18";
    const ADMINS_SID: &str = "S-1-5-32-544";

    fn path_utf8(path: &Path) -> io::Result<&str> {
        path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must be valid UTF-8 to manage Windows ACLs",
            )
        })
    }

    fn current_user_sid() -> io::Result<(Vec<u8>, String)> {
        // Resolve from the process token rather than `GetUserNameW`, which
        // fails for virtual service accounts such as `NT SERVICE\OpenCompute`.
        let sid_str = win_custody::current_user_sid_string()?;
        let sid = parse_sid(&sid_str)?;
        Ok((sid, sid_str))
    }

    fn resolve_account_sid(account: &str) -> io::Result<(Vec<u8>, String)> {
        let mut sid = name_to_sid(account, None).map_err(|code| {
            let msg = format!("failed to resolve SID for account {account} (error {code})");
            if code == 0 || code == 1332 {
                io::Error::new(io::ErrorKind::NotFound, msg)
            } else {
                io::Error::other(msg)
            }
        })?;
        let sid_str = sid_to_string(sid.as_mut_ptr().cast()).map_err(|code| {
            io::Error::other(format!(
                "failed to format SID for account {account} (error {code})"
            ))
        })?;
        Ok((sid, sid_str))
    }

    fn parse_sid(sid_str: &str) -> io::Result<Vec<u8>> {
        string_to_sid(sid_str).map_err(|code| {
            io::Error::other(format!("failed to parse SID {sid_str} (error {code})"))
        })
    }

    pub(super) fn set_private_dacl(path: &Path, inheritable: bool) -> io::Result<()> {
        let (mut user_sid, user_sid_str) = current_user_sid()?;
        set_allowed_dacl(path, &mut user_sid, &user_sid_str, inheritable)
    }

    pub(super) fn set_service_account_dacl(
        path: &Path,
        service_account: &str,
        inheritable: bool,
    ) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to modify ACL on a reparse point",
            ));
        }
        let (mut service_sid, service_sid_str) = resolve_account_sid(service_account)?;
        set_allowed_dacl(path, &mut service_sid, &service_sid_str, inheritable)
    }

    fn set_allowed_dacl(
        path: &Path,
        owner_sid: &mut [u8],
        owner_sid_str: &str,
        inheritable: bool,
    ) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to modify ACL on a reparse point",
            ));
        }

        let path_str = path_utf8(path)?;
        let mut system_sid = parse_sid(SYSTEM_SID)?;
        let mut admins_sid = parse_sid(ADMINS_SID)?;

        let mut acl = ACL::from_file_path(path_str, false)
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;

        // Grant allowed principals before removing any existing ACEs so the
        // target principal / administrators never get locked out on failure.
        for sid in [
            owner_sid,
            system_sid.as_mut_slice(),
            admins_sid.as_mut_slice(),
        ] {
            acl.allow(sid.as_mut_ptr().cast(), inheritable, FILE_ALL_ACCESS)
                .map_err(|code| io::Error::from_raw_os_error(code as i32))?;
        }

        // Collect foreign SID strings first; never read `entry.sid` directly
        // because windows-acl 0.3.0 leaves that Vec's length at 0.
        let entries = acl
            .all()
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;
        let mut foreign_sids = BTreeSet::new();
        for entry in entries {
            if !entry.string_sid.is_empty()
                && entry.string_sid != owner_sid_str
                && entry.string_sid != SYSTEM_SID
                && entry.string_sid != ADMINS_SID
            {
                foreign_sids.insert(entry.string_sid);
            }
        }

        for sid_str in foreign_sids {
            let mut sid_bytes = parse_sid(&sid_str)?;
            acl.remove(sid_bytes.as_mut_ptr().cast(), None, None)
                .map_err(|code| io::Error::from_raw_os_error(code as i32))?;
        }

        Ok(())
    }

    pub(super) fn is_private_dacl(path: &Path) -> io::Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to inspect ACL on a reparse point",
            ));
        }

        let path_str = path_utf8(path)?;
        let (_, user_sid_str) = current_user_sid()?;
        let acl = ACL::from_file_path(path_str, false)
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;
        let entries = acl
            .all()
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;

        let mut has_current_user_allow = false;
        for entry in entries {
            if entry.entry_type != AceType::AccessAllow {
                continue;
            }
            if entry.string_sid == user_sid_str {
                has_current_user_allow = true;
            } else if entry.string_sid != SYSTEM_SID && entry.string_sid != ADMINS_SID {
                return Ok(false);
            }
        }
        Ok(has_current_user_allow)
    }

    pub(super) fn is_private_service_dacl(path: &Path, service_account: &str) -> io::Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        if is_reparse_point(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to inspect ACL on a reparse point",
            ));
        }

        let path_str = path_utf8(path)?;
        let (_, user_sid_str) = current_user_sid()?;
        let (_, service_sid_str) = resolve_account_sid(service_account)?;
        let acl = ACL::from_file_path(path_str, false)
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;
        let entries = acl
            .all()
            .map_err(|code| io::Error::from_raw_os_error(code as i32))?;

        let mut has_service_allow = false;
        for entry in entries {
            if entry.entry_type != AceType::AccessAllow {
                continue;
            }
            if entry.string_sid == service_sid_str {
                has_service_allow = true;
            } else if entry.string_sid != SYSTEM_SID && entry.string_sid != ADMINS_SID {
                return Ok(false);
            }
        }
        Ok(has_service_allow
            && (user_sid_str == service_sid_str || crate::is_elevated().unwrap_or(false)))
    }
}
