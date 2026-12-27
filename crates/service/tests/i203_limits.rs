//! Phase 5 / Wave 5A: Official 64 MiB Worker deployment limit, uncompressed rule,
//! large Wasm cold load, lowered instance cap + persisted-read separation (restart,
//! rollback, clone, download), removed config key migration error, and concurrent
//! upload admission bounds against a real `ocd` daemon + embedded `workerd`.

mod common;

use open_compute_core::clock::SystemClock;
use open_compute_service::config_load::load_platform_config;
use open_compute_service::instance_registry::{InstanceRegistry, ServiceScope};
use open_compute_storage::PlatformStorage;
use serde_json::Value;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const MIB: usize = 1024 * 1024;
const LIMIT_32_MIB: usize = 32 * MIB;
const LIMIT_64_MIB: usize = 64 * MIB;
const ADMIN_TOKEN: &str = "i203-limits-admin-token";
const DEPLOYER_TOKEN: &str = "i203-limits-deployer-token";
const READ_ONLY_TOKEN: &str = "i203-limits-readonly-token";
const BOUNDARY: &str = "open-compute-i203-limits-boundary";

struct ChildGuard(Child);

impl ChildGuard {
    fn child(&self) -> &Child {
        &self.0
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn unused_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral listener");
    listener.local_addr().expect("listener address")
}

struct DaemonEnv {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data_dir: PathBuf,
    config_path: PathBuf,
    home: PathBuf,
    log_path: PathBuf,
    public: SocketAddr,
    admin: SocketAddr,
    internal_account: String,
    client: reqwest::Client,
}

impl DaemonEnv {
    fn create(workers_section: &str) -> Self {
        let temp = common::short_tempdir();
        let root = common::canonicalize_local(temp.path()).expect("canonical temp");
        let data_dir = root.join("data");
        let home = root.join("home");
        fs::create_dir(&home).expect("test home");
        let ocd_root = home.join("test-ocd").join("user");
        fs::create_dir_all(&ocd_root).expect("create OCD root");

        let admin_token = root.join("admin-token");
        let deployer_token = root.join("deployer-token");
        let read_only_token = root.join("read-only-token");
        common::write_file_mode(&admin_token, format!("{ADMIN_TOKEN}\n"), 0o600);
        common::write_file_mode(&deployer_token, format!("{DEPLOYER_TOKEN}\n"), 0o600);
        common::write_file_mode(&read_only_token, format!("{READ_ONLY_TOKEN}\n"), 0o600);

        let public = unused_addr();
        let admin = unused_addr();
        common::write_file_mode(
            &ocd_root.join("ocd.toml"),
            format!(
                "[server]\npublic_bind = \"{public}\"\nadmin_bind = \"{admin}\"\nadmin_auth = {{ file = {} }}\n",
                common::toml_path(&admin_token)
            ),
            0o600,
        );

        let config_path = root.join("platform.toml");
        let env = Self {
            _temp: temp,
            root,
            data_dir,
            config_path,
            home,
            log_path: PathBuf::new(),
            public,
            admin,
            internal_account: String::new(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()
                .expect("reqwest client"),
        };
        env.write_platform_config(workers_section);

        let loaded = load_platform_config(&env.config_path).expect("load platform config");
        let storage = PlatformStorage::bootstrap(&loaded.config.data, &SystemClock)
            .expect("bootstrap storage");
        let internal_account = storage.identity().instance_id.to_string();
        drop(storage);

        InstanceRegistry::with_roots(env.home.join("test-ocd").join("system"), ocd_root)
            .register(&loaded.path, ServiceScope::User, SystemTime::now())
            .expect("register instance");

        Self {
            log_path: env.root.join("ocd.log"),
            internal_account,
            ..env
        }
    }

    fn write_platform_config(&self, workers_section: &str) {
        let deployer_token = self.root.join("deployer-token");
        let read_only_token = self.root.join("read-only-token");
        fs::write(
            &self.config_path,
            format!(
                r#"
[auth]
[auth.deployer_auth]
file = {deployer_token}

[auth.read_only_auth]
file = {read_only_token}

[data]
path = {data_dir}
master_key_file = {master_key}
free_space_soft_bytes = 134217728
free_space_hard_bytes = 67108864

[storage]
backend = "local"

[runtime]
startup_timeout_ms = 30000
drain_timeout_ms = 1000
shutdown_grace_ms = 3000
kill_timeout_ms = 1000

[hardening]
emergency_reserve_bytes = 16777216

{workers_section}
"#,
                deployer_token = common::toml_path(&deployer_token),
                read_only_token = common::toml_path(&read_only_token),
                data_dir = common::toml_path(&self.data_dir),
                master_key = common::toml_path(&self.data_dir.join("keys/master.key")),
            ),
        )
        .expect("write platform config");
    }

    fn spawn(&self) -> ChildGuard {
        let stderr = common::open_private_append(&self.log_path);
        let mut command = Command::new(env!("CARGO_BIN_EXE_ocd"));
        command
            .arg("run")
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("HOME", &self.home)
            .env("OPEN_COMPUTE_TEST_OCD_ROOT", self.home.join("test-ocd"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr));
        common::scrub_shell_s3_env(&mut command);
        ChildGuard(command.spawn().expect("spawn ocd"))
    }

    async fn wait_ready(&self, child: &mut ChildGuard) {
        let deadline = Instant::now() + Duration::from_secs(45);
        let ready_url = format!("http://{}/health/ready", self.admin);
        let caps_url = format!("http://{}/client/v4/open-compute/capabilities", self.admin);
        loop {
            if let Some(status) = child.child_mut().try_wait().expect("child state") {
                panic!(
                    "ocd exited early ({status}): {}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                );
            }
            if let Ok(resp) = self.client.get(&ready_url).send().await
                && resp.status().is_success()
                && let Ok(caps) = self
                    .client
                    .get(&caps_url)
                    .bearer_auth(DEPLOYER_TOKEN)
                    .send()
                    .await
                && caps.status().is_success()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "ocd did not become ready: {}",
                fs::read_to_string(&self.log_path).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stop(&self, mut child: ChildGuard) {
        #[cfg(unix)]
        {
            let status = Command::new("/bin/kill")
                .args(["-TERM", &child.child().id().to_string()])
                .status()
                .expect("send SIGTERM");
            assert!(status.success(), "SIGTERM failed");
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.child_mut().try_wait().expect("child state") {
                assert!(
                    status.success(),
                    "ocd did not shut down cleanly ({status}): {}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                );
                return;
            }
            assert!(Instant::now() < deadline, "ocd shutdown timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn public_account_id(&self) -> String {
        let resp = self
            .client
            .get(format!("http://{}/client/v4/accounts", self.admin))
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .expect("list accounts");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let text = resp.text().await.expect("accounts body");
        let json: Value = serde_json::from_str(&text).expect("accounts json");
        json["result"][0]["id"]
            .as_str()
            .expect("public account id")
            .to_owned()
    }

    async fn capabilities(&self, account: &str) -> Value {
        let resp = self
            .client
            .get(format!(
                "http://{}/client/v4/accounts/{account}/open-compute/capabilities",
                self.admin
            ))
            .bearer_auth(DEPLOYER_TOKEN)
            .send()
            .await
            .expect("get capabilities");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let text = resp.text().await.expect("capabilities body");
        serde_json::from_str(&text).expect("capabilities json")
    }

    async fn put_script(&self, account: &str, script: &str, body: Vec<u8>) -> (u16, Value) {
        let resp = self
            .client
            .put(format!(
                "http://{}/client/v4/accounts/{account}/workers/scripts/{script}",
                self.admin
            ))
            .bearer_auth(DEPLOYER_TOKEN)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .send()
            .await
            .expect("put script");
        let status = resp.status().as_u16();
        let text = resp.text().await.expect("put response body");
        let json =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (status, json)
    }

    async fn invoke(&self, script: &str, path: &str) -> (u16, String) {
        let resp = self
            .client
            .get(format!("http://{}{path}", self.public))
            .header(
                "host",
                format!("{script}.{}.localhost", self.internal_account),
            )
            .send()
            .await
            .expect("invoke worker");
        let status = resp.status().as_u16();
        let body = resp.text().await.expect("worker body");
        (status, body)
    }

    fn staging_dir(&self) -> PathBuf {
        self.data_dir.join("tmp").join("version-staging")
    }
}

fn multipart_body(metadata: &str, parts: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let total_data: usize = parts.iter().map(|(_, _, data)| data.len()).sum();
    let mut body = Vec::with_capacity(total_data + metadata.len() + parts.len() * 256 + 128);
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n",
    );
    body.extend_from_slice(metadata.as_bytes());
    body.extend_from_slice(b"\r\n");
    for (name, content_type, data) in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{name}\"\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

fn deterministic_incompressible_bytes(len: usize) -> Vec<u8> {
    let mut out = vec![0_u8; len];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

fn encode_leb128_u32(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Build a spec-compliant WebAssembly 1.0 module exporting `add(i32, i32) -> i32`
/// padded via a valid custom section to exactly `target_bytes`.
fn build_padded_wasm_module(target_bytes: usize) -> Vec<u8> {
    #[rustfmt::skip]
    let base: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + version 1
        0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // type: (i32,i32)->i32
        0x03, 0x02, 0x01, 0x00, // func 0 -> type 0
        0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00, // export "add" -> func 0
        0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b, // code: a + b
    ];
    let name = b"pad0";
    // Solve exact custom section length so final binary == target_bytes.
    let mut payload_len = (target_bytes - base.len() - 1) as u32;
    loop {
        let mut header = vec![0x00_u8];
        encode_leb128_u32(payload_len, &mut header);
        let total = base.len() + header.len() + payload_len as usize;
        if total == target_bytes {
            let mut wasm = Vec::with_capacity(target_bytes);
            wasm.extend_from_slice(base);
            wasm.extend_from_slice(&header);
            wasm.push(name.len() as u8);
            wasm.extend_from_slice(name);
            let pad_len = payload_len as usize - 1 - name.len();
            wasm.resize(wasm.len() + pad_len, 0x5A);
            assert_eq!(wasm.len(), target_bytes);
            return wasm;
        }
        payload_len -= (total - target_bytes) as u32;
    }
}

fn data_worker_js(label: &str) -> String {
    format!(
        r#"import blob from "./payload.bin";
export default {{
  fetch(_req, env) {{
    const view = new Uint8Array(blob);
    return Response.json({{
      label: "{label}",
      byteLength: view.byteLength,
      first: view[0] ?? null,
      last: view[view.byteLength - 1] ?? null,
      hasSecret: Boolean(env?.EXTRA_SECRET),
    }});
  }},
}};
"#
    )
}

fn assert_staging_empty(dir: &Path) {
    if dir.exists() {
        let entries: Vec<_> = fs::read_dir(dir)
            .expect("read staging dir")
            .filter_map(Result::ok)
            .collect();
        assert!(
            entries.is_empty(),
            "leaked staging entries in {}: {entries:?}",
            dir.display()
        );
    }
}

#[test]
fn i203_removed_max_bundle_bytes_fails_closed_at_cli_preflight() {
    let temp = common::short_tempdir();
    let root = common::canonicalize_local(temp.path()).expect("canonical temp");
    let data_dir = root.join("data");
    let deployer_token = root.join("deployer-token");
    let read_only_token = root.join("read-only-token");
    common::write_file_mode(&deployer_token, format!("{DEPLOYER_TOKEN}\n"), 0o600);
    common::write_file_mode(&read_only_token, format!("{READ_ONLY_TOKEN}\n"), 0o600);
    let config_path = root.join("platform.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[auth]
[auth.deployer_auth]
file = {deployer_token}
[auth.read_only_auth]
file = {read_only_token}
[data]
path = {data_dir}
master_key_file = {master_key}
[storage]
backend = "local"
[workers]
max_bundle_bytes = 35651584
"#,
            deployer_token = common::toml_path(&deployer_token),
            read_only_token = common::toml_path(&read_only_token),
            data_dir = common::toml_path(&data_dir),
            master_key = common::toml_path(&data_dir.join("keys/master.key")),
        ),
    )
    .expect("write legacy config");

    let output = Command::new(env!("CARGO_BIN_EXE_ocd"))
        .args(["--no-update-check", "config", "check", "--config"])
        .arg(&config_path)
        .output()
        .expect("run ocd config check");
    assert!(
        !output.status.success(),
        "legacy max_bundle_bytes must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("max_bundle_bytes")
            && combined.contains("workers.max_total_module_bytes")
            && combined.contains("64 MiB"),
        "expected migration guidance in CLI output, got: {combined}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i203_64mib_boundaries_wasm_and_lowered_cap_restart_rollback_download() {
    let env = DaemonEnv::create("");
    let mut child = env.spawn();
    env.wait_ready(&mut child).await;
    let account = env.public_account_id().await;

    // 1. Capabilities expose both official 64 MiB ceiling and effective workers.max_total_module_bytes.
    let caps = env.capabilities(&account).await;
    assert_eq!(
        caps["result"]["limits"]["workers.official_max_total_module_bytes"],
        LIMIT_64_MIB as u64
    );
    assert_eq!(
        caps["result"]["limits"]["workers.max_total_module_bytes"],
        LIMIT_64_MIB as u64
    );
    assert!(
        caps["result"]["limits"]
            .get("workers.max_bundle_bytes")
            .is_none()
    );

    let metadata = r#"{"main_module":"index.js","compatibility_date":"2026-09-08"}"#;

    // 2. 32 MiB - 1 B and 32 MiB + 1 B (crossing the old 32 MiB cap).
    for (label, total_bytes) in [
        ("32m-minus-1", LIMIT_32_MIB - 1),
        ("32m-plus-1", LIMIT_32_MIB + 1),
    ] {
        let js = data_worker_js(label);
        let payload_len = total_bytes - js.len();
        let payload = vec![0x11_u8; payload_len];
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", js.as_bytes()),
                ("payload.bin", "application/octet-stream", &payload),
            ],
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(status, 200, "{label} upload failed: {json}");
        let (inv_status, inv_body) = env.invoke("boundary-worker", "/").await;
        assert_eq!(inv_status, 200, "{label} invoke failed: {inv_body}");
        let parsed: Value = serde_json::from_str(&inv_body).expect("worker json");
        assert_eq!(parsed["label"], label);
        assert_eq!(parsed["byteLength"], payload_len as u64);
    }

    // 3. Exact 64 MiB (compressible zeros + source map) succeeds past 64 MiB HTTP wire framing
    //    and cold-loads cleanly in real workerd.
    {
        let js = data_worker_js("exact-64m-compressible");
        let sourcemap = br#"{"version":3,"sources":["index.js"],"mappings":""}"#;
        let payload_len = LIMIT_64_MIB - js.len() - sourcemap.len();
        let payload = vec![0_u8; payload_len];
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", js.as_bytes()),
                ("payload.bin", "application/octet-stream", &payload),
                ("index.js.map", "application/source-map", sourcemap),
            ],
        );
        assert!(
            body.len() > LIMIT_64_MIB,
            "multipart wire body exceeds 64 MiB"
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(status, 200, "exact 64 MiB upload failed: {json}");
        let (inv_status, inv_body) = env.invoke("boundary-worker", "/").await;
        assert_eq!(inv_status, 200, "exact 64 MiB cold load failed: {inv_body}");
        let parsed: Value = serde_json::from_str(&inv_body).expect("worker json");
        assert_eq!(parsed["label"], "exact-64m-compressible");
        assert_eq!(parsed["byteLength"], payload_len as u64);
    }

    // 4. 64 MiB - 1 B with incompressible pseudorandom bytes succeeds and becomes retained `large_v1`.
    let large_v1_payload_len;
    let large_v1_first;
    let large_v1_last;
    let large_v1_id: String = {
        let js = data_worker_js("64m-minus-1-incompressible");
        large_v1_payload_len = (LIMIT_64_MIB - 1) - js.len();
        let payload = deterministic_incompressible_bytes(large_v1_payload_len);
        large_v1_first = payload[0];
        large_v1_last = *payload.last().unwrap();
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", js.as_bytes()),
                ("payload.bin", "application/octet-stream", &payload),
            ],
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(status, 200, "64 MiB - 1 incompressible failed: {json}");
        let (inv_status, inv_body) = env.invoke("boundary-worker", "/").await;
        assert_eq!(inv_status, 200, "64 MiB - 1 invoke failed: {inv_body}");
        let parsed: Value = serde_json::from_str(&inv_body).expect("worker json");
        assert_eq!(parsed["label"], "64m-minus-1-incompressible");
        assert_eq!(parsed["byteLength"], large_v1_payload_len as u64);
        assert_eq!(parsed["first"], u64::from(large_v1_first));
        assert_eq!(parsed["last"], u64::from(large_v1_last));
        json["result"]["deployment_id"]
            .as_str()
            .expect("deployment_id")
            .to_owned()
    };

    // 5. 64 MiB + 1 B (highly compressible zeros!) MUST be rejected under uncompressed rule
    //    and MUST NOT alter live traffic.
    {
        let js = data_worker_js("64m-plus-1-rejected");
        let payload = vec![0_u8; (LIMIT_64_MIB + 1) - js.len()];
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", js.as_bytes()),
                ("payload.bin", "application/octet-stream", &payload),
            ],
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(status, 413, "64 MiB + 1 must be rejected as 413: {json}");
        let (inv_status, inv_body) = env.invoke("boundary-worker", "/").await;
        assert_eq!(inv_status, 200);
        let parsed: Value = serde_json::from_str(&inv_body).expect("worker json");
        assert_eq!(parsed["label"], "64m-minus-1-incompressible");
    }

    // 6. Large single WebAssembly module (~48 MiB) cold-loads and executes natively in workerd.
    {
        let wasm_js = br#"import wasmMod from "./large.wasm";
const instance = new WebAssembly.Instance(wasmMod);
export default {
  fetch(_req, env) {
    return Response.json({
      sum: instance.exports.add(19, 23),
      hasSecret: Boolean(env?.EXTRA_SECRET),
    });
  },
};
"#;
        let wasm_bytes = build_padded_wasm_module(48 * MIB);
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", wasm_js),
                ("large.wasm", "application/wasm", &wasm_bytes),
            ],
        );
        let (status, json) = env.put_script(&account, "wasm-large", body).await;
        assert_eq!(status, 200, "48 MiB Wasm upload failed: {json}");
        let (inv_status, inv_body) = env.invoke("wasm-large", "/").await;
        assert_eq!(inv_status, 200, "48 MiB Wasm cold load failed: {inv_body}");
        let parsed: Value = serde_json::from_str(&inv_body).expect("wasm json");
        assert_eq!(parsed["sum"], 42);
    }

    // 7. Deploy a small v2 on `boundary-worker`, then lower instance cap to 16 MiB & restart.
    {
        let small_js = data_worker_js("small-v2");
        let body = multipart_body(
            metadata,
            &[
                (
                    "index.js",
                    "application/javascript+module",
                    small_js.as_bytes(),
                ),
                ("payload.bin", "application/octet-stream", b"tiny"),
            ],
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(status, 200, "small v2 upload failed: {json}");
    }
    assert_staging_empty(&env.staging_dir());

    env.stop(child).await;
    env.write_platform_config("[workers]\nmax_total_module_bytes = 16777216\n");
    let mut restarted = env.spawn();
    env.wait_ready(&mut restarted).await;

    // 8. Verify capabilities reflect official 64 MiB ceiling + lowered 16 MiB effective cap.
    let caps = env.capabilities(&account).await;
    assert_eq!(
        caps["result"]["limits"]["workers.official_max_total_module_bytes"],
        LIMIT_64_MIB as u64
    );
    assert_eq!(
        caps["result"]["limits"]["workers.max_total_module_bytes"],
        (16 * MIB) as u64
    );

    // 9. New 20 MiB upload is rejected under lowered 16 MiB cap.
    {
        let js = data_worker_js("over-lowered-cap");
        let payload = vec![0x22_u8; 20 * MIB];
        let body = multipart_body(
            metadata,
            &[
                ("index.js", "application/javascript+module", js.as_bytes()),
                ("payload.bin", "application/octet-stream", &payload),
            ],
        );
        let (status, json) = env.put_script(&account, "boundary-worker", body).await;
        assert_eq!(
            status, 413,
            "20 MiB upload must fail under 16 MiB cap: {json}"
        );
    }

    // 10. Pre-existing 48 MiB neighbor Wasm Worker still serves after restart under lowered cap.
    {
        let (inv_status, inv_body) = env.invoke("wasm-large", "/").await;
        assert_eq!(
            inv_status, 200,
            "48 MiB Wasm after restart failed: {inv_body}"
        );
        let parsed: Value = serde_json::from_str(&inv_body).expect("wasm json");
        assert_eq!(parsed["sum"], 42);
    }

    // 11. Rollback `boundary-worker` back to pre-existing ~64 MiB `large_v1` succeeds under 16 MiB cap!
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "strategy": "percentage",
            "versions": [{ "version_id": large_v1_id, "percentage": 100.0 }]
        }))
        .expect("rollback json");
        let resp = env
            .client
            .post(format!(
                "http://{}/client/v4/accounts/{account}/workers/scripts/boundary-worker/deployments",
                env.admin
            ))
            .bearer_auth(DEPLOYER_TOKEN)
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await
            .expect("rollback deployment");
        let status = resp.status().as_u16();
        let text = resp.text().await.expect("rollback response");
        assert_eq!(
            status, 200,
            "rollback to pre-existing 64 MiB version failed: {text}"
        );
        let (inv_status, inv_body) = env.invoke("boundary-worker", "/").await;
        assert_eq!(
            inv_status, 200,
            "rolled-back 64 MiB version invoke failed: {inv_body}"
        );
        let parsed: Value = serde_json::from_str(&inv_body).expect("worker json");
        assert_eq!(parsed["label"], "64m-minus-1-incompressible");
        assert_eq!(parsed["byteLength"], large_v1_payload_len as u64);
    }

