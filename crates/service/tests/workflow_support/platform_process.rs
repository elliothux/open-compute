//! Shared real ocd process ownership and private failure evidence for Workflow Gates.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

#[allow(
    dead_code,
    reason = "shared test support is consumed by a subset of integration targets"
)]
pub(crate) const ADMIN_TOKEN: &str = "workflow-admin";

pub(crate) type Client =
    hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

pub(crate) async fn response(
    client: &Client,
    address: SocketAddr,
    host: &str,
    path: &str,
    method: &str,
) -> Result<axum::http::Response<hyper::body::Incoming>, ()> {
    let request = Request::builder()
        .method(method)
        .uri(format!("http://{address}{path}"))
        .header("host", host)
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), client.request(request))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

pub(crate) async fn tenant_json(
    client: &Client,
    address: SocketAddr,
    host: &str,
    path: &str,
) -> serde_json::Value {
    let response = response(client, address, host, path, "POST").await.unwrap();
    assert_eq!(response.status(), 200);
    let bytes = to_bytes(Body::new(response.into_body()), 65536)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn admin_response(
    client: &Client,
    address: SocketAddr,
    path: &str,
) -> Result<axum::http::Response<hyper::body::Incoming>, ()> {
    let request = Request::builder()
        .method("GET")
        .uri(format!("http://{address}{path}"))
        .header("host", address.to_string())
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), client.request(request))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

pub(crate) struct Process(pub(crate) Child, PathBuf, Arc<tempfile::TempDir>);

pub(crate) struct ProcessConfig {
    path: PathBuf,
    ocd_root: Arc<tempfile::TempDir>,
}

impl AsRef<Path> for ProcessConfig {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for ProcessConfig {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl Process {
    #[allow(dead_code, reason = "only restart Gates use this method")]
    pub(crate) fn restart(&mut self, config: &Path, log: &Path) {
        assert!(
            self.0.try_wait().unwrap().is_some(),
            "ocd must exit before restart"
        );
        let parsed =
            open_compute_core::PlatformConfig::from_toml_str(&fs::read_to_string(config).unwrap())
                .unwrap();
        assert_eq!(parsed.data.path.join("runtime/child.lease"), self.1);
        // Keep the cleanup guard alive across generations. The new daemon must
        // recover its orphan itself, without racing the old guard's Drop.
        self.0 = spawn_child(config, &self.2, log);
    }

    #[allow(
        dead_code,
        reason = "only process Gates that require graceful exit call this"
    )]
    pub(crate) async fn stop(&mut self) {
        let runtime_pid = lease_pid(&self.1);
        #[cfg(unix)]
        {
            use rustix::process::{Pid, Signal, kill_process};
            let pid = Pid::from_raw(self.0.id() as i32).expect("ocd PID must be positive");
            kill_process(pid, Signal::TERM).expect("signal ocd for graceful shutdown");
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(status) = self.0.try_wait().expect("wait for ocd shutdown") {
                    assert!(status.success(), "ocd graceful shutdown failed: {status}");
                    break;
                }
                assert!(Instant::now() < deadline, "ocd graceful shutdown timed out");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                !self.1.exists(),
                "normal shutdown left the workerd child lease"
            );
        }
        #[cfg(windows)]
        {
            let user_root = self.2.path().join("user");
            let shutdown_req = request_shutdown_daemon_windows(&user_root).await;
            if let Err(err) = shutdown_req {
                let _ = self.0.kill();
                let _ = self.0.wait();
                let _ = open_compute_runtime::recover_orphan_for_test(&self.1);
                panic!("failed to request graceful ocd shutdown: {err}");
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(status) = self.0.try_wait().expect("wait for ocd shutdown") {
                    assert!(status.success(), "ocd graceful shutdown failed: {status}");
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                    let _ = open_compute_runtime::recover_orphan_for_test(&self.1);
                    panic!("ocd graceful shutdown timed out");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                !self.1.exists(),
                "normal shutdown left the workerd child lease"
            );
        }
        assert_pid_gone(runtime_pid, "stock workerd after ocd shutdown");
    }
}

