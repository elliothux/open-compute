use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

struct RecordingServiceManager {
    inner: FakeServiceManager,
    registry: InstanceRegistry,
    events: Mutex<Vec<&'static str>>,
    registry_len_at_uninstall: Mutex<Option<usize>>,
    fail_next_uninstall: AtomicBool,
}

impl RecordingServiceManager {
    fn new(inner: FakeServiceManager, registry: InstanceRegistry) -> Self {
        Self {
            inner,
            registry,
            events: Mutex::new(Vec::new()),
            registry_len_at_uninstall: Mutex::new(None),
            fail_next_uninstall: AtomicBool::new(false),
        }
    }

    fn take_events(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    fn registry_len_at_uninstall(&self) -> Option<usize> {
        *self.registry_len_at_uninstall.lock().unwrap()
    }

    fn set_fail_next_uninstall(&self, fail: bool) {
        self.fail_next_uninstall.store(fail, Ordering::SeqCst);
    }
}

impl ServiceManager for RecordingServiceManager {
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
        self.inner.start(scope)
    }

    fn stop(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.events.lock().unwrap().push("stop");
        self.inner.stop(scope)
    }

    fn restart(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.restart(scope)
    }

    fn uninstall(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.events.lock().unwrap().push("uninstall");
        let len = self.registry.list_scope(scope)?.len();
        *self.registry_len_at_uninstall.lock().unwrap() = Some(len);
        if self.fail_next_uninstall.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "injected service delete failure",
            ));
        }
        self.inner.uninstall(scope)
    }

    fn is_active(&self, scope: ServiceScope) -> Result<bool, PlatformError> {
        self.inner.is_active(scope)
    }

    fn logs(&self, scope: ServiceScope, follow: bool) -> Result<String, PlatformError> {
        self.inner.logs(scope, follow)
    }
}

#[tokio::test]
async fn uninstall_unregisters_owned_instance_and_preserves_data() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join(binary_name());
    let binary = fake_binary("0.1.0");
    fs::write(&binary_path, &binary).unwrap();
    let receipt_path = temp.path().join("ocd/install-receipt.json");
    write_receipt(
        &receipt_path,
        &InstallReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            version: "0.1.0".to_owned(),
            target: host_target().to_owned(),
            binary_path: binary_path.to_string_lossy().into_owned(),
            method: "install.sh".to_owned(),
            source: "test://current".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let config_root = temp.path().join("instance");
    fs::create_dir_all(&config_root).unwrap();
    let config = write_loadable_config(&config_root);
    // Register via low-level write by using a canonical absolute path digest.
    let canonical = canonical_path(&config);
    registry
        .register(&canonical, ServiceScope::User, SystemTime::now())
        .unwrap();
    let manager = FakeServiceManager::default();
    manager
        .install(ServiceScope::User, None, &binary_path)
        .unwrap();
    let mut out = Vec::new();
    run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &manager,
        ServiceScope::User,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("UNINSTALL_RETAIN"));
    assert!(output.contains("INSTANCE_UNREGISTERED"));
    assert!(config.exists());
    assert!(!binary_path.exists());
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
}

#[tokio::test]
async fn uninstall_unregisters_every_instance_in_the_daemon_scope() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, _) = write_upgradeable_pair(&temp, "0.1.0");
    let config_root = temp.path().join("instance");
    fs::create_dir_all(&config_root).unwrap();
    let config = write_loadable_config(&config_root);
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    registry
        .register(
            &canonical_path(&config),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        UninstallOptions::default(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(registry.list_scope(ServiceScope::User).unwrap().is_empty());
    assert!(config.exists());
}

#[tokio::test]
async fn uninstall_with_purge_deletes_owned_instance_state() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, _) = write_upgradeable_pair(&temp, "0.1.0");
    let config_root = temp.path().join("instance");
    fs::create_dir_all(&config_root).unwrap();
    let config = write_loadable_config(&config_root);
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    registry
        .register(
            &canonical_path(&config),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    let manager = FakeServiceManager::default();
    manager
        .install(ServiceScope::User, None, &binary_path)
        .unwrap();
    run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &manager,
        ServiceScope::User,
        UninstallOptions {
            purge: true,
            yes: true,
            dry_run: false,
        },
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!config.exists());
    assert!(!config_root.join("data").exists());
    assert!(!binary_path.exists());
    assert!(!receipt_path.exists());
}

