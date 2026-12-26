//! Portable Cloudflare recordings against an isolated, offline local daemon.

#[allow(dead_code, reason = "this Gate uses only process startup and shutdown")]
#[path = "workflow_support/platform_process.rs"]
mod platform_process;

use std::path::Path;
use std::time::Duration;

const MIN_RECORDED_FIXTURES: usize = 9;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portable_recordings_match_local_ocd() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("ocd.log");
    let mut process = platform_process::spawn_portable(&log);
    let deployer_token = process.deployer_token().to_owned();
    let mut command = tokio::process::Command::new("bun");
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TMP", "TEMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(windows)]
    for key in [
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = tokio::time::timeout(
        Duration::from_secs(1200),
        command
            .current_dir(&root)
            .args(["test/conformance/differential.ts", "--local"])
            .env("HOME", temp.path().join("home"))
            .env("OPEN_COMPUTE_ENDPOINT", process.origin())
            .env("OPEN_COMPUTE_PUBLIC_ENDPOINT", process.origin())
            .env("OPEN_COMPUTE_ACCOUNT_ID", process.account_id())
            .env("OPEN_COMPUTE_ADMIN_TOKEN", &deployer_token)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    process.stop().await;
    assert!(
        !output
            .stdout
            .windows(deployer_token.len())
            .any(|value| value == deployer_token.as_bytes()),
        "deployer token leaked into differential stdout"
    );
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout).expect("differential stdout must be UTF-8");
    let report_line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("differential stdout must emit a final JSON report line");
    let report: serde_json::Value = serde_json::from_str(report_line).unwrap_or_else(|err| {
        panic!("differential report line must be valid JSON ({err}): {report_line}")
    });
    assert_eq!(report["status"], "passed", "report={report}");
    let cases = report["cases"]
        .as_array()
        .expect("differential report must include cases array");
    assert!(
        cases.len() >= MIN_RECORDED_FIXTURES,
        "expected at least {MIN_RECORDED_FIXTURES} recorded contract fixtures, executed {}: {report}",
        cases.len()
    );
    assert!(
        cases.iter().all(|case| case["status"] == "passed"),
        "all recorded contract fixtures must pass: {report}"
    );
}
