use super::*;

#[cfg(unix)]
pub(super) type DirHandle = OwnedFd;
#[cfg(unix)]
pub(super) struct LockHandle(File);

#[cfg(unix)]
impl Drop for LockHandle {
    fn drop(&mut self) {
        // Release the open-file-description flock before close so a sibling thread's
        // transient fork/posix_spawn fd copy cannot keep the directory locked past drop.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

#[cfg(windows)]
#[derive(Clone, Debug)]
pub(super) struct DirAnchor {
    pub(super) path: PathBuf,
    identity: (u64, u64),
}

#[cfg(windows)]
pub(super) type DirHandle = DirAnchor;
#[cfg(windows)]
pub(super) type LockHandle = open_compute_host::FileLock;

pub(super) fn key_lock_index(key: &ObjectKey) -> usize {
    usize::from(Sha256::digest(key.as_str().as_bytes())[0]) % 64
}

pub(super) fn write_json_create(
    parent: &DirHandle,
    name: &str,
    value: &impl Serialize,
) -> Result<(), BackendError> {
    let bytes = serde_json::to_vec(value).map_err(|_| BackendError::Corrupt)?;
    let mut file = create_regular(parent, name)?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| BackendError::Unavailable)
}

pub(super) fn write_json_replace(
    parent: &DirHandle,
    name: &str,
    value: &impl Serialize,
) -> Result<(), BackendError> {
    let bytes = serde_json::to_vec(value).map_err(|_| BackendError::Corrupt)?;
    if bytes.len() > HEADER_BYTES {
        return Err(BackendError::Corrupt);
    }
    let partial = format!(".partial-{}", uuid::Uuid::now_v7());
    let mut guard = PartialGuard::new(dup_dir(parent)?, partial.clone());
    let mut file = create_regular(parent, &partial)?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| BackendError::Unavailable)?;
    drop(file);
    rename_replace(parent, partial.as_str(), parent, name)?;
    guard.persist = true;
    sync_dir_handle(parent)
}

#[cfg(windows)]
pub(super) fn open_anchor(path: &Path) -> Result<DirAnchor, BackendError> {
    open_compute_host::validate_host_path_syntax(path).map_err(|_| BackendError::Corrupt)?;
    let file = open_compute_host::open_dir_nofollow(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotFound
        } else if err.kind() == std::io::ErrorKind::InvalidInput {
            BackendError::Corrupt
        } else {
            BackendError::Unavailable
        }
    })?;
    let identity = open_compute_host::file_identity(&file).map_err(|_| BackendError::Corrupt)?;
    Ok(DirAnchor {
        path: path.to_path_buf(),
        identity,
    })
}

#[cfg(windows)]
pub(super) fn verify_anchor(anchor: &DirAnchor) -> Result<File, BackendError> {
    let file = open_compute_host::open_dir_nofollow(&anchor.path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotFound
        } else {
            BackendError::Corrupt
        }
    })?;
    let identity = open_compute_host::file_identity(&file).map_err(|_| BackendError::Corrupt)?;
    if identity != anchor.identity {
        return Err(BackendError::Corrupt);
    }
    Ok(file)
}

#[cfg(windows)]
fn child_path(parent: &DirAnchor, name: &OsStr) -> Result<PathBuf, BackendError> {
    let name_str = name.to_str().ok_or(BackendError::Corrupt)?;
    if name_str.is_empty()
        || name_str == "."
        || name_str == ".."
        || name_str.contains(['/', '\\', '\0'])
    {
        return Err(BackendError::Corrupt);
    }
    open_compute_host::validate_host_path_syntax(Path::new(name_str))
        .map_err(|_| BackendError::Corrupt)?;
    Ok(parent.path.join(name))
}