#[tokio::test]
async fn uninstall_preserves_and_reports_state_when_stopped_config_is_missing() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, _) = write_upgradeable_pair(&temp, "0.1.0");
    let config_root = temp.path().join("instance");
    fs::create_dir_all(&config_root).unwrap();
    let config = write_loadable_config(&config_root);
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    registry
        .register(
            &canonical_path(&config),
            ServiceScope::User,
            SystemTime::now(),
        )
        .unwrap();
    fs::remove_file(&config).unwrap();
    let mut out = Vec::new();
    let error = run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InstanceRegistryInvalid);
    let data = config.parent().unwrap().join("data");
    assert!(data.exists());
    assert!(binary_path.exists() && receipt_path.exists());
    assert!(out.is_empty());
}

#[test]
fn uninstall_dry_run_preserves_active_scope_and_owned_files() {
    let temp = TempDir::new().unwrap();
    let (binary, receipt, current) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt).unwrap();
    let config = write_loadable_config(temp.path());
    let original_config = fs::read(&config).unwrap();
    let data = config.parent().unwrap().join("data/control.sqlite");
    let original_data = fs::read(&data).unwrap();
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let scope = ServiceScope::User;
    let record = registry
        .register(&config, scope, SystemTime::now())
        .unwrap();
    let manager = FakeServiceManager::default();
    manager.install(scope, None, &binary).unwrap();
    manager.start(scope).unwrap();

    for (purge, expected_plan) in [
        (false, "UNINSTALL_RETAIN"),
        (true, "PURGE_DRY_RUN_OK instances=1"),
    ] {
        let mut out = Vec::new();
        run_uninstall(
            &receipt,
            &binary,
            &registry,
            &manager,
            scope,
            UninstallOptions {
                purge,
                dry_run: true,
                ..UninstallOptions::default()
            },
            &mut out,
        )
        .unwrap();
        let output = String::from_utf8(out).unwrap();
        assert!(output.starts_with("UNINSTALL_PLAN "));
        assert!(output.contains(expected_plan));
        assert!(output.ends_with("UNINSTALL_DRY_RUN_OK\n"));
        assert_eq!(fs::read(&binary).unwrap(), current);
        assert_eq!(fs::read(&receipt).unwrap(), original_receipt);
        assert_eq!(fs::read(&config).unwrap(), original_config);
        assert_eq!(fs::read(&data).unwrap(), original_data);
        assert_eq!(
            registry.list_scope(scope).unwrap().as_slice(),
            std::slice::from_ref(&record),
        );
        assert_eq!(manager.started(), vec![scope]);
        assert_eq!(manager.installed(), vec![scope]);
    }
}

#[test]
fn uninstall_retains_receipt_until_executable_is_removed_or_absent() {
    let temp = TempDir::new().unwrap();
    let (binary, receipt, _) = write_upgradeable_pair(&temp, "0.1.0");
    let original_receipt = fs::read(&receipt).unwrap();
    let registry =
        InstanceRegistry::with_roots(temp.path().join("system"), temp.path().join("user"));
    let manager = FakeServiceManager::default();
    let scope = ServiceScope::User;

    fs::remove_file(&binary).unwrap();
    fs::create_dir(&binary).unwrap();
    let sentinel = binary.join("keep");
    fs::write(&sentinel, b"unowned").unwrap();
    let mut out = Vec::new();
    let error = run_uninstall(
        &receipt,
        &binary,
        &registry,
        &manager,
        scope,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::PathInvalid);
    assert!(
        error
            .message()
            .contains("failed to remove the installed ocd binary")
    );
    assert!(!String::from_utf8(out).unwrap().contains("UNINSTALL_OK"));
    assert_eq!(fs::read(&receipt).unwrap(), original_receipt);
    assert_eq!(fs::read(&sentinel).unwrap(), b"unowned");

    fs::remove_file(&sentinel).unwrap();
    fs::remove_dir(&binary).unwrap();
    manager.install(scope, None, &binary).unwrap();
    manager.start(scope).unwrap();
    let mut out = Vec::new();
    run_uninstall(
        &receipt,
        &binary,
        &registry,
        &manager,
        scope,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("UNINSTALL_OK"));
    assert!(!receipt.exists());
    assert!(manager.started().is_empty());
    assert!(manager.installed().is_empty());
}

