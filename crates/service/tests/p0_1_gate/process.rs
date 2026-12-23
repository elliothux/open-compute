use super::*;

pub(super) fn required_workerd() -> PathBuf {
    let path = std::env::var("OPEN_COMPUTE_TEST_WORKERD").unwrap_or_default();
    assert!(
        !path.is_empty(),
        "OPEN_COMPUTE_TEST_WORKERD is required; refusing to skip the Gate"
    );
    let p = PathBuf::from(path);
    assert!(
        p.is_absolute(),
        "OPEN_COMPUTE_TEST_WORKERD must be absolute"
    );
    assert!(p.is_file(), "OPEN_COMPUTE_TEST_WORKERD is not a file");
    p
}

pub(super) fn verify_workerd(lock: &RuntimeLock, binary: &Path) {
    let target = lock.current_target().expect("current target in lock").1;
    let bytes = fs::read(binary).expect("read workerd");
    let digest = hex::encode(Sha256::digest(&bytes));
    assert_eq!(
        digest, target.binary_sha256,
        "test workerd hash must match the formal lock"
    );
}

pub(super) fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

pub(super) fn http_status(port: u16, path: &str) -> Option<u16> {
    http_get(port, path).map(|(c, _)| c)
}

pub(super) fn http_get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let auth = if path.starts_with("/client/v4/") || path == "/metrics" {
        format!("Authorization: Bearer {ADMIN_TOKEN}\r\n")
    } else {
        String::new()
    };
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let code = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())?;
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Some((code, body))
}

pub(super) fn instance_runtime_healthy(status: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(status)
        .ok()
        .and_then(|body| {
            body["result"]["components"].as_array().map(|components| {
                components.iter().any(|component| {
                    component["name"] == "runtime" && component["state"] == "healthy"
                })
            })
        })
        == Some(true)
}

#[cfg(unix)]
pub(super) fn probe_workerd(socket: &Path) -> bool {
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else {
        return false;
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _ = stream
        .write_all(b"GET /internal/ready HTTP/1.1\r\nHost: runtime\r\nConnection: close\r\n\r\n");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.starts_with("HTTP/1.1 204")
}

#[cfg(windows)]
pub(super) fn windows_system_command(relative_path: &str, fallback: &str) -> Command {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(root).join("System32").join(relative_path);
        if candidate.is_file() {
            return Command::new(candidate);
        }
    }
    Command::new(fallback)
}

#[cfg(windows)]
pub(super) fn listen_addrs(pid: i32) -> Vec<(String, u16)> {
    if pid <= 0 {
        return Vec::new();
    }
    let pid_text = pid.to_string();
    let out = windows_system_command("netstat.exe", "netstat")
        .args(["-ano"])
        .stdin(Stdio::null())
        .output()
        .expect("netstat is required by the process Gate");
    assert!(
        out.status.success(),
        "netstat failed for pid {pid}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let mut addrs = Vec::new();
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 5
            || !fields[0].eq_ignore_ascii_case("TCP")
            || !fields[3].eq_ignore_ascii_case("LISTENING")
            || fields[4] != pid_text
        {
            continue;
        }
        let Some((host, port)) = fields[1].rsplit_once(':') else {
            continue;
        };
        if let Ok(port) = port.parse::<u16>()
            && port != 0
        {
            let entry = (host.to_owned(), port);
            if !addrs.contains(&entry) {
                addrs.push(entry);
            }
        }
    }
    addrs
}

#[cfg(windows)]
pub(super) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    trimmed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(windows)]
pub(super) fn http_status_addr(host: &str, port: u16, path: &str) -> Option<u16> {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    let ip: std::net::IpAddr = trimmed.parse().ok()?;
    let addr = std::net::SocketAddr::new(ip, port);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
}

