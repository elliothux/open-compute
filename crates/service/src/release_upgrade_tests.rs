use super::*;
use crate::install_receipt::{InstallReceipt, RECEIPT_SCHEMA_VERSION, write_receipt};
use crate::instance_registry::{InstanceRegistry, ServiceScope};
use crate::service_manager::FakeServiceManager;
use open_compute_core::ErrorCode;
use sha2::{Digest, Sha256};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;
use tempfile::TempDir;

struct NeedleFailWriter {
    needle: &'static str,
    bytes: Vec<u8>,
}

impl NeedleFailWriter {
    fn new(needle: &'static str) -> Self {
        Self {
            needle,
            bytes: Vec::new(),
        }
    }
}

impl Write for NeedleFailWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut combined = self.bytes.clone();
        combined.extend_from_slice(bytes);
        if String::from_utf8_lossy(&combined).contains(self.needle) {
            return Err(io::Error::other("injected output failure"));
        }
        self.bytes = combined;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailFirstRestartManager {
    inner: FakeServiceManager,
    remaining_start_failures: AtomicUsize,
}

impl FailFirstRestartManager {
    fn new(inner: FakeServiceManager) -> Self {
        Self {
            inner,
            remaining_start_failures: AtomicUsize::new(1),
        }
    }

    fn fail_all_starts(inner: FakeServiceManager) -> Self {
        Self {
            inner,
            remaining_start_failures: AtomicUsize::new(usize::MAX),
        }
    }

    fn take_start_failure(&self) -> bool {
        let mut current = self.remaining_start_failures.load(Ordering::SeqCst);
        loop {
            if current == 0 {
                return false;
            }
            let next = if current == usize::MAX {
                usize::MAX
            } else {
                current - 1
            };
            match self.remaining_start_failures.compare_exchange(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }
}

impl ServiceManager for FailFirstRestartManager {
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
        if self.take_start_failure() {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "injected start failure",
            ));
        }
        self.inner.start(scope)
    }

    fn stop(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        self.inner.stop(scope)
    }

    fn restart(&self, scope: ServiceScope) -> Result<(), PlatformError> {
        if self.take_start_failure() {
            return Err(PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "injected first restart failure",
            ));
        }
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
}

fn target_os_arch(target: &str) -> (&'static str, &'static str) {
    match target {
        "darwin-arm64" => ("darwin", "arm64"),
        "linux-x64" => ("linux", "x64"),
        "linux-arm64" => ("linux", "arm64"),
        "windows-x64" => ("windows", "x64"),
        _ => ("linux", "x64"),
    }
}

fn binary_name() -> &'static str {
    if cfg!(windows) { "ocd.exe" } else { "ocd" }
}

fn toml_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

fn write_exec(path: &Path, bytes: &[u8]) {
    #[cfg(unix)]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
    }
    #[cfg(windows)]
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        file.write_all(bytes).unwrap();
    }
}

#[cfg(windows)]
fn compile_cs_exe(version: &str) -> Vec<u8> {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let csc = PathBuf::from(system_root).join(r"Microsoft.NET\Framework64\v4.0.30319\csc.exe");
    let dir = TempDir::new().unwrap();
    let src_path = dir.path().join("prog.cs");
    let exe_path = dir.path().join("prog.exe");
    fs::write(
        &src_path,
        format!("using System;\nclass Program {{ static int Main() {{ Console.WriteLine(\"ocd {version}\"); return 0; }} }}\n"),
    )
    .unwrap();
    let output = std::process::Command::new(&csc)
        .arg("/nologo")
        .arg("/optimize+")
        .arg(format!("/out:{}", exe_path.display()))
        .arg(&src_path)
        .output()
        .unwrap();
    assert!(output.status.success());
    fs::read(&exe_path).unwrap()
}

fn fake_binary(version: &str) -> Vec<u8> {
    #[cfg(unix)]
    {
        format!("#!/bin/sh\necho \"ocd {version}\"\n").into_bytes()
    }
    #[cfg(windows)]
    {
        compile_cs_exe(version)
    }
}

