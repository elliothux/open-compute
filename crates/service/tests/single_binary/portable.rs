//! P27 real-binary verification for `ocd portable`.

use super::*;
use std::io::{BufRead, BufReader, Write};

struct PortableProc {
    child: Child,
    stdout_lines: std::sync::mpsc::Receiver<String>,
    stderr_path: PathBuf,
    root: PathBuf,
    _stdout_thread: Option<std::thread::JoinHandle<()>>,
    stdin: Option<std::process::ChildStdin>,
    ready: Option<serde_json::Value>,
}

impl PortableProc {
    fn spawn(binary: &Path, root: &Path, args: &[&str], piped_stdin: bool) -> Self {
        let stderr_path = root
            .parent()
            .unwrap()
            .join(format!("portable-stderr-{}.log", uuid::Uuid::now_v7()));
        let stderr_file = common::open_private_append(&stderr_path);
        let sentinel = root.parent().unwrap().join("forbidden-global");
        let mut cmd = Command::new(binary);
        cmd.current_dir(binary.parent().unwrap())
            .env_clear()
            .env("PATH", "")
            .env("HOME", sentinel.join("home"))
            .env("XDG_CONFIG_HOME", sentinel.join("xdg-config"))
            .env("XDG_DATA_HOME", sentinel.join("xdg-data"))
            .env("XDG_STATE_HOME", sentinel.join("xdg-state"))
            .env("TMPDIR", std::env::temp_dir())
            .env("OPEN_COMPUTE_TEST_OCD_ROOT", sentinel.join("test-ocd"));
        #[cfg(windows)]
        {
            for key in ["SystemRoot", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            cmd.env("LOCALAPPDATA", sentinel.join("local-app-data"))
                .env("APPDATA", sentinel.join("app-data"))
                .env("USERPROFILE", sentinel.join("user-profile"))
                .env("PROGRAMDATA", sentinel.join("program-data"))
                .env("TEMP", std::env::temp_dir())
                .env("TMP", std::env::temp_dir());
        }
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        cmd.arg("portable")
            .arg("--data-dir")
            .arg(root)
            .args(args)
            .stdin(if piped_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(stderr_file);
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(std::mem::take(&mut line));
            }
        });
        Self {
            child,
            stdout_lines: rx,
            stderr_path,
            root: root.to_owned(),
            _stdout_thread: Some(stdout_thread),
            stdin,
            ready: None,
        }
    }

    fn wait_ready(&mut self, timeout: Duration) -> serde_json::Value {
        let line = self.stdout_lines.recv_timeout(timeout).unwrap_or_else(|_| {
            let status = self.child.try_wait().ok().flatten();
            let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
            panic!("portable did not emit ready (status={status:?}): {stderr}");
        });
        assert!(
            line.len() <= 4096,
            "ready line exceeded 4 KiB: {}",
            line.len()
        );
        let event: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(event["v"], 1);
        assert_eq!(event["event"], "ready");
        let id = event["instanceId"].as_str().unwrap();
        assert!(!id.is_empty());
        let origin = event["origin"].as_str().unwrap();
        assert_eq!(
            event["apiBaseUrl"].as_str().unwrap(),
            format!("{origin}/client/v4")
        );
        let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
        for token_name in ["admin.token", "deployer.token", "read-only.token"] {
            let token_path = self.root.join("run/keys").join(token_name);
            let token = fs::read_to_string(&token_path).unwrap();
            let trimmed = token.trim();
            assert!(!trimmed.is_empty());
            assert!(!line.contains(trimmed), "{token_name} leaked to ready");
            assert!(!stderr.contains(trimmed), "{token_name} leaked to stderr");
        }
        self.ready = Some(event.clone());
        event
    }

    fn addr(&self) -> SocketAddr {
        let origin = self.ready.as_ref().unwrap()["origin"].as_str().unwrap();
        origin.strip_prefix("http://").unwrap().parse().unwrap()
    }

    fn instance_id(&self) -> String {
        self.ready.as_ref().unwrap()["instanceId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn token(&self, name: &str) -> String {
        fs::read_to_string(self.root.join("run/keys").join(name))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn close_stdin_and_wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "portable did not exit within {timeout:?}: {}",
                fs::read_to_string(&self.stderr_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn collect_extra_stdout(&self) -> Vec<String> {
        let mut extras = Vec::new();
        while let Ok(line) = self.stdout_lines.try_recv() {
            extras.push(line);
        }
        extras
    }

    fn assert_clean_stopped(&self) {
        for name in ["admin.token", "deployer.token", "read-only.token"] {
            assert!(
                !self.root.join("run/keys").join(name).exists(),
                "{name} remained after stop"
            );
        }
        let lease = self.root.join("data/runtime/child.lease");
        if let Some(pid) = read_lease_pid(&lease) {
            assert!(
                !common::pid_alive(pid),
                "workerd pid {pid} still alive after stop"
            );
        }
    }
}

impl Drop for PortableProc {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let lease = self.root.join("data/runtime/child.lease");
        let _ = recover_orphan_for_test(&lease);
    }
}

fn decode_json_body(body: &str) -> serde_json::Value {
    let json = match (body.find('{'), body.rfind('}')) {
        (Some(start), Some(end)) if start < end => &body[start..=end],
        _ => panic!("expected JSON object in response body: {body:?}"),
    };
    serde_json::from_str(json).unwrap_or_else(|err| panic!("invalid JSON {json:?}: {err}"))
}

fn read_lease_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pgid = value["pgid"].as_i64()?;
    u32::try_from(pgid).ok()
}