#[cfg(windows)]
async fn request_shutdown_daemon_windows(user_root: &Path) -> Result<(), String> {
    let same = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    };
    let role = if open_compute_host::system_data_root()
        .ok()
        .is_some_and(|sys| same(&sys, user_root))
    {
        "system".to_owned()
    } else if open_compute_host::user_data_root()
        .ok()
        .is_some_and(|usr| same(&usr, user_root))
    {
        let sid = open_compute_host::current_user_sid()
            .map_err(|e| format!("resolve current user SID: {e}"))?;
        format!("user-{sid}")
    } else {
        let hash = blake3::hash(user_root.to_string_lossy().as_bytes()).to_hex();
        format!("test-{}", &hash[..16])
    };
    let pipe = open_compute_host::build_pipe_name(&role, "daemon")
        .map_err(|e| format!("build daemon pipe name: {e}"))?;
    let stream = open_compute_host::LocalPipeClient::connect(&pipe, Duration::from_secs(5))
        .await
        .map_err(|e| format!("connect daemon control pipe {pipe}: {e}"))?;
    let reply = open_compute_host::client_exchange_line(
        stream,
        br#"{"op":"shutdown_daemon"}"#,
        open_compute_host::DEFAULT_MAX_LINE_BYTES,
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| format!("exchange shutdown_daemon: {e}"))?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&reply).map_err(|e| format!("parse shutdown response: {e}"))?;
    if parsed["ok"].as_bool() == Some(true) {
        Ok(())
    } else {
        Err(format!("daemon rejected shutdown_daemon: {parsed}"))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
        if std::thread::panicking() {
            let _ = fs::copy(
                self.2.path().join("user/ocd.toml"),
                self.1
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::parent)
                    .unwrap()
                    .join("ocd.toml"),
            );
        }
        // Recover only the formally identified child before failure evidence
        // is retained or successful temporary state is removed.
        if let Err(error) = open_compute_runtime::recover_orphan_for_test(&self.1) {
            if std::thread::panicking() {
                eprintln!("Workflow Gate orphan cleanup failed: {}", error.code());
            } else {
                panic!("Workflow Gate orphan cleanup failed: {}", error.code());
            }
        }
    }
}