fn write_pair(temp: &TempDir, version: &str) -> (PathBuf, PathBuf, Vec<u8>) {
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join(binary_name());
    let current = fake_binary(version);
    write_exec(&binary_path, &current);
    let receipt_path = temp.path().join("ocd/install-receipt.json");
    let method = if cfg!(windows) {
        "install.ps1"
    } else {
        "install.sh"
    };
    write_receipt(
        &receipt_path,
        &InstallReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            version: version.to_owned(),
            target: host_release_target().unwrap(),
            binary_path: binary_path.to_string_lossy().into_owned(),
            method: method.to_owned(),
            source: "test://current".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();
    (binary_path, receipt_path, current)
}

fn write_config(dir: &Path) -> PathBuf {
    let dir = crate::config_load::canonicalize_path(dir).unwrap();
    let data = dir.join("data");
    let objects = dir.join("objects");
    let deployer = dir.join("deployer.token");
    let read_only = dir.join("read-only.token");
    let master = dir.join("master.key");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&objects).unwrap();
    for (path, value) in [
        (&deployer, "deployer-secret-value\n"),
        (&read_only, "read-only-secret-value\n"),
    ] {
        fs::write(path, value).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(path).unwrap();
    }
    let path = dir.join("compute.toml");
    fs::write(
        &path,
        format!(
            r#"
[auth]
deployer_auth = {{ file = "{deployer}" }}
read_only_auth = {{ file = "{read_only}" }}

[data]
path = "{data}"
master_key_file = "{master}"

[storage]
backend = "local"
prefix = "system/"

[cache]
max_bytes = 1048576
high_watermark_ratio = 0.9
low_watermark_ratio = 0.8
max_artifact_bytes = 65536
"#,
            deployer = toml_path(&deployer),
            read_only = toml_path(&read_only),
            data = toml_path(&data),
            master = toml_path(&master),
        ),
    )
    .unwrap();
    let loaded = crate::config_load::load_platform_config_from(&path, &dir).unwrap();
    drop(
        open_compute_storage::PlatformStorage::bootstrap(
            &loaded.config.data,
            &open_compute_core::SystemClock,
        )
        .unwrap(),
    );
    path
}

