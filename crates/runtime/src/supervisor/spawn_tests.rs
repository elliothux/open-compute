use super::*;

#[test]
fn private_failure_and_process_group_helpers_are_fail_closed() {
    let failure = SpawnFailure::without_child(PlatformError::new(
        ErrorCode::RuntimeInvalid,
        "test failure",
    ));
    assert_eq!(failure.error.code(), ErrorCode::RuntimeInvalid);
    assert!(failure.pid.is_none());
    assert!(failure.pgid.is_none());
    assert!(failure.completion.is_none());

    assert_eq!(read_pgid(0).unwrap_err().code(), ErrorCode::RuntimeInvalid);
    assert_eq!(
        read_pgid(i32::MAX).unwrap_err().code(),
        ErrorCode::RuntimeInvalid
    );

    set_spawn_fail_point("unknown");
    assert!(fail_point() == FailPoint::None);
    let _ = last_spawned_pid();
}

#[test]
fn workerd_child_roots_follow_only_its_owned_instance_lease() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    create_dir_secure(&data).unwrap();
    create_dir_secure(&data.join("runtime")).unwrap();
    let mut cmd = std::process::Command::new("/bin/true");
    configure_private_roots(&mut cmd, &data.join("runtime/child.lease")).unwrap();
    assert_eq!(cmd.get_current_dir(), Some(data.as_path()));
    let env = cmd
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
        .collect::<std::collections::BTreeMap<_, _>>();
    for (key, expected) in [
        ("HOME", data.clone()),
        ("XDG_CACHE_HOME", data.join("cache")),
        ("TMPDIR", data.join("tmp")),
        ("TMP", data.join("tmp")),
        ("TEMP", data.join("tmp")),
    ] {
        assert_eq!(
            env.get(std::ffi::OsStr::new(key))
                .and_then(Option::as_deref),
            Some(expected.as_os_str())
        );
    }
    assert!(data.join("tmp").is_dir());
    assert_eq!(
        configure_private_roots(&mut cmd, &data.join("other/child.lease"))
            .unwrap_err()
            .code(),
        ErrorCode::PathInvalid
    );
}

#[test]
fn cache_dir_directory_service_validates_and_renders_directory_path_flag() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache-workerd");
    assert_eq!(
        DirectoryServicePath::cache_dir(&cache_dir)
            .unwrap_err()
            .code(),
        ErrorCode::CacheUnavailable
    );
    assert_eq!(
        DirectoryServicePath::cache_dir(Path::new("relative/cache"))
            .unwrap_err()
            .code(),
        ErrorCode::CacheUnavailable
    );
    create_dir_secure(&cache_dir).unwrap();
    let canonical = std::fs::canonicalize(&cache_dir).unwrap();
    let service = DirectoryServicePath::cache_dir(&cache_dir).unwrap();
    assert_eq!(service.name(), crate::CACHE_DIR_SERVICE_NAME);

    let lock_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/runtime/workerd.lock.json")
        .canonicalize()
        .unwrap();
    let (lock, _) = crate::lock::load_runtime_lock(&lock_path).unwrap();
    let argv = serve_argv_with_services(&lock, None, &[], &[service], true);
    let expected = format!("--directory-path=cache-dir={}", canonical.display());
    assert!(
        argv.contains(&expected),
        "missing cache-dir flag in argv: {argv:?}"
    );
}

