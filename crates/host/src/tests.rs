use crate::{
    DIAGNOSTIC_LOCK_OFFSET, FilesystemDurability, atomic_replace_file, classify_durability,
    create_dir_private, file_identity, file_link_count, filesystem_space, is_private_permissions,
    is_reparse_point, open_dir_nofollow, open_regular_nofollow, path_link_count,
    publish_no_overwrite, read_at, set_private_dir_permissions, set_private_file_permissions,
    sync_dir, try_lock_exclusive, try_lock_shared, validate_host_path_syntax,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

#[cfg(windows)]
#[test]
fn validate_windows_paths() {
    let invalid = [
        "C:foo",
        "c:dir\\file.txt",
        "\\foo",
        "/foo",
        "\\\\.\\COM1",
        "\\\\?\\C:\\tmp\\file.txt",
        "\\\\?\\UNC\\server\\share\\file",
        "//?/C:/tmp/file.txt",
        "C:\\tmp\\a.txt:stream",
        "C:\\tmp\\CON",
        "C:\\tmp\\prn",
        "C:\\tmp\\Aux",
        "C:\\tmp\\NUL",
        "C:\\tmp\\COM1",
        "C:\\tmp\\com9",
        "C:\\tmp\\LPT1",
        "C:\\tmp\\lpt9",
        "C:\\tmp\\CON.txt",
        "C:\\tmp\\nul .log",
        "C:\\tmp\\foo.",
        "C:\\tmp\\foo ",
        "C:\\tmp\\a\0b",
    ];
    for raw in invalid {
        let Err(err) = validate_host_path_syntax(Path::new(raw)) else {
            panic!("expected invalid path: {raw:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "path: {raw:?}");
    }

    let valid = [
        "C:\\Users\\Alice\\Data",
        "C:\\Tmp\\COM0",
        "C:\\Tmp\\LPT0",
        "C:\\Tmp\\CONSOLE.txt",
        "C:\\数据\\my app\\File V1.txt",
        "\\\\server\\share\\dir",
    ];
    for raw in valid {
        validate_host_path_syntax(Path::new(raw))
            .unwrap_or_else(|err| panic!("expected valid path {raw:?}: {err}"));
    }
}

#[cfg(unix)]
#[test]
fn validate_unix_paths() {
    assert_eq!(
        validate_host_path_syntax(Path::new("/tmp/a\0b"))
            .expect_err("NUL byte must fail")
            .kind(),
        io::ErrorKind::InvalidInput
    );
    validate_host_path_syntax(Path::new("/tmp/my app/数据.txt")).unwrap();
}

#[test]
fn private_dir_and_file_permissions() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("私有 dir");
    create_dir_private(&dir).unwrap();
    assert!(is_private_permissions(&dir).unwrap());
    set_private_dir_permissions(&dir).unwrap();
    assert!(is_private_permissions(&dir).unwrap());

    let file_path = dir.join("secret file.txt");
    let mut file = open_regular_nofollow(&file_path, true, true, true).unwrap();
    file.write_all(b"top secret").unwrap();
    drop(file);

    assert!(is_private_permissions(&file_path).unwrap());
    set_private_file_permissions(&file_path).unwrap();
    assert!(is_private_permissions(&file_path).unwrap());
}

#[cfg(windows)]
#[test]
fn private_acl_strips_foreign_allow_ace() {
    use windows_acl::acl::ACL;
    use windows_acl::helper::string_to_sid;

    const FILE_GENERIC_READ: u32 = 0x0012_0089;

    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("exposed.txt");
    fs::write(&file_path, b"secret").unwrap();

    // Grant BUILTIN\Users (S-1-5-32-545) read access to prove detection + removal.
    let mut users_sid = string_to_sid("S-1-5-32-545").unwrap();
    let mut acl = ACL::from_file_path(file_path.to_str().unwrap(), false).unwrap();
    acl.allow(users_sid.as_mut_ptr().cast(), false, FILE_GENERIC_READ)
        .unwrap();

    assert!(!is_private_permissions(&file_path).unwrap());
    set_private_file_permissions(&file_path).unwrap();
    assert!(is_private_permissions(&file_path).unwrap());
}

#[test]
fn open_nofollow_and_sync_dir() {
    let tmp = TempDir::new().unwrap();
    let dir_path = tmp.path().join("sub dir");
    create_dir_private(&dir_path).unwrap();

    let _dir = open_dir_nofollow(&dir_path).unwrap();
    sync_dir(&dir_path).unwrap();

    let file_path = dir_path.join("entry.dat");
    let mut f = open_regular_nofollow(&file_path, true, true, true).unwrap();
    f.write_all(b"hello").unwrap();
    drop(f);

    // create_new fails when the file already exists.
    assert_eq!(
        open_regular_nofollow(&file_path, true, true, true)
            .expect_err("create_new should fail on existing file")
            .kind(),
        io::ErrorKind::AlreadyExists
    );

    // create=true, write=true, create_new=false opens existing without truncation.
    let mut existing = open_regular_nofollow(&file_path, true, true, false).unwrap();
    let mut contents = String::new();
    existing.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "hello");

    // Read-only open without create succeeds on existing regular file.
    let mut ro = open_regular_nofollow(&file_path, false, false, false).unwrap();
    contents.clear();
    ro.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "hello");

    // create=true without write is rejected consistently with std::fs::OpenOptions.
    assert_eq!(
        open_regular_nofollow(&file_path, true, false, false)
            .expect_err("create without write should fail")
            .kind(),
        io::ErrorKind::InvalidInput
    );

    // Opening a directory as a regular file and vice versa must fail.
    assert!(open_regular_nofollow(&dir_path, false, false, false).is_err());
    assert!(open_dir_nofollow(&file_path).is_err());
}