#[test]
fn uninstall_removes_registrations_before_deleting_service_for_retain_and_purge() {
    for (purge, yes) in [(false, false), (true, true)] {
        let temp = TempDir::new().unwrap();
        let (binary_path, receipt_path, _) = write_upgradeable_pair(&temp, "0.1.0");
        let config_root = temp.path().join("instance");
        fs::create_dir_all(&config_root).unwrap();
        let config = write_loadable_config(&config_root);
        let registry = InstanceRegistry::with_roots(
            temp.path().join("registry/system"),
            temp.path().join("registry/user"),
        );
        let scope = ServiceScope::User;
        registry
            .register(&canonical_path(&config), scope, SystemTime::now())
            .unwrap();
        let inner = FakeServiceManager::default();
        let manager = RecordingServiceManager::new(inner.clone(), registry.clone());
        manager.install(scope, None, &binary_path).unwrap();
        manager.start(scope).unwrap();

        run_uninstall(
            &receipt_path,
            &binary_path,
            &registry,
            &manager,
            scope,
            UninstallOptions {
                purge,
                yes,
                dry_run: false,
            },
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(manager.take_events(), vec!["stop", "uninstall"]);
        assert_eq!(manager.registry_len_at_uninstall(), Some(0));
        assert!(registry.list_scope(scope).unwrap().is_empty());
        assert!(inner.started().is_empty());
        assert!(inner.installed().is_empty());
        assert!(!binary_path.exists());
        assert!(!receipt_path.exists());
        if purge {
            assert!(!config.exists());
            assert!(!config_root.join("data").exists());
        } else {
            assert!(config.exists());
        }
    }
}

#[test]
fn uninstall_retry_succeeds_after_service_delete_failure() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, _) = write_upgradeable_pair(&temp, "0.1.0");
    let config_root = temp.path().join("instance");
    fs::create_dir_all(&config_root).unwrap();
    let config = write_loadable_config(&config_root);
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let scope = ServiceScope::User;
    registry
        .register(&canonical_path(&config), scope, SystemTime::now())
        .unwrap();
    let inner = FakeServiceManager::default();
    let manager = RecordingServiceManager::new(inner.clone(), registry.clone());
    manager.install(scope, None, &binary_path).unwrap();
    manager.start(scope).unwrap();
    manager.set_fail_next_uninstall(true);

    let err = run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &manager,
        scope,
        UninstallOptions::default(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PlatformUnavailable);
    assert_eq!(manager.take_events(), vec!["stop", "uninstall"]);
    assert_eq!(manager.registry_len_at_uninstall(), Some(0));
    assert!(registry.list_scope(scope).unwrap().is_empty());
    assert!(binary_path.exists());
    assert!(receipt_path.exists());
    assert!(config.exists());
    assert!(inner.started().is_empty());
    assert_eq!(inner.installed(), vec![scope]);

    let manifest_path = registry.root_for(scope).join("ocd.toml");
    let manifest_after_failure = fs::read(&manifest_path).ok();

    let mut out = Vec::new();
    run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &manager,
        scope,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap();
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("UNINSTALL_OK"));
    assert!(!output.contains("INSTANCE_UNREGISTERED"));
    assert_eq!(manager.take_events(), vec!["uninstall"]);
    assert_eq!(manager.registry_len_at_uninstall(), Some(0));
    assert_eq!(fs::read(&manifest_path).ok(), manifest_after_failure);
    assert!(inner.installed().is_empty());
    assert!(!binary_path.exists());
    assert!(!receipt_path.exists());
    assert!(config.exists());
}