#[cfg(unix)]
pub(super) fn create_regular(parent: &OwnedFd, name: &str) -> Result<File, BackendError> {
    openat(
        parent,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map(File::from)
    .map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn create_regular(parent: &DirAnchor, name: &str) -> Result<File, BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    open_compute_host::open_regular_nofollow(&path, true, true, true)
        .map_err(|_| BackendError::Unavailable)
}

#[cfg(unix)]
pub(super) fn open_regular(parent: &OwnedFd, name: &str) -> Result<File, BackendError> {
    let fd = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::NOENT {
            BackendError::NotFound
        } else if error == rustix::io::Errno::LOOP
            || error == rustix::io::Errno::NOTDIR
            || statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                rustix::fs::FileType::from_raw_mode(stat.st_mode)
                    != rustix::fs::FileType::RegularFile
            })
        {
            BackendError::Corrupt
        } else {
            BackendError::Unavailable
        }
    })?;
    let file = File::from(fd);
    validate_regular(&file, None)?;
    Ok(file)
}

#[cfg(windows)]
pub(super) fn open_regular(parent: &DirAnchor, name: &str) -> Result<File, BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    let file =
        open_compute_host::open_regular_nofollow(&path, false, false, false).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                BackendError::NotFound
            } else if error.kind() == std::io::ErrorKind::InvalidInput
                || open_compute_host::extended_io_path(&path)
                    .and_then(std::fs::symlink_metadata)
                    .is_ok_and(|meta| {
                        open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_file()
                    })
            {
                BackendError::Corrupt
            } else {
                BackendError::Unavailable
            }
        })?;
    validate_regular(&file, None)?;
    Ok(file)
}

#[cfg(unix)]
pub(super) fn validate_regular(
    file: &File,
    expected_size: Option<u64>,
) -> Result<(), BackendError> {
    let stat = fstat(file).map_err(|_| BackendError::Unavailable)?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile
        || expected_size.is_some_and(|expected| stat.st_size as u64 != expected)
    {
        return Err(BackendError::Corrupt);
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_regular(
    file: &File,
    expected_size: Option<u64>,
) -> Result<(), BackendError> {
    let meta = file.metadata().map_err(|_| BackendError::Unavailable)?;
    if !meta.file_type().is_file()
        || open_compute_host::is_reparse_point(&meta)
        || expected_size.is_some_and(|expected| meta.len() != expected)
    {
        return Err(BackendError::Corrupt);
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn regular_size(file: &File) -> Result<u64, BackendError> {
    let stat = fstat(file).map_err(|_| BackendError::Unavailable)?;
    u64::try_from(stat.st_size).map_err(|_| BackendError::Corrupt)
}

#[cfg(windows)]
pub(super) fn regular_size(file: &File) -> Result<u64, BackendError> {
    Ok(file
        .metadata()
        .map_err(|_| BackendError::Unavailable)?
        .len())
}

#[cfg(unix)]
pub(super) fn regular_modified_ms(file: &File) -> Result<i128, BackendError> {
    let stat = fstat(file).map_err(|_| BackendError::Unavailable)?;
    Ok(i128::from(stat.st_mtime) * 1_000 + i128::from(stat.st_mtime_nsec) / 1_000_000)
}

#[cfg(windows)]
pub(super) fn regular_modified_ms(file: &File) -> Result<i128, BackendError> {
    let modified = file
        .metadata()
        .and_then(|meta| meta.modified())
        .map_err(|_| BackendError::Unavailable)?;
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(dur) => i128::try_from(dur.as_millis()).map_err(|_| BackendError::Corrupt),
        Err(err) => i128::try_from(err.duration().as_millis())
            .map(|ms| -ms)
            .map_err(|_| BackendError::Corrupt),
    }
}

#[cfg(unix)]
pub(super) fn validate_dir(fd: &OwnedFd) -> Result<(), BackendError> {
    let stat = fstat(fd).map_err(|_| BackendError::Unavailable)?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Directory {
        return Err(BackendError::Corrupt);
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_dir(anchor: &DirAnchor) -> Result<(), BackendError> {
    verify_anchor(anchor).map(|_| ())
}

#[cfg(unix)]
pub(super) fn create_dir_exact(parent: &OwnedFd, name: &str) -> Result<(), BackendError> {
    mkdirat(parent, name, Mode::RWXU).map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn create_dir_exact(parent: &DirAnchor, name: &str) -> Result<(), BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    open_compute_host::create_dir_private(&path).map_err(|_| BackendError::Unavailable)
}

#[cfg(unix)]
pub(super) fn ensure_dir(parent: &OwnedFd, name: &str) -> Result<(), BackendError> {
    let created = match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => true,
        Err(error) if error == rustix::io::Errno::EXIST => false,
        Err(_) => return Err(BackendError::Unavailable),
    };
    let child = open_child_dir(parent, name)?;
    if created {
        fchmod(&child, Mode::RWXU).map_err(|_| BackendError::Unavailable)?;
    }
    validate_dir(&child)
}

#[cfg(windows)]
pub(super) fn ensure_dir(parent: &DirAnchor, name: &str) -> Result<(), BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    match open_compute_host::create_dir_private(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(BackendError::Unavailable),
    }
    let child = open_child_dir(parent, name)?;
    validate_dir(&child)
}

#[cfg(unix)]
pub(super) fn open_child_dir<P: rustix::path::Arg>(
    parent: &OwnedFd,
    name: P,
) -> Result<OwnedFd, BackendError> {
    let fd = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::NOENT {
            BackendError::NotFound
        } else if error == rustix::io::Errno::LOOP || error == rustix::io::Errno::NOTDIR {
            BackendError::Corrupt
        } else {
            BackendError::Unavailable
        }
    })?;
    validate_dir(&fd)?;
    Ok(fd)
}

#[cfg(windows)]
pub(super) fn open_child_dir(
    parent: &DirAnchor,
    name: impl AsRef<OsStr>,
) -> Result<DirAnchor, BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, name.as_ref())?;
    open_anchor(&path)
}