#[cfg(windows)]
#[test]
fn reparse_point_rejected_when_symlink_allowed() {
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let tmp = TempDir::new().unwrap();
    let real_file = tmp.path().join("real.txt");
    fs::write(&real_file, b"ok").unwrap();
    let real_dir = tmp.path().join("real_dir");
    fs::create_dir(&real_dir).unwrap();

    let link_file = tmp.path().join("link.txt");
    let link_dir = tmp.path().join("link_dir");

    match symlink_file(&real_file, &link_file) {
        Ok(()) => {
            let meta = fs::symlink_metadata(&link_file).unwrap();
            assert!(is_reparse_point(&meta));
            assert!(open_regular_nofollow(&link_file, false, false, false).is_err());
        }
        // ERROR_PRIVILEGE_NOT_HELD (1314) when Developer Mode / SeCreateSymbolicLinkPrivilege is absent.
        Err(err) if err.raw_os_error() == Some(1314) => {
            eprintln!("symlink_file skipped: ERROR_PRIVILEGE_NOT_HELD (1314)");
        }
        Err(err) => panic!("unexpected symlink_file error: {err}"),
    }

    match symlink_dir(&real_dir, &link_dir) {
        Ok(()) => {
            let meta = fs::symlink_metadata(&link_dir).unwrap();
            assert!(is_reparse_point(&meta));
            assert!(open_dir_nofollow(&link_dir).is_err());
            let through = link_dir.join("child.txt");
            assert!(open_regular_nofollow(&through, true, true, false).is_err());
        }
        Err(err) if err.raw_os_error() == Some(1314) => {
            eprintln!("symlink_dir skipped: ERROR_PRIVILEGE_NOT_HELD (1314)");
        }
        Err(err) => panic!("unexpected symlink_dir error: {err}"),
    }
}

#[cfg(unix)]
#[test]
fn symlink_rejected() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real.txt");
    fs::write(&real, b"ok").unwrap();
    let link = tmp.path().join("link.txt");
    symlink(&real, &link).unwrap();

    let meta = fs::symlink_metadata(&link).unwrap();
    assert!(is_reparse_point(&meta));
    assert!(open_regular_nofollow(&link, false, false, false).is_err());
}

