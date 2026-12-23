use super::*;
use std::io::{BufRead, BufReader};

pub(super) async fn run() {
    let bin = env!("CARGO_BIN_EXE_ocd");
    let s3 = MockS3::spawn("open-compute").await;
    let mut round = setup_round(99, &s3);
    let env_id = "OC_S3_ID_PORTABLE";
    let env_secret = "OC_S3_SECRET_PORTABLE";

    spawn_ocd(&mut round, bin, env_id, env_secret);
    let daemon_pid = round.child.as_ref().unwrap().id() as i32;
    let deadline = Instant::now() + Duration::from_secs(PLATFORM_READY_TIMEOUT_SECS);
    let mut daemon_port = None;
    let mut ready_ok = false;
    while Instant::now() < deadline {
        if daemon_port.is_none() {
            daemon_port = public_health_port(daemon_pid);
        }
        if let Some(port) = daemon_port
            && http_status(port, "/health/live") == Some(200)
            && http_status(port, "/health/ready") == Some(200)
        {
            ready_ok = true;
            break;
        }
        if let Some(status) = round.child.as_mut().unwrap().try_wait().unwrap() {
            panic!(
                "daemon exited before readiness with {status}; stderr={}",
                read_lossy(&round.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready_ok, "daemon did not become ready");
    let daemon_port = daemon_port.expect("daemon port");
    note_tree(&mut round, daemon_pid);
    round.tracked_ports.push(daemon_port);

    let portable_dir = round._dir.path().join("portable-sidecar");
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", "")
        .env("TMPDIR", std::env::temp_dir());
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("TEMP", std::env::temp_dir())
            .env("TMP", std::env::temp_dir());
    }
    let mut portable = cmd
        .arg("portable")
        .arg("--data-dir")
        .arg(&portable_dir)
        .arg("--lifetime-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn portable sidecar");
    let mut stdout = BufReader::new(portable.stdout.take().unwrap());
    let mut line = String::new();
    let n = stdout.read_line(&mut line).expect("read ready line");
    assert!(n > 0 && n <= 4096, "unexpected ready length: {n}");
    let ready: serde_json::Value = serde_json::from_str(line.trim_end()).expect("ready json");
    assert_eq!(ready["v"], 1);
    assert_eq!(ready["event"], "ready");
    let portable_id = ready["instanceId"].as_str().unwrap();
    let daemon_id = instance_id(&round.data);
    assert_ne!(portable_id, daemon_id);
    let portable_port: u16 = ready["origin"]
        .as_str()
        .unwrap()
        .rsplit_once(':')
        .unwrap()
        .1
        .parse()
        .unwrap();
    assert_ne!(portable_port, daemon_port);
    assert_eq!(http_status(portable_port, "/health/ready"), Some(200));
    assert_eq!(http_status(daemon_port, "/health/ready"), Some(200));
    assert!(!portable_dir.join("ocd.toml").exists());

    // EOF triggers graceful shutdown and token deletion while daemon stays healthy.
    drop(portable.stdin.take());
    let stop_deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = portable.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < stop_deadline,
            "portable sidecar did not stop on EOF"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "portable exited with {status}");
    assert!(!portable_dir.join("run/keys/deployer.token").exists());
    assert_eq!(http_status(daemon_port, "/health/ready"), Some(200));

    term_and_wait(&mut round);
    assert_no_leaks(&round, &s3);
    round.ok = true;
}