#[cfg(unix)]
pub(super) fn dir_names(directory: &OwnedFd) -> Result<Vec<OsString>, BackendError> {
    let entries = rustix::fs::Dir::read_from(directory).map_err(|_| BackendError::Unavailable)?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| BackendError::Unavailable)?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            if names.len() >= MAX_SCAN_ENTRIES {
                return Err(BackendError::Capacity);
            }
            names.push(OsString::from_vec(bytes.to_vec()));
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(windows)]
pub(super) fn dir_names(directory: &DirAnchor) -> Result<Vec<OsString>, BackendError> {
    verify_anchor(directory)?;
    let io_path = open_compute_host::extended_io_path(&directory.path)
        .map_err(|_| BackendError::Unavailable)?;
    let entries = std::fs::read_dir(io_path).map_err(|_| BackendError::Unavailable)?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| BackendError::Unavailable)?;
        let name = entry.file_name();
        if name != OsStr::new(".") && name != OsStr::new("..") {
            if names.len() >= MAX_SCAN_ENTRIES {
                return Err(BackendError::Capacity);
            }
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(unix)]
pub(super) fn dup_dir(fd: &OwnedFd) -> Result<OwnedFd, BackendError> {
    rustix::io::dup(fd).map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn dup_dir(anchor: &DirAnchor) -> Result<DirAnchor, BackendError> {
    Ok(anchor.clone())
}

#[cfg(unix)]
pub(super) fn sync_dir_handle(dir: &OwnedFd) -> Result<(), BackendError> {
    fsync(dir.as_fd()).map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn sync_dir_handle(dir: &DirAnchor) -> Result<(), BackendError> {
    verify_anchor(dir)?;
    open_compute_host::sync_dir(&dir.path).map_err(|_| BackendError::Unavailable)
}

#[cfg(unix)]
pub(super) fn rename_replace(
    from_dir: &OwnedFd,
    from: &str,
    to_dir: &OwnedFd,
    to: &str,
) -> Result<(), BackendError> {
    renameat(from_dir, from, to_dir, to).map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn rename_replace(
    from_dir: &DirAnchor,
    from: &str,
    to_dir: &DirAnchor,
    to: &str,
) -> Result<(), BackendError> {
    verify_anchor(from_dir)?;
    verify_anchor(to_dir)?;
    let from_path = child_path(from_dir, OsStr::new(from))?;
    let to_path = child_path(to_dir, OsStr::new(to))?;
    open_compute_host::atomic_replace_file(&from_path, &to_path)
        .map_err(|_| BackendError::Unavailable)
}

#[cfg(unix)]
pub(super) fn rename_no_overwrite(
    from_dir: &OwnedFd,
    from: &str,
    to_dir: &OwnedFd,
    to: &str,
) -> Result<(), BackendError> {
    renameat_with(from_dir, from, to_dir, to, RenameFlags::NOREPLACE).map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            BackendError::PreconditionFailed
        } else {
            BackendError::Unavailable
        }
    })
}

