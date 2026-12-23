use super::*;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }

    fn wait_for_exit(mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.0.take().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for child process to exit"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn holdable_binary(version: &str) -> Vec<u8> {
    let key = format!("holdable:{version}");
    let source = format!(
        r#"using System;
using System.IO;
using System.Threading;
class Program {{
    static int Main(string[] args) {{
        if (args.Length > 0 && args[0] == "--version") {{
            Console.WriteLine("ocd {version}");
            return 0;
        }}
        if (args.Length == 3 && args[0] == "--hold") {{
            File.WriteAllText(args[1], "ready");
            while (!File.Exists(args[2])) {{
                Thread.Sleep(50);
            }}
            return 0;
        }}
        return 0;
    }}
}}
"#
    );
    compile_cs_exe(&key, &source)
}

fn old_binary_siblings(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            is_old_binary_name(name).then(|| entry.path())
        })
        .collect()
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn invoke_version(exe: &Path) -> String {
    let output = Command::new(exe).arg("--version").output().unwrap();
    assert!(output.status.success(), "--version failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn windows_running_exe_replace_rollback_and_cleanup() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join("ocd.exe");
    let v1 = holdable_binary("0.1.0");
    let v2 = holdable_binary("0.2.0");
    write_executable_file(&binary_path, &v1);

    // Seed a stale `.ocd-old-{uuid}.exe` sibling to confirm subsequent replacement sweeps it.
    let stale_old = bin_dir.join(staged_binary_name(".ocd-old"));
    assert!(is_old_binary_name(
        stale_old.file_name().unwrap().to_str().unwrap()
    ));
    assert!(!is_old_binary_name(".ocd-old-not-a-uuid.exe"));
    assert!(!is_old_binary_name("ocd.exe"));
    fs::write(&stale_old, b"stale").unwrap();

    // Spawn v1 so NTFS keeps its image mapped during replacement and rollback.
    let ready = temp.path().join("ready.flag");
    let stop = temp.path().join("stop.flag");
    let mut child = ChildGuard(Some(
        Command::new(&binary_path)
            .args(["--hold"])
            .arg(&ready)
            .arg(&stop)
            .spawn()
            .unwrap(),
    ));
    wait_for_file(&ready, Duration::from_secs(10));
    assert!(child.wait_mut().try_wait().unwrap().is_none());

    // Replace running v1 with v2 via rename-aside.
    let staged_v2 = bin_dir.join(staged_binary_name(".ocd-upgrade"));
    assert!(
        staged_v2
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".exe")
    );
    write_staged_binary(&staged_v2, &v2).unwrap();
    verify_staged_version(&staged_v2, "0.2.0").unwrap();
    atomic_replace_binary(&staged_v2, &binary_path).unwrap();

    assert!(!stale_old.exists(), "stale .ocd-old-*.exe must be swept");
    assert!(
        child.wait_mut().try_wait().unwrap().is_none(),
        "running v1 process must remain alive after rename-aside replacement"
    );
    assert!(invoke_version(&binary_path).contains("ocd 0.2.0"));
    assert!(
        !old_binary_siblings(&bin_dir).is_empty(),
        "mapped v1 image should remain as .ocd-old-*.exe while v1 is still running"
    );

    // Roll back to v1 while v1 is still alive.
    let staged_restore = bin_dir.join(staged_binary_name(".ocd-restore"));
    assert!(
        staged_restore
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".exe")
    );
    write_staged_binary(&staged_restore, &v1).unwrap();
    verify_staged_version(&staged_restore, "0.1.0").unwrap();
    atomic_replace_binary(&staged_restore, &binary_path).unwrap();

    assert!(
        child.wait_mut().try_wait().unwrap().is_none(),
        "running v1 process must remain alive after rollback"
    );
    assert!(invoke_version(&binary_path).contains("ocd 0.1.0"));

    // Missing staged binary must fail closed without disturbing `binary_path`.
    let missing = bin_dir.join(staged_binary_name(".ocd-upgrade"));
    let err = atomic_replace_binary(&missing, &binary_path).unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert!(invoke_version(&binary_path).contains("ocd 0.1.0"));

    // Stop v1 and verify stale `.ocd-old-*.exe` siblings are completely removed.
    fs::write(&stop, b"stop").unwrap();
    let status = child.wait_for_exit(Duration::from_secs(10));
    assert!(status.success());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        sweep_stale_old_binaries(&bin_dir);
        if old_binary_siblings(&bin_dir).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "leftover .ocd-old-*.exe files remained after v1 exited: {:?}",
            old_binary_siblings(&bin_dir)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn windows_uninstall_fails_honestly_when_binary_is_running() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join("ocd.exe");
    write_executable_file(&binary_path, &holdable_binary("0.1.0"));
    let receipt_path = temp.path().join("ocd/install-receipt.json");
    write_receipt(
        &receipt_path,
        &InstallReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            version: "0.1.0".to_owned(),
            target: host_target().to_owned(),
            binary_path: binary_path.to_string_lossy().into_owned(),
            method: "install.ps1".to_owned(),
            source: "test://current".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();
    let registry = InstanceRegistry::with_roots(
        temp.path().join("registry/system"),
        temp.path().join("registry/user"),
    );
    let ready = temp.path().join("ready.flag");
    let stop = temp.path().join("stop.flag");
    let child = ChildGuard(Some(
        Command::new(&binary_path)
            .args(["--hold"])
            .arg(&ready)
            .arg(&stop)
            .spawn()
            .unwrap(),
    ));
    wait_for_file(&ready, Duration::from_secs(10));

    let mut out = Vec::new();
    let err = run_uninstall(
        &receipt_path,
        &binary_path,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert!(err.message().contains("currently running or in use"));
    assert!(!String::from_utf8(out).unwrap().contains("UNINSTALL_OK"));
    assert!(binary_path.exists());
    assert!(receipt_path.exists());

    fs::write(&stop, b"stop").unwrap();
    let status = child.wait_for_exit(Duration::from_secs(10));
    assert!(status.success());
}

#[test]
#[ignore = "invoked by windows_uninstall_self_deletes_running_exe on a copied test binary"]
fn windows_uninstall_self_delete_child_helper() {
    let root = PathBuf::from(
        std::env::var_os("OCD_TEST_SELF_UNINSTALL_ROOT")
            .expect("OCD_TEST_SELF_UNINSTALL_ROOT must be set"),
    );
    let self_exe =
        crate::config_load::canonicalize_path(&std::env::current_exe().unwrap()).unwrap();
    let receipt_path = root.join("ocd/install-receipt.json");
    let registry =
        InstanceRegistry::with_roots(root.join("registry/system"), root.join("registry/user"));
    let mut out = Vec::new();
    run_uninstall(
        &receipt_path,
        &self_exe,
        &registry,
        &FakeServiceManager::default(),
        ServiceScope::User,
        UninstallOptions::default(),
        &mut out,
    )
    .unwrap();
    let stdout = String::from_utf8(out).unwrap();
    assert!(
        stdout.contains("UNINSTALL_OK"),
        "unexpected output: {stdout}"
    );
    assert!(
        !stdout.contains("UNINSTALL_CLEANUP_PENDING"),
        "expected self-delete helper to be scheduled: {stdout}"
    );
    assert!(
        !self_exe.exists(),
        "self exe must be moved aside immediately"
    );
    assert!(!receipt_path.exists(), "install receipt must be removed");
}

#[test]
fn windows_uninstall_self_deletes_running_exe() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin (self & test)");
    fs::create_dir_all(&bin_dir).unwrap();
    let copied_exe = bin_dir.join("ocd.exe");
    let current_exe =
        crate::config_load::canonicalize_path(&std::env::current_exe().unwrap()).unwrap();
    fs::copy(&current_exe, &copied_exe).unwrap();
    let canonical_exe = crate::config_load::canonicalize_path(&copied_exe).unwrap();

    assert!(is_current_executable(&current_exe));
    assert!(!is_current_executable(&canonical_exe));

    let receipt_path = temp.path().join("ocd/install-receipt.json");
    write_receipt(
        &receipt_path,
        &InstallReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            version: "0.1.0".to_owned(),
            target: host_target().to_owned(),
            binary_path: canonical_exe.to_string_lossy().into_owned(),
            method: "install.ps1".to_owned(),
            source: "test://current".to_owned(),
            installed_at_ms: 1,
        },
    )
    .unwrap();

    // Seed a stale `.ocd-old-{uuid}.exe` sibling to confirm self-uninstall sweeps it too.
    let stale_old = bin_dir.join(staged_binary_name(".ocd-old"));
    fs::write(&stale_old, b"stale").unwrap();

    // Spawn the copied binary and capture stdout/stderr to confirm the detached helper
    // does not inherit pipe handles or block the parent.
    let mut child = ChildGuard(Some(
        Command::new(&copied_exe)
            .args([
                "--exact",
                "release_upgrade::tests::windows_running_exe_replace_and_rollback::windows_uninstall_self_delete_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("OCD_TEST_SELF_UNINSTALL_ROOT", temp.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "self-uninstall child failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(!copied_exe.exists(), "copied ocd.exe must be removed");
    assert!(!receipt_path.exists(), "install receipt must be removed");
    assert!(!stale_old.exists(), "stale .ocd-old-*.exe must be swept");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !old_binary_siblings(&bin_dir).is_empty() {
        assert!(
            Instant::now() < deadline,
            "detached self-delete helper left .ocd-old-*.exe behind: {:?}",
            old_binary_siblings(&bin_dir)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn windows_uninstall_self_delete_rolls_back_when_receipt_removal_fails() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary_path = bin_dir.join("ocd.exe");
    fs::write(&binary_path, b"binary-bytes").unwrap();
    // A directory at `receipt_path` makes `fs::remove_file` fail deterministically on Windows.
    let receipt_dir = temp.path().join("ocd/install-receipt.json");
    fs::create_dir_all(&receipt_dir).unwrap();

    let err = remove_current_windows_executable(&binary_path, &receipt_dir).unwrap_err();
    assert_eq!(err.code(), ErrorCode::PathInvalid);
    assert_eq!(fs::read(&binary_path).unwrap(), b"binary-bytes");
    assert!(old_binary_siblings(&bin_dir).is_empty());
}