fn fixture_release(http: &FixtureReleaseHttp, version: &str, binary: &[u8]) {
    let target = host_release_target().unwrap();
    let tag = format!("v{version}");
    let ext = if target.starts_with("windows-") {
        ".exe"
    } else {
        ""
    };
    let filename = format!("ocd-{tag}-{target}{ext}");
    let digest = hex::encode(Sha256::digest(binary));
    let (os, arch) = target_os_arch(&target);
    let manifest = serde_json::json!({
        "schemaVersion": 1,
        "tag": tag,
        "version": version,
        "gitRevision": "abc123",
        "workerdRelease": "1.0.0",
        "workerdLockSha256": "cd".repeat(32),
        "artifacts": [{
            "target": target,
            "os": os,
            "arch": arch,
            "filename": filename,
            "bytes": binary.len(),
            "sha256": digest,
        }]
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    let manifest_digest = hex::encode(Sha256::digest(&manifest_bytes));
    let sums = format!("{digest}  {filename}\n{manifest_digest}  release.json\n");
    let base = format!("https://fixture.test/download/{tag}");
    http.insert(format!("{base}/release.json"), manifest_bytes);
    http.insert(format!("{base}/SHA256SUMS"), sums.into_bytes());
    http.insert(format!("{base}/{filename}"), binary.to_vec());
}

fn make_options(
    binary_path: &Path,
    receipt_path: PathBuf,
    version: &str,
    no_restart: bool,
) -> UpgradeOptions {
    UpgradeOptions {
        scope: ServiceScope::User,
        version: Some(version.to_owned()),
        dry_run: false,
        no_restart,
        binary_path: binary_path.to_path_buf(),
        receipt_path,
        staging_dir: binary_path.parent().unwrap().to_path_buf(),
        download_base: "https://fixture.test/download".to_owned(),
        target: host_release_target().unwrap(),
        current_version: "0.1.0".to_owned(),
    }
}

#[tokio::test]
async fn upgrade_write_failures_and_preflight_spawn_error_fail_closed() {
    let temp = TempDir::new().unwrap();
    let config = write_config(temp.path());
    assert_eq!(
        verify_staged_instance(&temp.path().join("missing-ocd"), &config, None, false)
            .unwrap_err()
            .code(),
        ErrorCode::MigrationFailed
    );

    let next = fake_binary("0.1.5");
    for (needle, no_restart, active) in [
        ("UPGRADE_PLAN", true, false),
        ("UPGRADE_INSTANCE", true, false),
        ("UPGRADE_OK", true, false),
        ("UPGRADE_DAEMON_RESTARTED", false, true),
        ("UPGRADE_ROLLBACK_FAILED", false, true),
    ] {
        let case_temp = TempDir::new().unwrap();
        let (binary_path, receipt_path, _) = write_pair(&case_temp, "0.1.0");
        let http = FixtureReleaseHttp::default();
        fixture_release(&http, "0.1.5", &next);
        let registry = InstanceRegistry::with_roots(
            case_temp.path().join("registry/system"),
            case_temp.path().join("registry/user"),
        );
        let cfg_dir = case_temp.path().join("cfg");
        fs::create_dir(&cfg_dir).unwrap();
        let case_cfg = write_config(&cfg_dir);
        registry
            .register(
                &crate::config_load::canonicalize_path(&case_cfg).unwrap(),
                ServiceScope::User,
                SystemTime::now(),
            )
            .unwrap();
        let manager = FakeServiceManager::with_daemon(registry.root_for(ServiceScope::User));
        if active {
            manager
                .install(ServiceScope::User, None, &binary_path)
                .unwrap();
            manager.start(ServiceScope::User).unwrap();
        }
        if needle == "UPGRADE_ROLLBACK_FAILED" {
            manager.set_fail_restart(true);
        }
        let options = make_options(&binary_path, receipt_path, "0.1.5", no_restart);
        let err = if needle == "UPGRADE_ROLLBACK_FAILED" {
            let failing = FailFirstRestartManager::fail_all_starts(manager);
            run_upgrade(
                &options,
                &http,
                &registry,
                &failing,
                &mut NeedleFailWriter::new(needle),
            )
            .await
            .unwrap_err()
        } else {
            run_upgrade(
                &options,
                &http,
                &registry,
                &manager,
                &mut NeedleFailWriter::new(needle),
            )
            .await
            .unwrap_err()
        };
        assert_eq!(err.code(), ErrorCode::Internal, "{needle}");
    }
}

#[tokio::test]
async fn upgrade_restart_recovery_restores_previous_binary_and_removes_backups() {
    let temp = TempDir::new().unwrap();
    let (binary_path, receipt_path, current) = write_pair(&temp, "0.1.0");
    let http = FixtureReleaseHttp::default();
    fixture_release(&http, "0.1.6", &fake_binary("0.1.6"));
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let inner = FakeServiceManager::with_daemon(registry.root_for(ServiceScope::User));
    fs::create_dir_all(temp.path().join("registry")).unwrap();
    inner
        .install(ServiceScope::User, None, &binary_path)
        .unwrap();
    inner.start(ServiceScope::User).unwrap();
    let manager = FailFirstRestartManager::new(inner);
    let options = make_options(&binary_path, receipt_path, "0.1.6", false);
    let err = run_upgrade(&options, &http, &registry, &manager, &mut Vec::new())
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PlatformUnavailable);
    assert_eq!(fs::read(&binary_path).unwrap(), current);
    assert!(!backup_path(&binary_path).unwrap().exists());
    assert!(!backup_path(&options.receipt_path).unwrap().exists());
}

#[test]
fn uninstall_write_failures_surface_internal_error() {
    for (needle, purge) in [
        ("UNINSTALL_PLAN", false),
        ("UNINSTALL_OK", false),
        ("UNINSTALL_OK", true),
    ] {
        let temp = TempDir::new().unwrap();
        let (binary_path, receipt_path, _) = write_pair(&temp, "0.1.0");
        let registry = InstanceRegistry::with_roots(
            temp.path().join("registry/system"),
            temp.path().join("registry/user"),
        );
        let err = run_uninstall(
            &receipt_path,
            &binary_path,
            &registry,
            &FakeServiceManager::default(),
            ServiceScope::User,
            UninstallOptions {
                purge,
                yes: true,
                dry_run: false,
            },
            &mut NeedleFailWriter::new(needle),
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::Internal, "{needle} purge={purge}");
    }
}