#[test]
fn identity_and_link_count() {
    let tmp = TempDir::new().unwrap();
    let a = tmp.path().join("a.bin");
    let b = tmp.path().join("b.bin");
    let hard = tmp.path().join("a_link.bin");

    fs::write(&a, b"alpha").unwrap();
    fs::write(&b, b"beta").unwrap();

    let fa1 = File::open(&a).unwrap();
    let fa2 = File::open(&a).unwrap();
    let fb = File::open(&b).unwrap();

    assert_eq!(file_identity(&fa1).unwrap(), file_identity(&fa2).unwrap());
    assert_ne!(file_identity(&fa1).unwrap(), file_identity(&fb).unwrap());
    assert_eq!(file_link_count(&fa1).unwrap(), 1);
    assert_eq!(path_link_count(&a).unwrap(), 1);

    fs::hard_link(&a, &hard).unwrap();
    let fh = File::open(&hard).unwrap();
    assert_eq!(file_identity(&fa1).unwrap(), file_identity(&fh).unwrap());
    assert_eq!(file_link_count(&fa1).unwrap(), 2);
    assert_eq!(path_link_count(&a).unwrap(), 2);
    assert_eq!(path_link_count(&hard).unwrap(), 2);
}

#[test]
fn atomic_replace_and_publish_no_overwrite() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("final.txt");
    let temp1 = tmp.path().join("temp1.txt");
    let temp2 = tmp.path().join("temp2.txt");

    fs::write(&temp1, b"first").unwrap();
    publish_no_overwrite(&temp1, &target).unwrap();
    assert!(!temp1.exists());
    assert_eq!(fs::read(&target).unwrap(), b"first");

    fs::write(&temp2, b"second").unwrap();
    let err = publish_no_overwrite(&temp2, &target).expect_err("target already exists");
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&target).unwrap(), b"first");

    atomic_replace_file(&temp2, &target).unwrap();
    assert!(!temp2.exists());
    assert_eq!(fs::read(&target).unwrap(), b"second");
}

#[test]
fn publish_no_overwrite_concurrent_race() {
    let tmp = TempDir::new().unwrap();
    let target = Arc::new(tmp.path().join("winner.txt"));
    let workers = 8usize;
    let barrier = Arc::new(Barrier::new(workers));

    let mut handles = Vec::new();
    for i in 0..workers {
        let temp = tmp.path().join(format!("temp-{i}.txt"));
        fs::write(&temp, format!("worker-{i}")).unwrap();
        let target = Arc::clone(&target);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            publish_no_overwrite(&temp, &target)
        }));
    }

    let mut wins = 0usize;
    let mut already_exists = 0usize;
    for handle in handles {
        match handle.join().unwrap() {
            Ok(()) => wins += 1,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => already_exists += 1,
            Err(err) => panic!("unexpected publish error: {err}"),
        }
    }

    assert_eq!(wins, 1);
    assert_eq!(already_exists, workers - 1);
}