#[cfg(windows)]
pub(super) fn rename_no_overwrite(
    from_dir: &DirAnchor,
    from: &str,
    to_dir: &DirAnchor,
    to: &str,
) -> Result<(), BackendError> {
    verify_anchor(from_dir)?;
    verify_anchor(to_dir)?;
    let from_path = child_path(from_dir, OsStr::new(from))?;
    let to_path = child_path(to_dir, OsStr::new(to))?;
    open_compute_host::publish_no_overwrite(&from_path, &to_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            BackendError::PreconditionFailed
        } else {
            BackendError::Unavailable
        }
    })
}

#[cfg(unix)]
pub(super) fn unlink_file(parent: &OwnedFd, name: &str) -> Result<(), BackendError> {
    unlinkat(parent, name, AtFlags::empty()).map_err(|error| {
        if error == rustix::io::Errno::NOENT {
            BackendError::NotFound
        } else {
            BackendError::Unavailable
        }
    })
}

#[cfg(windows)]
pub(super) fn unlink_file(parent: &DirAnchor, name: &str) -> Result<(), BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    let io_path =
        open_compute_host::extended_io_path(&path).map_err(|_| BackendError::Unavailable)?;
    let meta = match std::fs::symlink_metadata(&io_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BackendError::NotFound);
        }
        Err(_) => return Err(BackendError::Unavailable),
    };
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_file() {
        return Err(BackendError::Corrupt);
    }
    std::fs::remove_file(&io_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotFound
        } else {
            BackendError::Unavailable
        }
    })
}

#[cfg(unix)]
pub(super) fn unlink_dir(parent: &OwnedFd, name: &str) -> Result<(), BackendError> {
    unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|_| BackendError::Unavailable)
}

#[cfg(windows)]
pub(super) fn unlink_dir(parent: &DirAnchor, name: &str) -> Result<(), BackendError> {
    verify_anchor(parent)?;
    let path = child_path(parent, OsStr::new(name))?;
    let io_path =
        open_compute_host::extended_io_path(&path).map_err(|_| BackendError::Unavailable)?;
    let meta = std::fs::symlink_metadata(&io_path).map_err(|_| BackendError::Unavailable)?;
    if open_compute_host::is_reparse_point(&meta) || !meta.file_type().is_dir() {
        return Err(BackendError::Corrupt);
    }
    std::fs::remove_dir(&io_path).map_err(|_| BackendError::Unavailable)
}

#[cfg(unix)]
pub(super) fn open_lock_handle(root: &OwnedFd, name: &str) -> Result<LockHandle, PlatformError> {
    let lock_fd = openat(
        root,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| platform_unavailable())?;
    let lock_file = File::from(lock_fd);
    validate_regular(&lock_file, None).map_err(platform_integrity)?;
    flock(&lock_file, FlockOperation::NonBlockingLockExclusive).map_err(|_| {
        PlatformError::new(
            ErrorCode::DataDirInUse,
            "local object authority is already owned by another process",
        )
    })?;
    Ok(LockHandle(lock_file))
}

