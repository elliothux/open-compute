use super::*;

pub(super) async fn run() {
    #[cfg(unix)]
    run_unix().await;
    #[cfg(windows)]
    run_windows().await;
}

#[cfg(unix)]
async fn run_unix() {
    let workerd = required_workerd();
    let repo = repo_root();
    let lock_path = repo.join("packages/runtime/workerd.lock.json");
    let (lock, _) = load_runtime_lock(&lock_path).expect("lock");
    verify_workerd(&lock, &workerd);
    let staging_before = staging_directories();
    let s3 = MockS3::spawn("open-compute").await;
    let mut round = setup_round(90, &s3);
    let bin = env!("CARGO_BIN_EXE_ocd");
    let env_id = "OC_S3_ID_90";
    let env_secret = "OC_S3_SECRET_90";

    spawn_ocd(&mut round, bin, env_id, env_secret);
    wait_ready(&mut round, PLATFORM_READY_TIMEOUT_SECS);
    wait_path(&round.data.join("runtime/child.lease"), 10);
    let platform_pid = round.child.as_ref().unwrap().id() as i32;
    let workerd_pid = leased_workerd_pid(&round.data, platform_pid);
    let staged_executable = staged_executable(workerd_pid);
    note_tree(&mut round, platform_pid);

    let mut platform = round.child.take().unwrap();
    signal_kill(platform_pid);
    let _ = platform.wait();
    assert_gone(platform_pid, "SIGKILL ocd");
    assert!(pid_alive(workerd_pid), "fixture must create a live orphan");

    round.ok = true;
    drop(round);
    assert_gone(workerd_pid, "Round::drop recovered orphan");
    if let Some(path) = staged_executable {
        assert!(
            !path.exists(),
            "staged executable leaked {}",
            path.display()
        );
        assert!(
            !path.parent().unwrap().exists(),
            "staging directory leaked {}",
            path.parent().unwrap().display()
        );
    }
    assert_eq!(
        staging_directories(),
        staging_before,
        "orphan cleanup leaked a macOS executable staging directory"
    );
    drop(s3);
}

#[cfg(windows)]
struct SleeperGuard(Option<Child>);

#[cfg(windows)]
impl Drop for SleeperGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
fn process_creation_filetime(pid: u32) -> u64 {
    let script = format!("(Get-Process -Id {pid} -ErrorAction Stop).StartTime.ToFileTimeUtc()");
    let out = windows_system_command(r"WindowsPowerShell\v1.0\powershell.exe", "powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .output()
        .expect("query Windows process creation FILETIME");
    assert!(
        out.status.success(),
        "failed to query creation FILETIME for pid {pid}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .expect("FILETIME u64")
}

#[cfg(windows)]
async fn run_windows() {
    let workerd = required_workerd();
    let repo = repo_root();
    let lock_path = repo.join("packages/runtime/workerd.lock.json");
    let (lock, _) = load_runtime_lock(&lock_path).expect("lock");
    verify_workerd(&lock, &workerd);
    let s3 = MockS3::spawn("open-compute").await;
    let mut round = setup_round(90, &s3);
    let bin = env!("CARGO_BIN_EXE_ocd");
    let env_id = "OC_S3_ID_90";
    let env_secret = "OC_S3_SECRET_90";

    // (a) Kill ocd and confirm win_custody::Job (kill_on_close) reaps workerd immediately.
    spawn_ocd(&mut round, bin, env_id, env_secret);
    wait_ready(&mut round, PLATFORM_READY_TIMEOUT_SECS);
    let lease_path = round.data.join("runtime/child.lease");
    wait_path(&lease_path, 10);
    let platform_pid = round.child.as_ref().unwrap().id() as i32;
    let workerd_pid = leased_workerd_pid(&round.data, platform_pid);
    let live_lease: serde_json::Value =
        serde_json::from_slice(&fs::read(&lease_path).unwrap()).unwrap();
    assert!(
        live_lease["created_at_filetime"].is_u64(),
        "Windows child.lease must record created_at_filetime: {live_lease}"
    );
    note_tree(&mut round, platform_pid);

    let mut platform = round.child.take().unwrap();
    signal_kill(platform_pid);
    let _ = platform.wait();
    assert_gone(platform_pid, "SIGKILL ocd");
    assert_gone(
        workerd_pid,
        "workerd reaped via Job Object when ocd is killed",
    );

    // (b) Confirm Round::drop still reaps a live leaked lease holder outside any Job.
    let sleeper =
        windows_system_command(r"WindowsPowerShell\v1.0\powershell.exe", "powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn detached sleeper for stale lease recovery");
    let sleeper_pid_u32 = sleeper.id();
    let sleeper_pid = i32::try_from(sleeper_pid_u32).expect("sleeper PID fits in i32");
    let mut sleeper_guard = SleeperGuard(Some(sleeper));
    let created_at = process_creation_filetime(sleeper_pid_u32);
    let stale_lease = serde_json::json!({
        "pgid": sleeper_pid,
        "boot_id": "windows-filetime-lease",
        "created_at_filetime": created_at,
    });
    fs::create_dir_all(lease_path.parent().unwrap()).unwrap();
    fs::write(&lease_path, serde_json::to_vec(&stale_lease).unwrap()).unwrap();
    assert!(
        pid_alive(sleeper_pid),
        "fixture must keep stale lease holder alive"
    );

    // Confirm recover_orphan_for_test clears child.lease and child.staging explicitly.
    let cleanup_dir = tempfile::Builder::new()
        .prefix("oc-lease-clear-")
        .tempdir()
        .unwrap();
    let cleanup_lease = cleanup_dir.path().join("child.lease");
    let cleanup_staging = cleanup_dir.path().join("child.staging");
    fs::write(
        &cleanup_lease,
        serde_json::to_vec(&serde_json::json!({
            "pgid": sleeper_pid,
            "boot_id": "windows-filetime-lease",
            "created_at_filetime": created_at.wrapping_add(1),
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&cleanup_staging, b"{}").unwrap();
    recover_orphan_for_test(&cleanup_lease).expect("recover_orphan_for_test clears stale files");
    assert!(!cleanup_lease.exists(), "child.lease must be removed");
    assert!(!cleanup_staging.exists(), "child.staging must be removed");
    assert!(
        pid_alive(sleeper_pid),
        "mismatched created_at_filetime must not kill the sleeper"
    );

    round.ok = true;
    drop(round);
    assert_gone(sleeper_pid, "Round::drop recovered stale lease holder");
    if let Some(mut child) = sleeper_guard.0.take() {
        let _ = child.wait();
    }
    drop(s3);
}
