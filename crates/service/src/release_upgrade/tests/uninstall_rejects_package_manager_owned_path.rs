use super::*;

#[tokio::test]
async fn uninstall_rejects_package_manager_owned_path() {
    let temp = TempDir::new().unwrap();
    #[cfg(unix)]
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    #[cfg(windows)]
    open_compute_host::set_private_dir_permissions(temp.path()).unwrap();
    #[cfg(unix)]
    let brewish = PathBuf::from("/opt/homebrew/bin/ocd");
    #[cfg(windows)]
    let brewish = PathBuf::from(r"C:\Users\tester\scoop\shims\ocd.exe");
    let receipt_path = temp.path().join("receipt.json");
    write_receipt(
        &receipt_path,
        &InstallReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            version: "0.1.0".to_owned(),
            target: host_target().to_owned(),
            binary_path: brewish.to_string_lossy().into_owned(),
            method: "install.sh".to_owned(),
            source: "test://brew".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();
    assert!(path_looks_package_manager_owned(&brewish));
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let err = run_uninstall(
        &receipt_path,
        &brewish,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        UninstallOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        err.message().contains("package-manager") || err.code() == ErrorCode::ReleaseUnsupported,
        "{err:?}"
    );
}