fn kill_pid_hard(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn portable_fail_command(binary: &Path, sentinel: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(binary);
    cmd.current_dir(binary.parent().unwrap())
        .env_clear()
        .env("PATH", "")
        .env("HOME", sentinel.join("home"))
        .env("XDG_CONFIG_HOME", sentinel.join("xdg-config"))
        .env("XDG_DATA_HOME", sentinel.join("xdg-data"))
        .env("XDG_STATE_HOME", sentinel.join("xdg-state"))
        .env("TMPDIR", std::env::temp_dir())
        .env("OPEN_COMPUTE_TEST_OCD_ROOT", sentinel.join("test-ocd"));
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("LOCALAPPDATA", sentinel.join("local-app-data"))
            .env("APPDATA", sentinel.join("app-data"))
            .env("USERPROFILE", sentinel.join("user-profile"))
            .env("PROGRAMDATA", sentinel.join("program-data"))
            .env("TEMP", std::env::temp_dir())
            .env("TMP", std::env::temp_dir());
    }
    cmd.args(args).stdin(Stdio::null()).output().unwrap()
}

fn copy_portable_extension(root: &Path) {
    let ext_root = root.join("extensions");
    fs::create_dir_all(&ext_root).unwrap();
    let ext_dir = shared_test_extension(&ext_root);
    assert_eq!(ext_dir, ext_root.join("local-files"));
    let cfg_path = root.join("compute.toml");
    let current = fs::read_to_string(&cfg_path).unwrap();
    let updated =
        format!("{current}\n[extensions.local-files]\npath = \"./extensions/local-files\"\n");
    fs::write(&cfg_path, updated).unwrap();
}

