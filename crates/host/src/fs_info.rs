//! Filesystem free/total space queries and best-effort durability classification.

use std::io;
use std::path::Path;

/// Best-effort classification of the backing filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemDurability {
    /// Local disk that appears suitable for advisory locks and fsync.
    ApparentlyLocal,
    /// Network or remote filesystem where lock and durability semantics are weaker.
    NetworkOrRemote,
    /// Classification failed or the path was inaccessible; must not be treated as safe.
    Unclassified,
}

/// Returns `(available_bytes, total_bytes)` for the filesystem containing `path`.
pub fn filesystem_space(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path)?;
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize
        } else {
            stat.f_bsize
        };
        let available = stat.f_bavail.saturating_mul(block_size);
        let total = stat.f_blocks.saturating_mul(block_size);
        Ok((available, total))
    }

    #[cfg(windows)]
    {
        let stats = fs4::statvfs(path)?;
        Ok((stats.available_space(), stats.total_space()))
    }
}

/// Classifies the backing filesystem durability for `path`.
///
/// On Windows (without `unsafe` Win32 calls), classifies `\\server\share` and
/// `\\?\UNC\...` paths as [`FilesystemDurability::NetworkOrRemote`],
/// inaccessible paths as [`FilesystemDurability::Unclassified`], and accessible
/// local drive paths as [`FilesystemDurability::ApparentlyLocal`].
#[must_use]
pub fn classify_durability(path: &Path) -> FilesystemDurability {
    #[cfg(unix)]
    {
        match rustix::fs::statfs(path) {
            Ok(stat) => classify_unix_statfs(&stat),
            Err(_) => FilesystemDurability::Unclassified,
        }
    }

    #[cfg(windows)]
    {
        classify_windows_durability(path)
    }
}

#[cfg(windows)]
fn classify_windows_durability(path: &Path) -> FilesystemDurability {
    use std::fs;
    use std::path::{Component, Prefix};

    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => {
                return FilesystemDurability::NetworkOrRemote;
            }
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                return if fs::symlink_metadata(path).is_ok() {
                    FilesystemDurability::ApparentlyLocal
                } else {
                    FilesystemDurability::Unclassified
                };
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) => {
                return FilesystemDurability::Unclassified;
            }
        }
    }

    if fs::symlink_metadata(path).is_err() {
        return FilesystemDurability::Unclassified;
    }

    let Ok(cwd) = std::env::current_dir() else {
        return FilesystemDurability::Unclassified;
    };
    match cwd.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => FilesystemDurability::NetworkOrRemote,
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => FilesystemDurability::ApparentlyLocal,
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) => FilesystemDurability::Unclassified,
        },
        _ => FilesystemDurability::Unclassified,
    }
}

#[cfg(unix)]
fn classify_unix_statfs(stat: &rustix::fs::StatFs) -> FilesystemDurability {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // Common Linux filesystem magic constants from <linux/magic.h>.
        const NFS_SUPER_MAGIC: u64 = 0x6969;
        const SMB_SUPER_MAGIC: u64 = 0x517B;
        const CIFS_SUPER_MAGIC: u64 = 0xFF53_4D42;
        const SMB2_SUPER_MAGIC: u64 = 0xFE53_4D42;
        const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
        const V9FS_MAGIC: u64 = 0x0102_1997;
        const AFS_SUPER_MAGIC: u64 = 0x5346_414F;
        const CEPH_SUPER_MAGIC: u64 = 0x00C3_6400;
        const EXT4_SUPER_MAGIC: u64 = 0xEF53;
        const XFS_SUPER_MAGIC: u64 = 0x5846_5342;
        const BTRFS_SUPER_MAGIC: u64 = 0x9123_683E;
        const TMPFS_MAGIC: u64 = 0x0102_1994;
        const APFS_MAGIC: u64 = 0x4253_5041;
        const ZFS_MAGIC: u64 = 0x2FC1_2FC1;
        const OVERLAYFS_SUPER_MAGIC: u64 = 0x794C_7630;
        const F2FS_SUPER_MAGIC: u64 = 0xF2F5_2010;

        match u64::try_from(stat.f_type).unwrap_or(0) {
            NFS_SUPER_MAGIC | SMB_SUPER_MAGIC | CIFS_SUPER_MAGIC | SMB2_SUPER_MAGIC
            | FUSE_SUPER_MAGIC | V9FS_MAGIC | AFS_SUPER_MAGIC | CEPH_SUPER_MAGIC => {
                FilesystemDurability::NetworkOrRemote
            }
            EXT4_SUPER_MAGIC
            | XFS_SUPER_MAGIC
            | BTRFS_SUPER_MAGIC
            | TMPFS_MAGIC
            | APFS_MAGIC
            | ZFS_MAGIC
            | OVERLAYFS_SUPER_MAGIC
            | F2FS_SUPER_MAGIC => FilesystemDurability::ApparentlyLocal,
            _ => FilesystemDurability::Unclassified,
        }
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        classify_fstypename(&stat.f_fstypename)
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        let _ = stat;
        FilesystemDurability::Unclassified
    }
}

#[cfg(any(
    test,
    all(
        unix,
        any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )
    )
))]
fn classify_fstypename(raw: &[std::ffi::c_char]) -> FilesystemDurability {
    let mut bytes = Vec::with_capacity(raw.len());
    for &ch in raw {
        if ch == 0 {
            break;
        }
        let Ok(byte) = u8::try_from(ch) else {
            return FilesystemDurability::Unclassified;
        };
        bytes.push(byte);
    }
    let Ok(name) = std::str::from_utf8(&bytes) else {
        return FilesystemDurability::Unclassified;
    };
    match name.to_ascii_lowercase().as_str() {
        "apfs" | "hfs" | "ufs" | "tmpfs" => FilesystemDurability::ApparentlyLocal,
        "nfs" | "smbfs" | "afpfs" | "webdav" | "osxfuse" | "macfuse" | "fuse" | "fusefs"
        | "acfs" | "lifs" | "cifs" | "autofs" | "vmhgfs" | "virtiofs" => {
            FilesystemDurability::NetworkOrRemote
        }
        _ => FilesystemDurability::Unclassified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c_chars(value: &str) -> Vec<std::ffi::c_char> {
        let mut chars: Vec<std::ffi::c_char> = value.bytes().map(|b| b as _).collect();
        chars.push(0);
        chars
    }

    #[test]
    fn classify_fstypename_maps_local_remote_and_empty_names() {
        for local in ["apfs", "hfs", "APFS", "ufs", "tmpfs"] {
            assert_eq!(
                classify_fstypename(&c_chars(local)),
                FilesystemDurability::ApparentlyLocal,
                "{local}"
            );
        }
        for remote in [
            "nfs", "smbfs", "afpfs", "macfuse", "webdav", "cifs", "autofs", "vmhgfs", "virtiofs",
        ] {
            assert_eq!(
                classify_fstypename(&c_chars(remote)),
                FilesystemDurability::NetworkOrRemote,
                "{remote}"
            );
        }
        assert_eq!(
            classify_fstypename(&[0]),
            FilesystemDurability::Unclassified
        );
        #[cfg(target_os = "macos")]
        {
            let temp = tempfile::tempdir().unwrap();
            assert_eq!(
                classify_durability(temp.path()),
                FilesystemDurability::ApparentlyLocal
            );
        }
    }
}