pub(super) fn listen_ports(pid: i32) -> Vec<u16> {
    #[cfg(unix)]
    {
        let out = Command::new("/usr/sbin/lsof")
            .args(["-nP", "-p", &pid.to_string(), "-a", "-iTCP", "-sTCP:LISTEN"])
            .output()
            .or_else(|first| {
                Command::new("lsof")
                    .args(["-nP", "-p", &pid.to_string(), "-a", "-iTCP", "-sTCP:LISTEN"])
                    .output()
                    .map_err(|_| first)
            })
            .expect("lsof is required by the process Gate");
        let code = out.status.code();
        assert!(
            matches!(code, Some(0 | 1)),
            "lsof failed for pid {pid}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let mut ports = Vec::new();
        for line in text.lines().filter(|line| line.contains("(LISTEN)")) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let Some(listen_index) = fields.iter().position(|field| *field == "(LISTEN)") else {
                continue;
            };
            let Some(address) = listen_index
                .checked_sub(1)
                .and_then(|index| fields.get(index))
            else {
                continue;
            };
            let Some((_, port)) = address.rsplit_once(':') else {
                continue;
            };
            if let Ok(port) = port.parse::<u16>()
                && port != 0
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
        ports
    }
    #[cfg(windows)]
    {
        let mut ports = Vec::new();
        for (_, port) in listen_addrs(pid) {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
        ports
    }
}

pub(super) fn health_port_from(ports: &[u16]) -> Option<u16> {
    ports
        .iter()
        .copied()
        .find(|&port| http_status(port, "/health/live") == Some(200))
}

pub(super) fn public_health_port(pid: i32) -> Option<u16> {
    health_port_from(&listen_ports(pid))
}

pub(super) fn respond_once(listener: TcpListener, status: u16) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept health probe");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set probe read timeout");
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let reason = if status == 200 { "OK" } else { "Not Found" };
        write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .expect("write health response");
    })
}

#[cfg(unix)]
pub(super) fn staged_executable(pid: i32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("lsof")
            .args(["-p", &pid.to_string(), "-a", "-d", "txt", "-Fn"])
            .stdin(Stdio::null())
            .output()
            .expect("lsof is required by the process Gate");
        assert!(out.status.success(), "lsof failed for workerd pid {pid}");
        let text = String::from_utf8(out.stdout).expect("lsof output must be UTF-8");
        text.lines()
            .filter_map(|line| line.strip_prefix('n'))
            .map(PathBuf::from)
            .find(|path| {
                path.file_name().is_some_and(|name| name == "workerd")
                    && path
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|name| name.to_string_lossy().starts_with("oc-exec-"))
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

pub(super) fn staging_directories() -> BTreeSet<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        fs::read_dir(std::env::temp_dir())
            .expect("inspect temporary directory")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("oc-exec-"))
            .map(|entry| entry.path())
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        BTreeSet::new()
    }
}

pub(super) fn child_pids(parent: i32) -> Vec<i32> {
    #[cfg(unix)]
    {
        let out = Command::new("pgrep")
            .args(["-P", &parent.to_string()])
            .output()
            .expect("pgrep is required by the process Gate");
        match out.status.code() {
            Some(0) => {}
            Some(1) => return Vec::new(),
            code => panic!(
                "pgrep failed for parent {parent} with {code:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| {
                line.trim()
                    .parse()
                    .unwrap_or_else(|_| panic!("pgrep returned a non-PID line: {line:?}"))
            })
            .collect()
    }
    #[cfg(windows)]
    {
        if parent <= 0 {
            return Vec::new();
        }
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId = {parent}' -ErrorAction Stop | ForEach-Object {{ $_.ProcessId }}"
        );
        let out =
            windows_system_command(r"WindowsPowerShell\v1.0\powershell.exe", "powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdin(Stdio::null())
                .output();
        let out = match out {
            Ok(out) => out,
            Err(err) if std::thread::panicking() => {
                eprintln!("child_pids failed during unwind for parent {parent}: {err}");
                return Vec::new();
            }
            Err(err) => panic!("powershell is required by the process Gate: {err}"),
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if std::thread::panicking() {
                eprintln!(
                    "child_pids query failed during unwind for parent {parent} ({:?}): {stderr}",
                    out.status.code()
                );
                return Vec::new();
            }
            panic!(
                "Get-CimInstance failed for parent {parent} with {:?}: {stderr}",
                out.status.code()
            );
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.parse()
                    .unwrap_or_else(|_| panic!("Get-CimInstance returned a non-PID line: {line:?}"))
            })
            .collect()
    }
}