async fn upload_product_worker(
    addr: SocketAddr,
    id: &str,
    token: &str,
    kv_id: &str,
    d1_id: &str,
    bucket: &str,
    version_tag: &str,
) {
    let boundary = format!("ocd-p27-{version_tag}");
    let metadata = format!(
        r#"{{"main_module":"index.js","compatibility_date":"2026-09-08","bindings":[{{"name":"KV","type":"kv_namespace","namespace_id":"{kv_id}"}},{{"name":"DB","type":"d1","id":"{d1_id}"}},{{"name":"BUCKET","type":"r2_bucket","bucket_name":"{bucket}"}},{{"name":"FILES","type":"service","service":"local-files","props":{{"directory":"portable"}}}}]}}"#
    );
    let source = format!(
        "export default {{ async fetch(req, env) {{ const u = new URL(req.url); if (u.pathname === '/write') {{ await env.KV.put('k', 'kv-persisted'); await env.DB.prepare('CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, val TEXT)').run(); await env.DB.prepare('INSERT OR REPLACE INTO items (id, val) VALUES (1, ?)').bind('d1-persisted').run(); await env.BUCKET.put('obj.txt', 'r2-persisted'); return Response.json({{ version: '{version_tag}', wrote: true }}); }} if (u.pathname === '/read') {{ const kv = await env.KV.get('k'); const row = await env.DB.prepare('SELECT val FROM items WHERE id = 1').first(); const obj = await (await env.BUCKET.get('obj.txt')).text(); const ext = await env.FILES.read('hello.txt'); return Response.json({{ version: '{version_tag}', kv, d1: row?.val, r2: obj, ext }}); }} return new Response('{version_tag}'); }} }};"
    );
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\nContent-Type: application/javascript+module\r\n\r\n{source}\r\n--{boundary}--\r\n"
    );
    let (status, resp) = request_http_body_with_headers(
        addr,
        "PUT",
        "127.0.0.1",
        token,
        &format!("/client/v4/accounts/{id}/workers/scripts/app"),
        &body,
        &format!("Content-Type: multipart/form-data; boundary={boundary}\r\n"),
    )
    .await;
    assert_eq!(status, 200, "upload {version_tag} failed: {resp}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portable_isolated_concurrency_products_and_reopen() {
    let ev = Evidence::new();
    let binary = isolated_binary(ev.path());
    let sentinel = ev.path().join("forbidden-global");
    let root_a = ev.path().join("root-a");
    let root_b = ev.path().join("root-b");

    // Start managed daemon concurrently with two independent portable roots.
    let _package_root = package_scope::UserRoot::reserve(ev.path());
    fs::create_dir_all(ev.path().join("home")).unwrap();
    let daemon_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let daemon_addr = daemon_listener.local_addr().unwrap();
    drop(daemon_listener);
    let registry = package_scope::registry(ev.path());
    let ocd_root = registry.root_for(ServiceScope::User).to_path_buf();
    fs::create_dir_all(ocd_root.join("keys")).unwrap();
    let daemon_admin = ocd_root.join("keys/admin.token");
    fs::write(&daemon_admin, b"daemon-admin-token").unwrap();
    common::set_private_file(&daemon_admin);
    let manifest = ocd_root.join("ocd.toml");
    fs::write(
        &manifest,
        format!(
            "[server]\npublic_bind = \"{daemon_addr}\"\nadmin_auth = {{ file = \"./keys/admin.token\" }}\n"
        ),
    )
    .unwrap();
    common::set_private_file(&manifest);
    let (cfg_d, data_d) = initialized_local_instance(ev.path(), "managed");
    let managed = registry
        .register(&cfg_d, ServiceScope::User, SystemTime::now())
        .unwrap();
    let daemon_log = ev.path().join("daemon.stderr");
    let mut daemon = Process::spawn(&binary, &data_d, &daemon_log);
    daemon.ready(daemon_addr).await;

    // 1. Root A starts with default lifecycle (closed stdin) and isolated env.
    let mut proc_a = PortableProc::spawn(&binary, &root_a, &[], false);
    let ready_a = proc_a.wait_ready(Duration::from_secs(90));
    let id_a = proc_a.instance_id();
    let addr_a = proc_a.addr();
    let dep_a1 = proc_a.token("deployer.token");
    let ro_a1 = proc_a.token("read-only.token");
    let admin_a1 = proc_a.token("admin.token");
    assert_ne!(dep_a1, ro_a1);
    assert_ne!(dep_a1, admin_a1);
    assert_ne!(ro_a1, admin_a1);
    assert!(!sentinel.exists(), "portable must never touch global dirs");
    assert!(!root_a.join("ocd.toml").exists());
    assert_eq!(
        ready_a["origin"].as_str().unwrap(),
        format!("http://{addr_a}")
    );

    // Unauthenticated discovery returns 401 (not 404); operator instances API returns 404.
    assert_eq!(
        request_status(
            addr_a,
            "127.0.0.1",
            "wrong-token",
            "/client/v4/open-compute/capabilities"
        )
        .await,
        401
    );
    assert_eq!(
        request_status(addr_a, "127.0.0.1", "wrong-token", "/client/v4/accounts").await,
        401
    );
    assert_eq!(
        request_status(addr_a, "127.0.0.1", &admin_a1, "/operator/api/instances").await,
        404
    );

    // 2. Root B starts concurrently with piped stdin.
    let mut proc_b = PortableProc::spawn(&binary, &root_b, &["--lifetime-stdin"], true);
    let _ready_b = proc_b.wait_ready(Duration::from_secs(90));
    let id_b = proc_b.instance_id();
    let addr_b = proc_b.addr();
    let dep_b = proc_b.token("deployer.token");
    assert_ne!(id_a, id_b);
    assert_ne!(id_a, managed.instance_id);
    assert_ne!(addr_a.port(), addr_b.port());
    assert_ne!(addr_a.port(), daemon_addr.port());
    assert_ne!(dep_a1, dep_b);

    // Cross-root credentials rejected.
    assert_eq!(
        request_status(
            addr_a,
            "127.0.0.1",
            &dep_b,
            &format!("/client/v4/accounts/{id_a}")
        )
        .await,
        401
    );
    assert_eq!(
        request_status(
            addr_b,
            "127.0.0.1",
            &dep_a1,
            &format!("/client/v4/accounts/{id_b}")
        )
        .await,
        401
    );

    // Duplicate start on root A fails without ready and without mutating A's tokens.
    let dup = portable_fail_command(
        &binary,
        &sentinel,
        &["portable", "--data-dir", root_a.to_str().unwrap()],
    );
    assert!(!dup.status.success());
    assert!(dup.stdout.is_empty(), "duplicate must not emit ready");
    assert_eq!(proc_a.token("deployer.token"), dep_a1);
    assert_eq!(
        request_status(
            addr_a,
            "127.0.0.1",
            &dep_a1,
            &format!("/client/v4/accounts/{id_a}")
        )
        .await,
        200
    );
    assert_eq!(
        request_status(
            addr_b,
            "127.0.0.1",
            &dep_b,
            &format!("/client/v4/accounts/{id_b}")
        )
        .await,
        200
    );
    assert_eq!(
        request_status(
            daemon_addr,
            "127.0.0.1",
            "managed-deployer",
            &format!("/client/v4/accounts/{}", managed.instance_id)
        )
        .await,
        200
    );

    // 3. Create KV, D1, and R2 immediately after ready on root A.
    let (status, kv_body) = request_http_body(
        addr_a,
        "POST",
        "127.0.0.1",
        &dep_a1,
        &format!("/client/v4/accounts/{id_a}/storage/kv/namespaces"),
        r#"{"title":"p27-kv"}"#,
    )
    .await;
    assert_eq!(status, 200, "kv create: {kv_body}");
    let kv_id = serde_json::from_str::<serde_json::Value>(&kv_body).unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, d1_body) = request_http_body(
        addr_a,
        "POST",
        "127.0.0.1",
        &dep_a1,
        &format!("/client/v4/accounts/{id_a}/d1/database"),
        r#"{"name":"p27-db"}"#,
    )
    .await;
    assert_eq!(status, 200, "d1 create: {d1_body}");
    let d1_id = serde_json::from_str::<serde_json::Value>(&d1_body).unwrap()["result"]["uuid"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, r2_body) = request_http_body(
        addr_a,
        "POST",
        "127.0.0.1",
        &dep_a1,
        &format!("/client/v4/accounts/{id_a}/r2/buckets"),
        r#"{"name":"p27-bucket"}"#,
    )
    .await;
    assert_eq!(status, 200, "r2 create: {r2_body}");

    // Stop A cleanly, add local extension under <root_a>/extensions, reopen A.
    kill_pid_hard(proc_a.child.id());
    let _ = proc_a.child.wait();
    let _ = recover_orphan_for_test(&root_a.join("data/runtime/child.lease"));
    copy_portable_extension(&root_a);

    let mut proc_a2 = PortableProc::spawn(&binary, &root_a, &["--lifetime-stdin"], true);
    let _ready_a2 = proc_a2.wait_ready(Duration::from_secs(90));
    assert_eq!(proc_a2.instance_id(), id_a);
    let addr_a2 = proc_a2.addr();
    let dep_a2 = proc_a2.token("deployer.token");
    assert_ne!(dep_a2, dep_a1);
    assert_eq!(
        request_status(
            addr_a2,
            "127.0.0.1",
            &dep_a1,
            &format!("/client/v4/accounts/{id_a}")
        )
        .await,
        401,
        "old token must be invalidated after reopen"
    );

    // Seed the fixture file inside the extension's isolated working directory.
    let ext_workspace = root_a.join("data/runtime/extensions/local-files/portable");
    fs::create_dir_all(&ext_workspace).unwrap();
    common::set_private_dir(ext_workspace.parent().unwrap());
    common::set_private_dir(&ext_workspace);
    let ext_file = ext_workspace.join("hello.txt");
    fs::write(&ext_file, b"portable-ext-ok").unwrap();
    common::set_private_file(&ext_file);

    // Deploy Worker v1 using D1, KV, R2, and local extension, then call it.
    upload_product_worker(addr_a2, &id_a, &dep_a2, &kv_id, &d1_id, "p27-bucket", "v1").await;
    let host_a = format!("app.{id_a}.localhost");
    let (status, write_body) = request_http(addr_a2, "GET", &host_a, "", "/write").await;
    assert_eq!(status, 200, "v1 write: {write_body}");
    let (status, read_body) = request_http(addr_a2, "GET", &host_a, "", "/read").await;
    assert_eq!(status, 200, "v1 read: {read_body}");
    let read_json = decode_json_body(&read_body);
    assert_eq!(read_json["version"], "v1");
    assert_eq!(read_json["kv"], "kv-persisted");
    assert_eq!(read_json["d1"], "d1-persisted");
    assert_eq!(read_json["r2"], "r2-persisted");
    assert!(
        read_json["ext"]
            .as_str()
            .unwrap_or("")
            .contains("portable-ext-ok"),
        "unexpected extension reply: {read_json}"
    );

    // Publish v2 and verify.
    upload_product_worker(addr_a2, &id_a, &dep_a2, &kv_id, &d1_id, "p27-bucket", "v2").await;
    let (status, v2_body) = request_http(addr_a2, "GET", &host_a, "", "/read").await;
    assert_eq!(status, 200, "v2 read: {v2_body}");
    assert_eq!(decode_json_body(&v2_body)["version"], "v2");

    // Clean stop deletes tokens; reopen preserves ID, v2 deployment, and D1/KV/R2 data.
    assert!(
        proc_a2
            .close_stdin_and_wait(Duration::from_secs(20))
            .success()
    );
    proc_a2.assert_clean_stopped();
    assert!(proc_a2.collect_extra_stdout().is_empty());

    let mut proc_a3 = PortableProc::spawn(&binary, &root_a, &["--lifetime-stdin"], true);
    let _ready_a3 = proc_a3.wait_ready(Duration::from_secs(90));
    assert_eq!(proc_a3.instance_id(), id_a);
    let addr_a3 = proc_a3.addr();
    let dep_a3 = proc_a3.token("deployer.token");
    assert_ne!(dep_a3, dep_a2);
    assert_eq!(
        request_status(
            addr_a3,
            "127.0.0.1",
            &dep_a2,
            &format!("/client/v4/accounts/{id_a}")
        )
        .await,
        401
    );
    let (status, persisted_body) = request_http(addr_a3, "GET", &host_a, "", "/read").await;
    assert_eq!(status, 200, "reopen read: {persisted_body}");
    let persisted = decode_json_body(&persisted_body);
    assert_eq!(persisted["version"], "v2");
    assert_eq!(persisted["kv"], "kv-persisted");
    assert_eq!(persisted["d1"], "d1-persisted");
    assert_eq!(persisted["r2"], "r2-persisted");

    assert!(
        proc_a3
            .close_stdin_and_wait(Duration::from_secs(20))
            .success()
    );
    proc_a3.assert_clean_stopped();
    assert!(
        proc_b
            .close_stdin_and_wait(Duration::from_secs(20))
            .success()
    );
    proc_b.assert_clean_stopped();
    assert!(!sentinel.exists(), "portable must never touch global dirs");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portable_fault_matrix_and_lifecycle_boundaries() {
    let ev = Evidence::new();
    let binary = isolated_binary(ev.path());
    let sentinel = ev.path().join("forbidden-global");

    // 1. Static CLI & address faults.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_addr = occupied.local_addr().unwrap().to_string();
    let occupied_root = ev.path().join("occupied");
    let unknown_root = ev.path().join("unknown");
    fs::create_dir(&unknown_root).unwrap();
    fs::write(unknown_root.join("keep.txt"), b"keep").unwrap();
    let managed_root = ev.path().join("managed-marker");
    fs::create_dir(&managed_root).unwrap();
    fs::write(managed_root.join("ocd.toml"), b"").unwrap();
    let bad_root = ev.path().join("unused");

    for args in [
        vec![
            "portable",
            "--data-dir",
            occupied_root.to_str().unwrap(),
            "--listen",
            &occupied_addr,
        ],
        vec![
            "portable",
            "--data-dir",
            bad_root.to_str().unwrap(),
            "--listen",
            "0.0.0.0:0",
        ],
        vec![
            "portable",
            "--data-dir",
            bad_root.to_str().unwrap(),
            "--listen",
            "localhost:0",
        ],
        vec![
            "portable",
            "--data-dir",
            bad_root.to_str().unwrap(),
            "--system",
        ],
        vec![
            "portable",
            "--data-dir",
            bad_root.to_str().unwrap(),
            "--instance",
            "abc",
        ],
        vec![
            "portable",
            "--data-dir",
            bad_root.to_str().unwrap(),
            "--config",
            "c.toml",
        ],
        vec!["portable", "--data-dir", "relative/path"],
        vec!["portable", "--data-dir", unknown_root.to_str().unwrap()],
        vec!["portable", "--data-dir", managed_root.to_str().unwrap()],
    ] {
        let out = portable_fail_command(&binary, &sentinel, &args);
        assert!(!out.status.success(), "expected failure for {args:?}");
        assert!(out.stdout.is_empty(), "must not emit ready for {args:?}");
    }
    assert_eq!(fs::read(unknown_root.join("keep.txt")).unwrap(), b"keep");
    drop(occupied);

    // 2. --lifetime-stdin rejects regular file and null device.
    let stdin_file_path = ev.path().join("stdin.txt");
    fs::write(&stdin_file_path, b"hello").unwrap();
    for stdio in [
        Stdio::from(fs::File::open(&stdin_file_path).unwrap()),
        Stdio::null(),
    ] {
        let out = Command::new(&binary)
            .env_clear()
            .env("PATH", "")
            .args([
                "portable",
                "--data-dir",
                ev.path().join("bad-stdin").to_str().unwrap(),
                "--lifetime-stdin",
            ])
            .stdin(stdio)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    }

    // 3. Interrupted initialization resumes cleanly.
    let resume_root = ev.path().join("resume");
    fs::create_dir(&resume_root).unwrap();
    fs::write(
        resume_root.join("portable.json"),
        r#"{"schema_version":1,"phase":"initializing","instance_id":null}"#,
    )
    .unwrap();
    let mut resume = PortableProc::spawn(&binary, &resume_root, &["--lifetime-stdin"], true);
    let _ = resume.wait_ready(Duration::from_secs(90));
    let resume_id = resume.instance_id();
    // Ignored stdin bytes must not trigger shutdown.
    let stdin = resume.stdin.as_mut().unwrap();
    stdin.write_all(b"ignored-bytes\n").unwrap();
    stdin.flush().unwrap();
    assert_eq!(
        request_status(
            resume.addr(),
            "127.0.0.1",
            &resume.token("deployer.token"),
            &format!("/client/v4/accounts/{resume_id}")
        )
        .await,
        200
    );
    assert!(
        resume
            .close_stdin_and_wait(Duration::from_secs(20))
            .success()
    );
    resume.assert_clean_stopped();

    // 4. Config escape, wrong master key, and future schema_version preserve committed files.
    let saved_meta = fs::read(resume_root.join("portable.json")).unwrap();
    let saved_cfg = fs::read(resume_root.join("compute.toml")).unwrap();
    let saved_key = fs::read(resume_root.join("data/keys/master.key")).unwrap();

    let future_meta =
        format!(r#"{{"schema_version":99,"phase":"initialized","instance_id":"{resume_id}"}}"#);
    fs::write(resume_root.join("portable.json"), &future_meta).unwrap();
    let out = portable_fail_command(
        &binary,
        &sentinel,
        &["portable", "--data-dir", resume_root.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    fs::write(resume_root.join("portable.json"), &saved_meta).unwrap();

    let escaped_cfg = format!(
        "{}\n[extensions.bad]\npath = \"../escape\"\n",
        String::from_utf8_lossy(&saved_cfg)
    );
    fs::write(resume_root.join("compute.toml"), escaped_cfg).unwrap();
    let out = portable_fail_command(
        &binary,
        &sentinel,
        &["portable", "--data-dir", resume_root.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    fs::write(resume_root.join("compute.toml"), &saved_cfg).unwrap();

    fs::write(
        resume_root.join("data/keys/master.key"),
        vec![0x5a_u8; saved_key.len()],
    )
    .unwrap();
    let out = portable_fail_command(
        &binary,
        &sentinel,
        &["portable", "--data-dir", resume_root.to_str().unwrap()],
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    fs::write(resume_root.join("data/keys/master.key"), &saved_key).unwrap();

    // 5. Long-lived open HTTP connection drains within bounded time on stdin EOF.
    let mut drain = PortableProc::spawn(&binary, &resume_root, &["--lifetime-stdin"], true);
    let _ = drain.wait_ready(Duration::from_secs(90));
    assert_eq!(drain.instance_id(), resume_id);
    let mut open_sock = tokio::net::TcpStream::connect(drain.addr()).await.unwrap();
    open_sock
        .write_all(
            b"GET /health/live HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    // Bounded by HTTP_DRAIN_TIMEOUT (5s) + default runtime shutdown_grace_ms (10s) + teardown slack.
    assert!(
        drain
            .close_stdin_and_wait(Duration::from_secs(25))
            .success()
    );
    let drain_elapsed = started.elapsed();
    assert!(
        drain_elapsed < Duration::from_secs(25),
        "long-lived connection drain took too long: {drain_elapsed:?}"
    );
    drop(open_sock);
    drain.assert_clean_stopped();

    // 6. Hard-killed pipe writer process triggers clean EOF shutdown.
    let writer_root = ev.path().join("writer-root");
    let writer_info = ev.path().join("writer-info.json");
    let mut writer = spawn_pipe_writer_parent(&binary, &writer_root, &writer_info);
    let info_deadline = std::time::Instant::now() + Duration::from_secs(90);
    let info: serde_json::Value = loop {
        if let Ok(text) = fs::read_to_string(&writer_info)
            && !text.trim().is_empty()
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        {
            break val;
        }
        assert!(
            writer.try_wait().unwrap().is_none(),
            "writer exited prematurely"
        );
        assert!(
            std::time::Instant::now() < info_deadline,
            "writer timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let ocd_pid = info["pid"].as_u64().unwrap() as u32;
    assert!(common::pid_alive(ocd_pid));
    writer.kill().unwrap();
    let _ = writer.wait();
    let exit_deadline = std::time::Instant::now() + Duration::from_secs(20);
    while common::pid_alive(ocd_pid) {
        assert!(
            std::time::Instant::now() < exit_deadline,
            "portable pid {ocd_pid} survived writer hard-kill"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    for name in ["admin.token", "deployer.token", "read-only.token"] {
        assert!(!writer_root.join("run/keys").join(name).exists());
    }

    // 7. Workerd recovery exhaustion exits non-zero without duplicate ready and allows reopen.
    let cfg_text = fs::read_to_string(resume_root.join("compute.toml")).unwrap();
    let mut doc: toml::Value = toml::from_str(&cfg_text).unwrap();
    let runtime_table = doc
        .get_mut("runtime")
        .and_then(toml::Value::as_table_mut)
        .unwrap();
    runtime_table.insert("restart_budget".to_owned(), toml::Value::Integer(2));
    runtime_table.insert(
        "restart_backoff_initial_ms".to_owned(),
        toml::Value::Integer(50),
    );
    runtime_table.insert(
        "restart_backoff_max_ms".to_owned(),
        toml::Value::Integer(100),
    );
    fs::write(
        resume_root.join("compute.toml"),
        toml::to_string_pretty(&doc).unwrap(),
    )
    .unwrap();
    let mut exhaust = PortableProc::spawn(&binary, &resume_root, &["--lifetime-stdin"], true);
    let _ = exhaust.wait_ready(Duration::from_secs(90));
    let lease_path = resume_root.join("data/runtime/child.lease");
    let exhaust_deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut last_killed = 0_u32;
    let status = loop {
        if let Some(status) = exhaust.child.try_wait().unwrap() {
            break status;
        }
        if let Some(pid) = read_lease_pid(&lease_path)
            && pid != last_killed
            && common::pid_alive(pid)
        {
            kill_pid_hard(pid);
            last_killed = pid;
        }
        assert!(
            std::time::Instant::now() < exhaust_deadline,
            "portable did not exit after exhausting workerd restart budget"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        !status.success(),
        "expected non-zero exit on workerd exhaustion"
    );
    assert!(
        exhaust.collect_extra_stdout().is_empty(),
        "must not emit duplicate ready during backoff"
    );
    exhaust.assert_clean_stopped();

    // Immediate reopen succeeds on the same root.
    let mut reopened = PortableProc::spawn(&binary, &resume_root, &["--lifetime-stdin"], true);
    let _ = reopened.wait_ready(Duration::from_secs(90));
    assert_eq!(reopened.instance_id(), resume_id);
    assert!(
        reopened
            .close_stdin_and_wait(Duration::from_secs(20))
            .success()
    );
    reopened.assert_clean_stopped();
    assert!(!sentinel.exists(), "portable must never touch global dirs");
}

#[cfg(windows)]
fn spawn_pipe_writer_parent(binary: &Path, root: &Path, info_path: &Path) -> Child {
    let ps = std::env::var_os("SystemRoot")
        .map(|sr| PathBuf::from(sr).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let script = format!(
        "$psi = New-Object System.Diagnostics.ProcessStartInfo; \
         $psi.FileName = '{}'; \
         $psi.Arguments = 'portable --data-dir \"{}\" --lifetime-stdin'; \
         $psi.UseShellExecute = $false; \
         $psi.RedirectStandardInput = $true; \
         $psi.RedirectStandardOutput = $true; \
         $psi.RedirectStandardError = $true; \
         $psi.CreateNoWindow = $true; \
         $p = [System.Diagnostics.Process]::Start($psi); \
         $line = $p.StandardOutput.ReadLine(); \
         $obj = @{{ pid = $p.Id; ready = $line }} | ConvertTo-Json -Compress; \
         [System.IO.File]::WriteAllText('{}', $obj); \
         Start-Sleep -Seconds 60",
        binary.display().to_string().replace('\'', "''"),
        root.display().to_string().replace('\'', "''"),
        info_path.display().to_string().replace('\'', "''"),
    );
    Command::new(ps)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[cfg(unix)]
fn spawn_pipe_writer_parent(binary: &Path, root: &Path, info_path: &Path) -> Child {
    let script = "import json, subprocess, sys, time\n\
p = subprocess.Popen([sys.argv[1], 'portable', '--data-dir', sys.argv[2], '--lifetime-stdin'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)\n\
line = p.stdout.readline()\n\
open(sys.argv[3], 'w').write(json.dumps({'pid': p.pid, 'ready': line}))\n\
time.sleep(60)\n";
    Command::new("python3")
        .args(["-c", script])
        .arg(binary)
        .arg(root)
        .arg(info_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}