#[cfg(windows)]
pub(super) fn open_lock_handle(root: &DirAnchor, name: &str) -> Result<LockHandle, PlatformError> {
    verify_anchor(root).map_err(platform_integrity)?;
    let path = child_path(root, OsStr::new(name)).map_err(platform_integrity)?;
    let file = open_compute_host::open_regular_nofollow(&path, true, true, false)
        .map_err(|_| platform_unavailable())?;
    validate_regular(&file, None).map_err(platform_integrity)?;
    open_compute_host::try_lock_exclusive(file)
        .map_err(|_| platform_unavailable())?
        .ok_or_else(|| {
            PlatformError::new(
                ErrorCode::DataDirInUse,
                "local object authority is already owned by another process",
            )
        })
}

#[cfg(unix)]
pub(super) fn available_space(root: &OwnedFd) -> Result<u64, BackendError> {
    let stat = rustix::fs::fstatvfs(root).map_err(|_| BackendError::Unavailable)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(windows)]
pub(super) fn available_space(root: &DirAnchor) -> Result<u64, BackendError> {
    verify_anchor(root)?;
    let (available, _total) =
        open_compute_host::filesystem_space(&root.path).map_err(|_| BackendError::Unavailable)?;
    Ok(available)
}

pub(super) struct PartialGuard {
    parent: DirHandle,
    name: String,
    pub(super) persist: bool,
}

impl PartialGuard {
    pub(super) fn new(parent: DirHandle, name: String) -> Self {
        Self {
            parent,
            name,
            persist: false,
        }
    }
}

impl Drop for PartialGuard {
    fn drop(&mut self) {
        if !self.persist {
            let _ = unlink_file(&self.parent, self.name.as_str());
        }
    }
}

pub(super) fn platform_integrity(_error: BackendError) -> PlatformError {
    PlatformError::new(
        ErrorCode::ObjectStorageIntegrityError,
        "local object authority failed integrity validation",
    )
}

pub(super) fn platform_unavailable() -> PlatformError {
    PlatformError::new(
        ErrorCode::ObjectStorageUnavailable,
        "object storage authority is unavailable",
    )
}

#[cfg(unix)]
pub(super) fn require_local_filesystem(fd: &impl rustix::fd::AsFd) -> Result<(), PlatformError> {
    let stat = rustix::fs::fstatfs(fd).map_err(|_| platform_unavailable())?;
    if filesystem_is_network_or_unknown(&stat) {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "local object authority requires a classified local filesystem",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn require_local_filesystem(root: &DirAnchor) -> Result<(), PlatformError> {
    verify_anchor(root).map_err(platform_integrity)?;
    if open_compute_host::classify_durability(&root.path)
        != open_compute_host::FilesystemDurability::ApparentlyLocal
    {
        return Err(PlatformError::new(
            ErrorCode::ConfigInvalid,
            "local object authority requires a classified local filesystem",
        ));
    }
    Ok(())
}

#[cfg(all(unix, target_os = "linux"))]
pub(super) fn filesystem_is_network_or_unknown(stat: &rustix::fs::StatFs) -> bool {
    const NFS: i64 = 0x6969;
    const CIFS: i64 = 0xFF5_34D42;
    const SMB: i64 = 0x517B;
    const FUSE: i64 = 0x6573_5546;
    const AFS: i64 = 0x5346_414F;
    matches!(stat.f_type, NFS | CIFS | SMB | FUSE | AFS)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn filesystem_is_network_or_unknown(stat: &rustix::fs::StatFs) -> bool {
    let raw = stat.f_fstypename;
    let bytes: Vec<u8> = raw
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .map(|byte| byte as u8)
        .collect();
    let name = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
    name.is_empty()
        || name.contains("nfs")
        || name.contains("smb")
        || name.contains("afp")
        || name.contains("fuse")
        || name.contains("webdav")
        || name.contains("cifs")
}
