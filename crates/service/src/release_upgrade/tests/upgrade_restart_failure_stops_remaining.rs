use super::*;

#[tokio::test]
async fn upgrade_restart_failure_stops_remaining() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, current) = write_upgradeable_pair(&temp, "0.1.0");
    let download_base = "https://fixture.test/download".to_owned();
    let api_base = "https://fixture.test/api".to_owned();
    let http = FixtureReleaseHttp::default();
    let next = fake_binary("0.1.4");
    fixture_release(
        &http,
        &download_base,
        &api_base,
        "0.1.4",
        host_target(),
        &next,
    );
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let config = write_loadable_config(temp.path());
    registry
        .register(
            &canonical_path(&config),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let inner = FakeServiceManager::with_daemon(registry.root_for(ServiceScope::User));
    inner
        .install(ServiceScope::User, None, &binary_path)
        .unwrap();
    inner.start(ServiceScope::User).unwrap();
    let fail_start = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let manager = FailStartManager {
        inner: inner.clone(),
        fail_start: fail_start.clone(),
    };
    let options = base_options(
        &temp,
        &binary_path,
        receipt_path,
        Some("0.1.4"),
        false,
        false,
        "0.1.0",
    );
    let mut out = Vec::new();
    let err = run_upgrade(&options, &http, &registry, &manager, &mut out)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PlatformUnavailable);
    assert!(!String::from_utf8(out).unwrap().contains("UPGRADE_OK"));
    assert_eq!(fs::read(&binary_path).unwrap(), current);
    assert!(backup_path(&binary_path).unwrap().is_file());
    assert!(backup_path(&options.receipt_path).unwrap().is_file());

    fail_start.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut restore_out = Vec::new();
    run_upgrade_restore(&options, &registry, &manager, &mut restore_out).unwrap();
    assert!(
        String::from_utf8(restore_out)
            .unwrap()
            .contains("UPGRADE_RESTORE_OK 0.1.0")
    );
    assert_eq!(fs::read(&binary_path).unwrap(), current);
    assert!(!backup_path(&binary_path).unwrap().exists());
    assert!(!backup_path(&options.receipt_path).unwrap().exists());
    assert_eq!(
        run_upgrade_restore(&options, &registry, &manager, &mut Vec::new())
            .unwrap_err()
            .code(),
        ErrorCode::ReleaseUnsupported
    );

    let backups = UpgradeBackups::create(&options).unwrap();
    assert_eq!(
        backups.ensure_absent().unwrap_err().code(),
        ErrorCode::ReleaseUnsupported
    );
    fs::remove_file(&backups.binary).unwrap();
    fs::remove_file(&backups.receipt).unwrap();
    assert_eq!(backups.remove().unwrap_err().code(), ErrorCode::PathInvalid);

    let mut missing_binary = options.clone();
    missing_binary.binary_path = temp.path().join("missing-binary");
    assert_eq!(
        UpgradeBackups::create(&missing_binary)
            .err()
            .unwrap()
            .code(),
        ErrorCode::PathInvalid
    );
    let mut missing_receipt = options.clone();
    missing_receipt.receipt_path = temp.path().join("missing-receipt");
    assert_eq!(
        UpgradeBackups::create(&missing_receipt)
            .err()
            .unwrap()
            .code(),
        ErrorCode::PathInvalid
    );
    assert!(!backup_path(&missing_receipt.binary_path).unwrap().exists());

    #[cfg(unix)]
    let invalid_utf = {
        use std::os::unix::ffi::OsStringExt as _;
        std::ffi::OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let invalid_utf = {
        use std::os::windows::ffi::OsStringExt as _;
        std::ffi::OsString::from_wide(&[0xD800])
    };
    assert_eq!(
        backup_path(Path::new(&invalid_utf)).unwrap_err().code(),
        ErrorCode::PathInvalid
    );
}

struct FailStartManager {
    inner: FakeServiceManager,
    fail_start: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ServiceManager for FailStartManager {
    fn install(
        &self,
        scope: ServiceScope,
        service_user: Option<&str>,
        ocd_path: &Path,
    ) -> Result<(), PlatformError> {
        self.inner.install(scope, service_user, ocd_path)
    }

    fn enable(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.enable(scope)
    }

    fn start(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        if self.fail_start.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "fake start failure",
            ));
        }
        self.inner.start(scope)
    }

    fn stop(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.stop(scope)
    }

    fn restart(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.restart(scope)
    }

    fn uninstall(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.uninstall(scope)
    }

    fn is_active(&self, scope: ServiceScope) -> Result<bool, PlatformError> {
        self.inner.is_active(scope)
    }

    fn logs(&self, scope: ServiceScope, follow: bool) -> Result<String, PlatformError> {
        self.inner.logs(scope, follow)
    }

    fn stream_logs(
        &self,
        scope: ServiceScope,
        follow: bool,
        out: &mut dyn Write,
    ) -> Result<(), PlatformError> {
        self.inner.stream_logs(scope, follow, out)
    }
}
