use super::*;
use crate::install_receipt::{
    InstallReceipt, RECEIPT_SCHEMA_VERSION, path_looks_package_manager_owned, read_receipt,
    write_receipt,
};
use crate::instance_registry::{InstanceRegistry, ServiceScope};
use crate::service_manager::FakeServiceManager;
use open_compute_core::ErrorCode;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::TempDir;

fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-arm64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("windows", "x86_64") => "windows-x64",
        _ => "darwin-arm64",
    }
}

fn binary_ext() -> &'static str {
    if cfg!(windows) { ".exe" } else { "" }
}

fn binary_name() -> &'static str {
    if cfg!(windows) { "ocd.exe" } else { "ocd" }
}

fn target_os_arch(target: &str) -> (&'static str, &'static str) {
    match target {
        "darwin-arm64" => ("darwin", "arm64"),
        "linux-x64" => ("linux", "x64"),
        "linux-arm64" => ("linux", "arm64"),
        "windows-x64" => ("windows", "x64"),
        _ => ("darwin", "arm64"),
    }
}

fn canonical_path(path: &Path) -> PathBuf {
    crate::config_load::canonicalize_path(path).unwrap()
}

fn toml_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

fn write_executable_file(path: &Path, bytes: &[u8]) {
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

fn set_executable(path: &Path) {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(windows)]
fn compile_cs_exe(cache_key: &str, source: &str) -> Vec<u8> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap();
    if let Some(bytes) = guard.get(cache_key) {
        return bytes.clone();
    }
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let csc = PathBuf::from(system_root).join(r"Microsoft.NET\Framework64\v4.0.30319\csc.exe");
    assert!(csc.is_file(), "csc.exe not found at {}", csc.display());
    let dir = TempDir::new().unwrap();
    let src_path = dir.path().join("prog.cs");
    let exe_path = dir.path().join("prog.exe");
    fs::write(&src_path, source).unwrap();
    let out_arg = format!("/out:{}", exe_path.display());
    let output = std::process::Command::new(&csc)
        .arg("/nologo")
        .arg("/optimize+")
        .arg(&out_arg)
        .arg(&src_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "csc.exe failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(&exe_path).unwrap();
    guard.insert(cache_key.to_owned(), bytes.clone());
    bytes
}

fn fake_binary(version: &str) -> Vec<u8> {
    #[cfg(unix)]
    {
        format!("#!/bin/sh\necho \"ocd {version}\"\n").into_bytes()
    }
    #[cfg(windows)]
    {
        let key = format!("version:{version}");
        let source = format!(
            r#"using System;
class Program {{
    static int Main(string[] args) {{
        Console.WriteLine("ocd {version}");
        return 0;
    }}
}}
"#
        );
        compile_cs_exe(&key, &source)
    }
}

fn fake_binary_fail_preflight(version: &str) -> Vec<u8> {
    #[cfg(unix)]
    {
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ocd {version}'; else exit 1; fi\n"
        )
        .into_bytes()
    }
    #[cfg(windows)]
    {
        let key = format!("fail_preflight:{version}");
        let source = format!(
            r#"using System;
class Program {{
    static int Main(string[] args) {{
        if (args.Length > 0 && args[0] == "--version") {{
            Console.WriteLine("ocd {version}");
            return 0;
        }}
        return 1;
    }}
}}
"#
        );
        compile_cs_exe(&key, &source)
    }
}

fn fake_binary_exit_1() -> Vec<u8> {
    #[cfg(unix)]
    {
        b"#!/bin/sh\nexit 1\n".to_vec()
    }
    #[cfg(windows)]
    {
        compile_cs_exe(
            "exit_1",
            "class Program { static int Main() { return 1; } }\n",
        )
    }
}

fn write_loadable_config(dir: &Path) -> PathBuf {
    let dir = canonical_path(dir);
    let data = dir.join("data");
    let objects = dir.join("objects");
    let admin = dir.join("admin.token");
    let deployer = dir.join("deployer.token");
    let read_only = dir.join("read-only.token");
    let master = dir.join("master.key");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&objects).unwrap();
    for (path, value) in [
        (&admin, "admin-secret-value\n"),
        (&deployer, "deployer-secret-value\n"),
        (&read_only, "read-only-secret-value\n"),
    ] {
        fs::write(path, value).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        #[cfg(windows)]
        open_compute_host::set_private_file_permissions(path).unwrap();
    }
    let body = format!(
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
    );
    let path = dir.join("compute.toml");
    fs::write(&path, body).unwrap();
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