fn lease_pid(path: &Path) -> i32 {
    let bytes = fs::read(path).expect("ready ocd must own a workerd child lease");
    let lease: serde_json::Value =
        serde_json::from_slice(&bytes).expect("workerd child lease must be valid JSON");
    let pid = lease["pgid"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .expect("workerd child lease must contain a PID");
    assert!(pid > 1, "workerd child PID must be signal-safe");
    pid
}

fn assert_pid_gone(pid: i32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    #[cfg(unix)]
    {
        use rustix::process::{Pid, test_kill_process};
        let pid = Pid::from_raw(pid).expect("tracked PID must be positive");
        loop {
            match test_kill_process(pid) {
                Err(error) if error == rustix::io::Errno::SRCH => return,
                Ok(()) => {}
                Err(error) => panic!("failed to inspect {what}: {error}"),
            }
            assert!(Instant::now() < deadline, "{what} is still live");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(windows)]
    {
        let Ok(raw) = u32::try_from(pid) else {
            panic!("invalid tracked PID {pid} for {what}");
        };
        loop {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {raw}"), "/NH", "/FO", "CSV"])
                .output()
                .expect("tasklist inspect process");
            let text = String::from_utf8_lossy(&output.stdout);
            if !text.contains(&format!("\"{raw}\"")) {
                return;
            }
            assert!(Instant::now() < deadline, "{what} is still live");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn set_private_file(path: &Path) {
    open_compute_host::set_private_file_permissions(path).expect("set private file permissions");
}
pub(crate) struct Evidence(pub(crate) Option<tempfile::TempDir>);
impl Drop for Evidence {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(temp) = self.0.take()
        {
            let path = temp.keep();
            let failed = path.parent().unwrap().join("failed");
            let _ = fs::create_dir_all(&failed);
            let _ = fs::rename(&path, failed.join(path.file_name().unwrap()));
        }
    }
}

pub(crate) fn address() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

// This shared test-support module is compiled into gates that need only one listener.
#[allow(
    dead_code,
    reason = "shared test support is consumed by a subset of integration targets"
)]
pub(crate) fn distinct_addresses() -> (SocketAddr, SocketAddr) {
    let public = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let admin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let public_addr = public.local_addr().unwrap();
    let admin_addr = admin.local_addr().unwrap();
    assert_ne!(
        public_addr, admin_addr,
        "public and admin listeners must be distinct"
    );
    (public_addr, admin_addr)
}

pub(crate) fn spawn(config: &ProcessConfig, log: &Path) -> Process {
    let parsed =
        open_compute_core::PlatformConfig::from_toml_str(&fs::read_to_string(config).unwrap())
            .unwrap();
    Process(
        spawn_child(config, &config.ocd_root, log),
        parsed.data.path.join("runtime/child.lease"),
        config.ocd_root.clone(),
    )
}

fn spawn_child(config: &Path, ocd_root: &tempfile::TempDir, log: &Path) -> Child {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let output = options.open(log).unwrap();
    #[cfg(windows)]
    set_private_file(log);
    Command::new(env!("CARGO_BIN_EXE_ocd"))
        .arg("run")
        .env(
            "XDG_STATE_HOME",
            config.parent().expect("config parent").join("state"),
        )
        .env("HOME", config.parent().expect("config parent").join("home"))
        .env("OPEN_COMPUTE_TEST_OCD_ROOT", ocd_root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(output)
        .spawn()
        .unwrap()
}

pub(crate) async fn ready(client: &Client, admin: SocketAddr, child: &mut Process) {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("ocd exited before readiness: {status}");
        }
        if response(client, admin, &admin.to_string(), "/health/ready", "GET")
            .await
            .is_ok_and(|r| r.status() == 200)
            && let Ok(status) = admin_response(client, admin, "/operator/api/instances").await
            && status.status() == 200
        {
            let bytes = to_bytes(Body::new(status.into_body()), 65536)
                .await
                .unwrap();
            let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let instances = listed["instances"].as_array().unwrap();
            assert_eq!(instances.len(), 1, "Workflow Gate needs one instance");
            if instances[0]["state"] == "running" {
                return;
            }
            assert_ne!(instances[0]["state"], "failed", "{listed}");
        }
        if Instant::now() >= deadline {
            let status = admin_response(client, admin, "/client/v4/open-compute/system/status")
                .await
                .unwrap();
            let bytes = to_bytes(Body::new(status.into_body()), 65536)
                .await
                .unwrap();
            panic!(
                "process readiness timed out: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) fn config(
    root: &Path,
    data: &Path,
    endpoint: &str,
    public: SocketAddr,
    admin: SocketAddr,
) -> ProcessConfig {
    let key = root.join("access-key");
    let secret = root.join("secret-key");
    fs::write(&key, "AKIAEXAMPLEKEYID01").unwrap();
    fs::write(&secret, "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY").unwrap();
    for path in [&key, &secret] {
        set_private_file(path);
    }
    let admin_token = root.join("admin.token");
    let deployer_token = root.join("deployer.token");
    let read_only_token = root.join("read-only.token");
    fs::write(&admin_token, b"workflow-admin\n").unwrap();
    fs::write(&deployer_token, b"workflow-deployer\n").unwrap();
    fs::write(&read_only_token, b"workflow-read-only\n").unwrap();
    set_private_file(&admin_token);
    set_private_file(&deployer_token);
    set_private_file(&read_only_token);
    let config = root.join("process.toml");
    fs::write(
        &config,
        format!(
            r#"
[auth]
[auth.deployer_auth]
file = {deployer_token}

[auth.read_only_auth]
file = {read_only_token}

[data]
path = {data_dir}
master_key_file = {master_key_file}
[storage]
backend = "s3"
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "open-compute"
prefix = "system/"
force_path_style = true
access_key_id_file = {access_key}
secret_access_key_file = {secret_key}
max_retries = 1
[runtime]
startup_timeout_ms = 20000
shutdown_grace_ms = 500
[durable_objects]
disk_stop_writes_free_bytes = 1
disk_degraded_free_bytes = 2
[workflows]
lease_ms = 6000
heartbeat_ms = 1000
dispatch_timeout_ms = 300000
recovery_backoff_ms = 100
"#,
            deployer_token = toml::Value::String(deployer_token.display().to_string()),
            read_only_token = toml::Value::String(read_only_token.display().to_string()),
            data_dir = toml::Value::String(data.display().to_string()),
            master_key_file =
                toml::Value::String(data.join("keys/master.key").display().to_string()),
            endpoint = endpoint,
            access_key = toml::Value::String(key.display().to_string()),
            secret_key = toml::Value::String(secret.display().to_string()),
        ),
    )
    .unwrap();
    set_private_file(&config);
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    let ocd_root = Arc::new({
        let mut builder = tempfile::Builder::new();
        builder.prefix("ocd-");
        #[cfg(unix)]
        let dir = builder.tempdir_in("/tmp");
        #[cfg(windows)]
        let dir = builder.tempdir();
        dir.unwrap()
    });
    let user_root = ocd_root.path().join("user");
    fs::create_dir(&user_root).unwrap();
    let manifest = user_root.join("ocd.toml");
    fs::write(
        &manifest,
        format!("[server]\npublic_bind = \"{public}\"\nadmin_bind = \"{admin}\"\nadmin_auth = {{ file = {:?} }}\n", admin_token.display().to_string()),
    )
    .unwrap();
    set_private_file(&manifest);
    InstanceRegistry::with_roots(ocd_root.path().join("system"), user_root)
        .register(&config, ServiceScope::User, SystemTime::now())
        .unwrap();
    ProcessConfig {
        path: config,
        ocd_root,
    }
}

#[allow(
    dead_code,
    reason = "shared test support is consumed by a subset of integration targets"
)]
pub(crate) struct PortableProcess {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    lease_path: PathBuf,
    origin: String,
    account_id: String,
    deployer_token: String,
    log_path: PathBuf,
    _data_dir: tempfile::TempDir,
    _stdout_thread: Option<std::thread::JoinHandle<()>>,
}

#[allow(
    dead_code,
    reason = "shared test support is consumed by a subset of integration targets"
)]
impl PortableProcess {
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account_id
    }

    pub(crate) fn deployer_token(&self) -> &str {
        &self.deployer_token
    }

    pub(crate) async fn stop(&mut self) {
        let runtime_pid = lease_pid(&self.lease_path);
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for ocd portable exit") {
                assert!(
                    status.success(),
                    "ocd portable graceful shutdown failed: {status}\nstderr={}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "ocd portable graceful shutdown timed out\nstderr={}",
                fs::read_to_string(&self.log_path).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !self.lease_path.exists(),
            "normal portable shutdown left the workerd child lease"
        );
        assert_pid_gone(runtime_pid, "stock workerd after ocd portable shutdown");
    }
}