pub(super) fn leased_workerd_pid(data: &Path, parent: i32) -> i32 {
    let lease: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("runtime/child.lease")).unwrap()).unwrap();
    let pid = lease["pgid"]
        .as_i64()
        .and_then(|pid| i32::try_from(pid).ok())
        .unwrap();
    assert!(pid > 1 && lease["pgid"].as_i64() == Some(i64::from(pid)));
    assert!(
        child_pids(parent).contains(&pid),
        "leased workerd is not a child"
    );
    pid
}

pub(super) fn pid_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, test_kill_process};
        let raw = Pid::from_raw(pid).expect("tracked PID must be positive");
        match test_kill_process(raw) {
            Ok(()) => true,
            Err(err) if err == rustix::io::Errno::SRCH => false,
            Err(err) => panic!("failed to probe pid {pid}: {err}"),
        }
    }
    #[cfg(windows)]
    {
        u32::try_from(pid).is_ok_and(common::pid_alive)
    }
}

pub(super) fn signal_kill(pid: i32) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        if let Some(raw) = Pid::from_raw(pid) {
            let _ = kill_process(raw, Signal::KILL);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(raw) = u32::try_from(pid) {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &raw.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(unix)]
pub(super) fn signal_term(pid: i32) {
    use rustix::process::{Pid, Signal, kill_process};
    if let Some(raw) = Pid::from_raw(pid) {
        let _ = kill_process(raw, Signal::TERM);
    }
}

pub(super) fn signal_cont(pid: i32) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        if let Some(raw) = Pid::from_raw(pid) {
            let _ = kill_process(raw, Signal::CONT);
        }
    }
    #[cfg(windows)]
    {
        let raw = u32::try_from(pid).expect("tracked PID must be positive");
        assert!(raw > 0, "tracked PID must be positive");
        let _ = open_compute_host::resume_process(raw);
    }
}

pub(super) fn stop_process(pid: i32) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        let raw = Pid::from_raw(pid).expect("tracked PID must be positive");
        kill_process(raw, Signal::STOP).expect("SIGSTOP the tracked process");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps is required by the process Gate");
            let state = String::from_utf8_lossy(&output.stdout);
            if output.status.success() && state.trim_start().starts_with('T') {
                return;
            }
            assert!(pid_alive(pid), "process exited before SIGSTOP took effect");
            assert!(Instant::now() < deadline, "process did not stop: {state:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(windows)]
    {
        let raw = u32::try_from(pid).expect("tracked PID must be positive");
        assert!(raw > 0, "tracked PID must be positive");
        open_compute_host::suspend_process(raw).expect("suspend the tracked process");
    }
}

pub(super) fn assert_gone(pid: i32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) {
        if Instant::now() >= deadline {
            panic!("{what} pid {pid} still live after wait deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn note_tree(round: &mut Round, pid: i32) {
    round.tracked_pids.push(pid);
    for c in child_pids(pid) {
        round.tracked_pids.push(c);
        round.tracked_ports.extend(listen_ports(c));
    }
    round.tracked_ports.extend(listen_ports(pid));
}

pub(super) fn assert_round_preflight(s3: &MockS3, prefix: &str) {
    let rec: Vec<_> = s3
        .recorded()
        .into_iter()
        .filter(|r| r.path.contains(prefix.trim_end_matches('/')) && r.path.contains("preflight"))
        .collect();
    let methods: Vec<_> = rec.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(
        methods,
        ["PUT", "HEAD", "HEAD", "GET", "DELETE", "HEAD"],
        "round prefix {prefix} methods {methods:?}"
    );
    assert!(rec.iter().all(|r| r.has_authorization));
    let leftover: Vec<_> = s3
        .keys()
        .into_iter()
        .filter(|k| k.contains("preflight") && k.contains(prefix.trim_end_matches('/')))
        .collect();
    assert!(leftover.is_empty(), "canary left behind {leftover:?}");
}

pub(super) fn kill_tree(pid: i32) {
    for c in child_pids(pid) {
        kill_tree(c);
    }
    signal_kill(pid);
}

pub(super) fn instance_id(data: &Path) -> String {
    let raw = fs::read(data.join("platform.lock")).expect("lock metadata");
    let v: serde_json::Value = serde_json::from_slice(&raw).expect("lock json");
    v.get("instance_id")
        .and_then(|x| x.as_str())
        .expect("instance_id")
        .to_owned()
}

pub(super) fn wait_path(path: &Path, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {}", path.display());
}