fn fixture_release(
    http: &FixtureReleaseHttp,
    download_base: &str,
    _api_base: &str,
    version: &str,
    target: &str,
    binary: &[u8],
) {
    let tag = format!("v{version}");
    let ext = if target.starts_with("windows-") {
        ".exe"
    } else {
        ""
    };
    let filename = format!("ocd-{tag}-{target}{ext}");
    let digest = hex::encode(Sha256::digest(binary));
    let (os, arch) = target_os_arch(target);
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
    let base = format!("{download_base}/{tag}");
    let releases_base = download_base.strip_suffix("/download").unwrap();
    http.insert(
        format!("{releases_base}/latest/download/release.json"),
        manifest_bytes.clone(),
    );
    http.insert(format!("{base}/release.json"), manifest_bytes);
    http.insert(format!("{base}/SHA256SUMS"), sums.into_bytes());
    http.insert(format!("{base}/{filename}"), binary.to_vec());
}

mod dry_run_with_fixture_metadata;

mod uninstall_refuses_registered_instance;

mod package_manager_receipt_blocks_upgrade_options_path;

mod dry_run_rejects_downgrade;

fn base_options(
    _temp: &TempDir,
    binary_path: &Path,
    receipt_path: PathBuf,
    version: Option<&str>,
    dry_run: bool,
    no_restart: bool,
    current: &str,
) -> UpgradeOptions {
    UpgradeOptions {
        scope: ServiceScope::User,
        version: version.map(str::to_owned),
        dry_run,
        no_restart,
        binary_path: binary_path.to_path_buf(),
        receipt_path,
        staging_dir: binary_path.parent().unwrap().to_path_buf(),
        download_base: "https://fixture.test/download".to_owned(),
        target: host_target().to_owned(),
        current_version: current.to_owned(),
    }
}

fn write_upgradeable_pair(temp: &TempDir, version: &str) -> (PathBuf, PathBuf, Vec<u8>) {
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join(binary_name());
    let current = fake_binary(version);
    write_executable_file(&binary_path, &current);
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
            target: host_target().to_owned(),
            binary_path: binary_path.to_string_lossy().into_owned(),
            method: method.to_owned(),
            source: "test://current".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();
    (binary_path, receipt_path, current)
}

mod upgrade_replaces_binary_and_restarts_instances;

mod upgrade_preserves_stopped_instance_state;

mod upgrade_validates_registered_configs_before_binary_replace;

mod upgrade_no_restart_skips_manager;

mod upgrade_restart_failure_stops_remaining;

mod resolve_release_rejects_bad_inputs;

mod resolve_release_rejects_checksum_mismatch;

mod check_upgrade_available_reports_newer;

mod uninstall_removes_binary_and_receipt;

mod dry_run_rejects_already_installed;

mod fixture_http_enforces_size_bound_and_missing_url;

mod resolve_release_rejects_prerelease_and_bad_manifest;

mod upgrade_rejects_size_and_checksum_mismatch;

mod upgrade_options_production_and_load_receipt;

mod check_upgrade_available_when_blocked_and_current;

mod check_upgrade_available_propagates_resolve_failures;

mod resolve_latest_stable_tag_fail_closed_branches;

mod resolve_release_rejects_manifest_and_sums_corruption;

mod upgrade_rejects_equal_version_and_staged_version_mismatch;

mod write_staged_binary_and_atomic_replace_fail_closed;

mod verify_staged_version_rejects_bad_executables;

mod dry_run_rejects_unstable_current_version;

mod upgrade_options_production_resolves_on_host;

mod uninstall_rejects_package_manager_owned_path;

mod upgrade_rejects_artifact_checksum_mismatch;

mod parse_sha256sums_skips_blank_lines_and_rejects_empty_fields;

mod atomic_replace_rename_failure_and_failing_writer;

mod r5_batch1_and_batch2;

#[cfg(windows)]
mod windows_running_exe_replace_and_rollback;