impl Drop for PortableProcess {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Err(error) = open_compute_runtime::recover_orphan_for_test(&self.lease_path) {
            if std::thread::panicking() {
                eprintln!("portable gate orphan cleanup failed: {}", error.code());
            } else {
                panic!("portable gate orphan cleanup failed: {}", error.code());
            }
        }
    }
}

#[allow(
    dead_code,
    reason = "shared test support is consumed by a subset of integration targets"
)]
pub(crate) fn spawn_portable(log: &Path) -> PortableProcess {
    use std::io::{BufRead, BufReader};

    let data_dir = {
        let mut builder = tempfile::Builder::new();
        builder.prefix("ocd-p-");
        #[cfg(unix)]
        let dir = builder.tempdir_in("/tmp");
        #[cfg(windows)]
        let dir = builder.tempdir();
        dir.unwrap()
    };
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let stderr_file = options.open(log).unwrap();
    #[cfg(windows)]
    set_private_file(log);

    let mut child = Command::new(env!("CARGO_BIN_EXE_ocd"))
        .args(["portable", "--data-dir"])
        .arg(data_dir.path())
        .args(["--listen", "127.0.0.1:0", "--lifetime-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr_file)
        .spawn()
        .expect("spawn ocd portable");
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("ocd portable stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send(std::mem::take(&mut line));
        }
    });
    let line = rx
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| {
            let status = child.try_wait().ok().flatten();
            let _ = child.kill();
            let _ = child.wait();
            let stderr = fs::read_to_string(log).unwrap_or_default();
            panic!("ocd portable did not emit ready (status={status:?}): {stderr}");
        });
    let event: serde_json::Value =
        serde_json::from_str(line.trim_end()).expect("ocd portable ready JSON");
    assert_eq!(event["v"], 1, "unexpected portable ready version: {event}");
    assert_eq!(
        event["event"], "ready",
        "unexpected portable event: {event}"
    );
    let account_id = event["instanceId"]
        .as_str()
        .expect("portable ready instanceId")
        .to_owned();
    let origin = event["origin"]
        .as_str()
        .expect("portable ready origin")
        .to_owned();
    let deployer_token = fs::read_to_string(data_dir.path().join("run/keys/deployer.token"))
        .expect("read portable deployer token")
        .trim()
        .to_owned();
    assert!(!deployer_token.is_empty());
    let lease_path = data_dir.path().join("data/runtime/child.lease");
    PortableProcess {
        child,
        stdin,
        lease_path,
        origin,
        account_id,
        deployer_token,
        log_path: log.to_owned(),
        _data_dir: data_dir,
        _stdout_thread: Some(stdout_thread),
    }
}