#[test]
fn read_at_concurrent_out_of_order_and_eof() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("blocks.bin");
    let block_size = 4096usize;
    let block_count = 16usize;

    let mut data = Vec::with_capacity(block_size * block_count + 17);
    for b in 0..block_count {
        let byte = u8::try_from(b + 1).unwrap();
        data.resize(data.len() + block_size, byte);
    }
    data.extend_from_slice(b"tail-bytes-123456");
    fs::write(&path, &data).unwrap();

    let file = Arc::new(File::open(&path).unwrap());
    let mut handles = Vec::new();
    for idx in (0..block_count).rev() {
        let file = Arc::clone(&file);
        handles.push(thread::spawn(move || {
            let mut buf = vec![0u8; block_size];
            let offset = (idx * block_size) as u64;
            let n = read_at(&file, &mut buf, offset).unwrap();
            assert_eq!(n, block_size);
            let expected = u8::try_from(idx + 1).unwrap();
            assert!(buf.iter().all(|&b| b == expected));
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let mut tail = vec![0u8; 64];
    let tail_offset = (block_size * block_count) as u64;
    let n = read_at(&file, &mut tail, tail_offset).unwrap();
    assert_eq!(&tail[..n], b"tail-bytes-123456");

    let eof_n = read_at(&file, &mut tail, data.len() as u64 + 100).unwrap();
    assert_eq!(eof_n, 0);
}

#[test]
fn exclusive_lock_keeps_diagnostic_json_readable_and_enforces_contention() {
    assert_eq!(DIAGNOSTIC_LOCK_OFFSET, 1_048_576);

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("platform.lock");
    let diagnostic = br#"{"pid":1234,"status":"running"}"#;

    let f1 = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .unwrap();
    let mut guard = try_lock_exclusive(f1)
        .unwrap()
        .expect("first exclusive lock must succeed");

    guard.seek(SeekFrom::Start(0)).unwrap();
    guard.set_len(0).unwrap();
    guard.write_all(diagnostic).unwrap();
    guard.flush().unwrap();

    // Contending exclusive lock must return Ok(None).
    let f2 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(try_lock_exclusive(f2).unwrap().is_none());

    // Contending shared lock must return Ok(None).
    let f3 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(try_lock_shared(f3).unwrap().is_none());

    // Concurrent read-only diagnostic handle must still read offset 0..len cleanly.
    let ro = File::open(&path).unwrap();
    let mut buf = vec![0u8; 128];
    let n = read_at(&ro, &mut buf, 0).unwrap();
    assert_eq!(&buf[..n], diagnostic);
    drop(ro);

    // Dropping the guard releases the lock.
    drop(guard);
    let f4 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let guard2 = try_lock_exclusive(f4)
        .unwrap()
        .expect("exclusive lock must succeed after drop");
    drop(guard2);
}

#[test]
fn shared_locks_allow_concurrency_and_block_exclusive() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("shared.lock");

    let f1 = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .unwrap();
    let f2 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let f3 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();

    let g1 = try_lock_shared(f1).unwrap().expect("first shared lock");
    let g2 = try_lock_shared(f2).unwrap().expect("second shared lock");
    assert!(try_lock_exclusive(f3).unwrap().is_none());

    drop(g1);
    drop(g2);

    let f4 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(try_lock_exclusive(f4).unwrap().is_some());
}

#[cfg(windows)]
#[test]
fn exclusive_lock_on_readonly_handle_behavior() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("ro.lock");
    fs::write(&path, b"{}").unwrap();

    // On NTFS/Windows, LockFileEx may succeed on a read-only handle even though
    // Win32 documentation warns exclusive locks require write access on some
    // filesystems; either an explicit Err or a genuine mutually-exclusive lock
    // is acceptable (never a silent Ok(None) on an uncontended file).
    let ro = File::open(&path).unwrap();
    match try_lock_exclusive(ro) {
        Err(_) => {}
        Ok(None) => panic!("uncontended read-only handle must not report contention"),
        Ok(Some(guard)) => {
            let rw = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            assert!(try_lock_exclusive(rw).unwrap().is_none());

            let ro2 = File::open(&path).unwrap();
            let mut buf = [0u8; 8];
            let n = read_at(&ro2, &mut buf, 0).unwrap();
            assert_eq!(&buf[..n], b"{}");

            drop(guard);
            let rw2 = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            assert!(try_lock_exclusive(rw2).unwrap().is_some());
        }
    }
}

#[test]
fn filesystem_space_and_durability() {
    let tmp = TempDir::new().unwrap();
    let (avail, total) = filesystem_space(tmp.path()).unwrap();
    assert!(total > 0);
    assert!(avail <= total);

    assert_eq!(
        classify_durability(tmp.path()),
        FilesystemDurability::ApparentlyLocal
    );
    assert_eq!(
        classify_durability(&tmp.path().join("does-not-exist")),
        FilesystemDurability::Unclassified
    );

    #[cfg(windows)]
    {
        assert_eq!(
            classify_durability(Path::new("\\\\server\\share\\data")),
            FilesystemDurability::NetworkOrRemote
        );
        assert_eq!(
            classify_durability(Path::new("\\\\?\\UNC\\server\\share\\data")),
            FilesystemDurability::NetworkOrRemote
        );
    }
}

#[cfg(windows)]
#[test]
fn long_path_io_and_acls_exceeding_max_path() {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    let tmp = TempDir::new().unwrap();
    let mut dir: PathBuf = tmp.path().to_path_buf();
    let segment = "long_segment_0123456789abcdef";
    while dir.as_os_str().encode_wide().count() <= 285 {
        dir.push(segment);
        create_dir_private(&dir).unwrap();
    }
    let dir_len = dir.as_os_str().encode_wide().count();
    assert!(
        dir_len > 280,
        "expected >280 UTF-16 code units, got {dir_len}"
    );

    // Boundary syntax validation must still reject caller-supplied verbatim paths.
    let extended = crate::fs::extended_io_path(&dir).unwrap();
    assert!(extended.to_str().unwrap().starts_with(r"\\?\"));
    assert_eq!(
        validate_host_path_syntax(&extended).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Directory operations + ACLs on >280-char directory.
    let _dir_handle = open_dir_nofollow(&dir).unwrap();
    sync_dir(&dir).unwrap();
    assert!(is_private_permissions(&dir).unwrap());
    set_private_dir_permissions(&dir).unwrap();
    assert!(is_private_permissions(&dir).unwrap());

    // File operations + ACLs on >280-char file.
    let temp1 = dir.join("partial-first.tmp");
    let temp2 = dir.join("partial-second.tmp");
    let target = dir.join("final-object.bin");
    let mut f = open_regular_nofollow(&temp1, true, true, true).unwrap();
    f.write_all(b"first-long").unwrap();
    drop(f);
    assert!(is_private_permissions(&temp1).unwrap());
    set_private_file_permissions(&temp1).unwrap();
    assert!(is_private_permissions(&temp1).unwrap());

    // publish_no_overwrite creates target and rejects overwrite.
    publish_no_overwrite(&temp1, &target).unwrap();
    let ext_target = crate::fs::extended_io_path(&target).unwrap();
    let ext_temp1 = crate::fs::extended_io_path(&temp1).unwrap();
    assert!(!ext_temp1.exists());
    assert_eq!(fs::read(&ext_target).unwrap(), b"first-long");

    let mut f2 = open_regular_nofollow(&temp2, true, true, true).unwrap();
    f2.write_all(b"second-long").unwrap();
    drop(f2);
    assert_eq!(
        publish_no_overwrite(&temp2, &target).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );

    // atomic_replace_file replaces target.
    atomic_replace_file(&temp2, &target).unwrap();
    assert_eq!(fs::read(&ext_target).unwrap(), b"second-long");

    // Verify UNC formatting in extended_io_path without touching the network.
    let unc_long = format!(r"\\server\share\{}", "a/".repeat(130) + "leaf.bin");
    let unc_ext = crate::fs::extended_io_path(Path::new(&unc_long)).unwrap();
    let unc_str = unc_ext.to_str().unwrap();
    assert!(
        unc_str.starts_with(r"\\?\UNC\server\share\"),
        "unexpected UNC extended path: {unc_str}"
    );
    assert!(
        !unc_str.contains('/'),
        "forward slash leaked into verbatim path: {unc_str}"
    );

    // Clean up nested >280-char tree via extended path before TempDir drops.
    let ext_root = PathBuf::from(format!(r"\\?\{}", tmp.path().display()));
    let _ = fs::remove_dir_all(&ext_root);
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_peer_is_builtin_admin_matches_elevation() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let pipe_name = crate::build_pipe_name("test", &format!("admin-check-{}", std::process::id()))
        .expect("build pipe name");
    let mut listener = crate::LocalPipeListener::bind(&pipe_name, 2).expect("bind pipe listener");

    let client_name = pipe_name.clone();
    let client_task = tokio::spawn(async move {
        let mut client = crate::LocalPipeClient::connect(&client_name, Duration::from_secs(2))
            .await
            .expect("connect pipe client");
        assert_eq!(
            client.peer_is_builtin_admin().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        client.write_all(b"x\n").await.expect("write probe byte");
        client
    });

    let mut server = listener.accept().await.expect("accept pipe client");
    let mut byte = [0u8; 1];
    server.read_exact(&mut byte).await.expect("read probe byte");
    let is_admin = server
        .peer_is_builtin_admin()
        .expect("query peer BUILTIN\\Administrators membership");
    assert_eq!(
        is_admin,
        crate::is_elevated().expect("query current process elevation")
    );
    let _ = client_task.await.expect("join client task");
}

#[cfg(windows)]
#[test]
fn service_account_permissions_rejects_reparse_and_empty_account() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target-dir");
    fs::create_dir(&target).unwrap();
    let junction = tmp.path().join("junction-dir");
    let status = std::process::Command::new("cmd.exe")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");

    // Use a built-in Windows virtual service account that exists without
    // registering the OpenCompute service on the test host.
    let service_account = r"NT SERVICE\TrustedInstaller";

    assert_eq!(
        crate::set_service_account_permissions(&target, "", true)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        crate::set_service_account_permissions(&junction, service_account, true)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    // Only mutate the DACL when elevated so a non-elevated test user does not
    // lock itself out of TempDir cleanup after its personal SID is stripped.
    if crate::is_elevated().unwrap_or(false) {
        use std::collections::BTreeSet;
        use windows_acl::acl::{ACL, AceType};
        use windows_acl::helper::{name_to_sid, sid_to_string};

        let file = tmp.path().join("svc-secret.txt");
        fs::write(&file, b"secret").unwrap();
        crate::set_service_account_permissions(&file, service_account, false).unwrap();

        let mut svc_sid = name_to_sid(service_account, None).unwrap();
        let svc_sid_str = sid_to_string(svc_sid.as_mut_ptr().cast()).unwrap();
        let acl = ACL::from_file_path(file.to_str().unwrap(), false).unwrap();
        let allowed: BTreeSet<String> = acl
            .all()
            .unwrap()
            .into_iter()
            .filter(|entry| entry.entry_type == AceType::AccessAllow)
            .map(|entry| entry.string_sid)
            .collect();
        let expected: BTreeSet<String> = [
            svc_sid_str,
            "S-1-5-18".to_owned(),
            "S-1-5-32-544".to_owned(),
        ]
        .into_iter()
        .collect();
        assert_eq!(allowed, expected);
        assert!(crate::is_private_service_permissions(&file, service_account).unwrap());
    }
}

#[cfg(windows)]
#[test]
fn is_private_service_permissions_rejects_invalid_and_non_private_files() {
    use windows_acl::acl::ACL;
    use windows_acl::helper::string_to_sid;

    const FILE_GENERIC_READ: u32 = 0x0012_0089;

    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target-dir");
    fs::create_dir(&target).unwrap();
    let junction = tmp.path().join("junction-dir");
    let status = std::process::Command::new("cmd.exe")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");

    // Use a built-in Windows virtual service account that exists without
    // registering the OpenCompute service on the test host.
    let service_account = r"NT SERVICE\TrustedInstaller";

    assert_eq!(
        crate::is_private_service_permissions(&target, "")
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        crate::is_private_service_permissions(&junction, service_account)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    // Non-private ACE (BUILTIN\Users) must be rejected.
    let exposed = tmp.path().join("exposed-svc.txt");
    fs::write(&exposed, b"secret").unwrap();
    let mut users_sid = string_to_sid("S-1-5-32-545").unwrap();
    let mut acl = ACL::from_file_path(exposed.to_str().unwrap(), false).unwrap();
    acl.allow(users_sid.as_mut_ptr().cast(), false, FILE_GENERIC_READ)
        .unwrap();
    assert!(!crate::is_private_service_permissions(&exposed, service_account).unwrap());

    // Even a private owner file must return Ok(false) for a different service account.
    let private_file = tmp.path().join("owner-private.txt");
    let mut f = open_regular_nofollow(&private_file, true, true, true).unwrap();
    f.write_all(b"secret").unwrap();
    drop(f);
    assert!(is_private_permissions(&private_file).unwrap());
    assert!(!crate::is_private_service_permissions(&private_file, service_account).unwrap());
}

#[cfg(windows)]
#[test]
fn set_service_account_permissions_reports_not_found_for_unmapped_account() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("probe.txt");
    fs::write(&file, b"probe").unwrap();
    let err = crate::set_service_account_permissions(
        &file,
        r"NT SERVICE\OpenComputeNonexistentSidProbe99999",
        false,
    )
    .expect_err("unmapped account SID lookup must fail");
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "unexpected err: {err}");
}