    // 12. Download of pre-existing ~64 MiB script succeeds under lowered 16 MiB cap!
    {
        let resp = env
            .client
            .get(format!(
                "http://{}/client/v4/accounts/{account}/workers/scripts/boundary-worker",
                env.admin
            ))
            .bearer_auth(READ_ONLY_TOKEN)
            .send()
            .await
            .expect("download script");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let downloaded = resp.bytes().await.expect("download bytes");
        assert!(
            downloaded.len() > large_v1_payload_len,
            "downloaded multipart must include full 64 MiB module"
        );
    }

    // 13. Clone (adding a secret to pre-existing 48 MiB `wasm-large` script) succeeds under lowered 16 MiB cap!
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "name": "EXTRA_SECRET",
            "text": "persisted-clone-secret",
            "type": "secret_text"
        }))
        .expect("secret json");
        let resp = env
            .client
            .put(format!(
                "http://{}/client/v4/accounts/{account}/workers/scripts/wasm-large/secrets",
                env.admin
            ))
            .bearer_auth(DEPLOYER_TOKEN)
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await
            .expect("put secret on 48 MiB wasm script");
        let status = resp.status().as_u16();
        let text = resp.text().await.expect("secret response");
        assert_eq!(
            status, 200,
            "cloning pre-existing 48 MiB version failed: {text}"
        );
        let (inv_status, inv_body) = env.invoke("wasm-large", "/").await;
        assert_eq!(
            inv_status, 200,
            "cloned 48 MiB version invoke failed: {inv_body}"
        );
        let parsed: Value = serde_json::from_str(&inv_body).expect("wasm json");
        assert_eq!(parsed["sum"], 42);
        assert_eq!(parsed["hasSecret"], true);
    }

    // 14. Concurrent uploads stay bounded (200 or 429 AdmissionBusy, zero 5xx, zero leaked staging files).
    {
        let log_offset = fs::metadata(&env.log_path).map_or(0, |m| m.len());
        let metadata = r#"{"main_module":"index.js","compatibility_date":"2026-09-08"}"#;
        let payload = vec![0x33_u8; 8 * MIB];
        let mut tasks = Vec::new();
        for idx in 0..6 {
            let client = env.client.clone();
            let admin = env.admin;
            let account = account.clone();
            let js = data_worker_js(&format!("concurrent-{idx}"));
            let body = multipart_body(
                metadata,
                &[
                    ("index.js", "application/javascript+module", js.as_bytes()),
                    ("payload.bin", "application/octet-stream", &payload),
                ],
            );
            tasks.push(tokio::spawn(async move {
                let result = client
                    .put(format!(
                        "http://{admin}/client/v4/accounts/{account}/workers/scripts/conc-{idx}"
                    ))
                    .bearer_auth(DEPLOYER_TOKEN)
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={BOUNDARY}"),
                    )
                    .body(body)
                    .send()
                    .await;
                match result {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let text = resp.text().await.unwrap_or_else(|err| {
                            format!("<failed reading response body: {err:?}>")
                        });
                        if status != 200 && status != 429 {
                            eprintln!("[conc-{idx}] unexpected HTTP {status}; body={text}");
                        }
                        (idx, Ok((status, text)))
                    }
                    Err(err) => {
                        let detail = format!("{err:?}");
                        let is_early_close = detail.contains("BrokenPipe")
                            || detail.contains("IncompleteMessage")
                            || detail.contains("ConnectionReset");
                        eprintln!("[conc-{idx}] reqwest send error: {detail}");
                        (idx, Err((is_early_close, detail)))
                    }
                }
            }));
        }
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.expect("join concurrent upload"));
        }
        let full_log = fs::read_to_string(&env.log_path).unwrap_or_default();
        let batch_log = full_log
            .get(log_offset as usize..)
            .unwrap_or(full_log.as_str());
        let dump_daemon_log = || {
            let interesting: Vec<&str> = full_log
                .lines()
                .filter(|line| {
                    line.contains("ERROR")
                        || line.contains("error")
                        || line.contains("500")
                        || line.contains("ADMISSION_BUSY")
                        || line.contains("AdmissionBusy")
                        || line.contains("STORAGE_PRESSURE")
                        || line.contains("conc-")
                        || line.contains("busy")
                        || line.contains("timeout")
                })
                .collect();
            eprintln!(
                "--- daemon log interesting lines ({} matched) ---",
                interesting.len()
            );
            for line in interesting {
                eprintln!("{line}");
            }
            let lines: Vec<&str> = full_log.lines().collect();
            let tail_start = lines.len().saturating_sub(100);
            eprintln!(
                "--- daemon log tail ({} of {} lines) ---",
                lines.len() - tail_start,
                lines.len()
            );
            for line in &lines[tail_start..] {
                eprintln!("{line}");
            }
        };
        let admission_busy_count = batch_log
            .lines()
            .filter(|line| line.contains("\"platform_error_code\":\"ADMISSION_BUSY\""))
            .count();
        let has_5xx_or_pressure = batch_log
            .lines()
            .any(|line| line.contains("\"status\":5") || line.contains("\"STORAGE_PRESSURE\""));
        let mut ok_count = 0_usize;
        let mut rejected_429_count = 0_usize;
        let mut early_close_count = 0_usize;
        let mut failure = None::<String>;
        for (idx, outcome) in results {
            match outcome {
                Ok((status, text)) => {
                    if status == 200 {
                        ok_count += 1;
                    } else if status == 429 {
                        rejected_429_count += 1;
                    } else if failure.is_none() {
                        failure = Some(format!(
                            "conc-{idx}: concurrent upload must succeed (200) or fail closed with AdmissionBusy (429), got {status}; body={text}"
                        ));
                    }
                }
                Err((is_early_close, err)) => {
                    if is_early_close {
                        early_close_count += 1;
                    } else if failure.is_none() {
                        failure = Some(format!(
                            "conc-{idx}: concurrent upload transport error: {err}"
                        ));
                    }
                }
            }
        }
        if failure.is_none() && has_5xx_or_pressure {
            failure = Some(
                "concurrent upload batch logged 5xx or STORAGE_PRESSURE in daemon log".to_owned(),
            );
        }
        if failure.is_none() && early_close_count > 0 {
            let expected_busy = rejected_429_count + early_close_count;
            if admission_busy_count < expected_busy {
                failure = Some(format!(
                    "saw {early_close_count} early socket close(s) and {rejected_429_count} HTTP 429(s), but daemon log only recorded {admission_busy_count} ADMISSION_BUSY error(s)"
                ));
            }
        }
        if let Some(msg) = failure {
            dump_daemon_log();
            panic!("{msg}");
        }
        assert!(ok_count >= 1, "at least one concurrent upload must succeed");
    }

    assert_staging_empty(&env.staging_dir());
    env.stop(restarted).await;
}