#[test]
fn kv_and_assets_directory_services_validate_and_render_directory_path_flags() {
    let temp = tempfile::tempdir().unwrap();
    let kv_do = temp.path().join("kv-workerd-do");
    let kv_blobs = temp.path().join("kv-workerd-blobs");
    let assets_disk = temp.path().join("assets-workerd");

    assert_eq!(
        DirectoryServicePath::kv_do_storage(&kv_do)
            .unwrap_err()
            .code(),
        ErrorCode::KvUnavailable
    );
    assert_eq!(
        DirectoryServicePath::kv_blobs(&kv_blobs)
            .unwrap_err()
            .code(),
        ErrorCode::KvUnavailable
    );
    assert_eq!(
        DirectoryServicePath::assets_disk(&assets_disk)
            .unwrap_err()
            .code(),
        ErrorCode::AssetStorageUnavailable
    );
    assert_eq!(
        DirectoryServicePath::kv_do_storage(Path::new("relative/kv-do"))
            .unwrap_err()
            .code(),
        ErrorCode::KvUnavailable
    );
    assert_eq!(
        DirectoryServicePath::assets_disk(Path::new("relative/assets"))
            .unwrap_err()
            .code(),
        ErrorCode::AssetStorageUnavailable
    );

    create_dir_secure(&kv_do).unwrap();
    create_dir_secure(&kv_blobs).unwrap();
    create_dir_secure(&assets_disk).unwrap();

    let kv_do_canon = std::fs::canonicalize(&kv_do).unwrap();
    let kv_blobs_canon = std::fs::canonicalize(&kv_blobs).unwrap();
    let assets_canon = std::fs::canonicalize(&assets_disk).unwrap();

    let kv_do_svc = DirectoryServicePath::kv_do_storage(&kv_do).unwrap();
    let kv_blobs_svc = DirectoryServicePath::kv_blobs(&kv_blobs).unwrap();
    let assets_svc = DirectoryServicePath::assets_disk(&assets_disk).unwrap();
    assert_eq!(kv_do_svc.name(), crate::KV_DO_STORAGE_SERVICE_NAME);
    assert_eq!(kv_blobs_svc.name(), crate::KV_BLOBS_SERVICE_NAME);
    assert_eq!(assets_svc.name(), crate::ASSETS_DISK_SERVICE_NAME);

    let lock_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/runtime/workerd.lock.json")
        .canonicalize()
        .unwrap();
    let (lock, _) = crate::lock::load_runtime_lock(&lock_path).unwrap();
    let argv = serve_argv_with_services(
        &lock,
        None,
        &[],
        &[kv_do_svc, kv_blobs_svc, assets_svc],
        true,
    );
    for expected in [
        format!("--directory-path=kv-do-storage={}", kv_do_canon.display()),
        format!("--directory-path=kv-blobs={}", kv_blobs_canon.display()),
        format!("--directory-path=assets-disk={}", assets_canon.display()),
    ] {
        assert!(
            argv.contains(&expected),
            "missing directory flag {expected} in argv: {argv:?}"
        );
    }
}

#[test]
fn d1_directory_service_validates_and_renders_directory_path_flag() {
    let temp = tempfile::tempdir().unwrap();
    let d1_do = temp.path().join("d1-workerd-do");

    assert_eq!(
        DirectoryServicePath::d1_do_storage(&d1_do)
            .unwrap_err()
            .code(),
        ErrorCode::ResourceUnavailable
    );
    assert_eq!(
        DirectoryServicePath::d1_do_storage(Path::new("relative/d1-do"))
            .unwrap_err()
            .code(),
        ErrorCode::ResourceUnavailable
    );

    create_dir_secure(&d1_do).unwrap();
    let d1_do_canon = std::fs::canonicalize(&d1_do).unwrap();
    let d1_do_svc = DirectoryServicePath::d1_do_storage(&d1_do).unwrap();
    assert_eq!(d1_do_svc.name(), crate::D1_DO_STORAGE_SERVICE_NAME);

    let lock_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/runtime/workerd.lock.json")
        .canonicalize()
        .unwrap();
    let (lock, _) = crate::lock::load_runtime_lock(&lock_path).unwrap();
    let argv = serve_argv_with_services(&lock, None, &[], &[d1_do_svc], true);
    let expected = format!("--directory-path=d1-do-storage={}", d1_do_canon.display());
    assert!(
        argv.contains(&expected),
        "missing directory flag {expected} in argv: {argv:?}"
    );
}
