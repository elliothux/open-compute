//! Phase 5 / Wave 5C: Real-daemon Rust (`workers-rs`), standalone raw `.wasm`,
//! Live Tail panic/trap observability, restart/rollback, and JS <-> Python <-> Rust/Wasm
//! cross-language integration tests.

#![cfg(feature = "test-support")]

mod python_support;

use futures::{SinkExt, StreamExt};
use python_support::capture::{Bindings as PythonBindings, Capture};
use python_support::fixture::{Fixture, RequestTarget};
use python_support::{PYTHON_SECRETS, repo_root};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as WsMessage;

const WASM_SCRIPT: &str = "i203-wasm-worker";
const RUST_SCRIPT: &str = "i203-rust-worker";
const JS_SCRIPT: &str = "i203-js-hub";
const PYTHON_SCRIPT: &str = "i203-python-peer";
const QUEUE_NAME: &str = "i203-cross-lang-queue";
const DLQ_NAME: &str = "i203-cross-lang-dlq";
const BOUNDARY: &str = "i203-rust-wasm-multipart-boundary";

const JS_HUB_SOURCE: &str = r#"
import { WorkerEntrypoint } from "cloudflare:workers";

export default class JsHub extends WorkerEntrypoint {
  rpcAdd(a, b) {
    return a + b;
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/ping") {
      return new Response(`js-pong:${url.searchParams.get("from") ?? "unknown"}`);
    }
    if (url.pathname === "/cross-lang") {
      const rustHealth = await (await this.env.RUST_PEER.fetch("https://rust.invalid/health")).json();
      const rustAxum = await (await this.env.RUST_PEER.fetch("https://rust.invalid/axum/items/from-js")).json();
      const wasmRpc = await this.env.WASM_PEER.wasmCompute(19, 23, 3);
      const pyRoot = await (await this.env.PY_PEER.fetch("https://py.invalid/")).json();
      const sharedKvRust = await this.env.KV.get("rust:v1");
      const sharedKvWasm = await this.env.KV.get("wasm:v1");
      const sharedD1 = await this.env.DB.prepare("SELECT id, count FROM rust_d1 WHERE id = ?1").bind("row-null").first();
      const sharedR2Obj = await this.env.BUCKET.get("rust/stream.txt");
      const sharedR2 = sharedR2Obj ? await sharedR2Obj.text() : null;
      return Response.json({
        rustHealth,
        rustAxum,
        wasmRpc,
        pyRoot,
        sharedKvRust,
        sharedKvWasm,
        sharedD1,
        sharedR2,
      });
    }
    if (url.pathname === "/enqueue-for-rust") {
      const id = url.searchParams.get("id") ?? "js-msg-1";
      await this.env.JOBS.send({ id, source: "javascript", value: 99 });
      return Response.json({ queued: true, id });
    }
    return new Response("not found", { status: 404 });
  }
}
"#;

fn sync_file_if_changed(src: &Path, dst: &Path) {
    let bytes = fs::read(src).unwrap();
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    if fs::read(dst).ok().as_deref() != Some(bytes.as_slice()) {
        fs::write(dst, bytes).unwrap();
    }
}

fn build_wasm_worker() -> Vec<u8> {
    let root = repo_root();
    let app_dir = root.join("test/applications/wasm-worker");
    let stage_dir = root.join(".temp/i203-wasm-stage");
    let target_dir = root.join(".temp/i203-wasm-target");
    for rel in ["Cargo.toml", ".cargo/config.toml", "src/lib.rs"] {
        sync_file_if_changed(&app_dir.join(rel), &stage_dir.join(rel));
    }
    let status = Command::new("cargo")
        .current_dir(&stage_dir)
        .args([
            "build",
            "--target",
            "wasm32-unknown-unknown",
            "--release",
            "--target-dir",
        ])
        .arg(&target_dir)
        .status()
        .expect("failed to invoke cargo for wasm-worker");
    assert!(status.success(), "wasm-worker cargo build failed");
    let artifact = target_dir.join("wasm32-unknown-unknown/release/open_compute_wasm_worker.wasm");
    fs::read(&artifact).expect("compiled wasm-worker artifact missing")
}

fn find_worker_build() -> PathBuf {
    let home_bin = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".cargo/bin/worker-build"))
        .filter(|p| p.is_file());
    if let Some(path) = home_bin {
        return path;
    }
    PathBuf::from("worker-build")
}

fn build_rust_worker() -> BTreeMap<String, (String, Vec<u8>)> {
    let root = repo_root();
    let app_dir = root.join("test/applications/rust-worker");
    let stage_dir = root.join(".temp/i203-rust-stage");
    let target_dir = root.join(".temp/i203-rust-worker-target");
    let out_dir = root.join(".temp/i203-rust-worker-build");
    for rel in ["Cargo.toml", "src/lib.rs"] {
        sync_file_if_changed(&app_dir.join(rel), &stage_dir.join(rel));
    }
    let worker_build = find_worker_build();
    let mut path_entries = Vec::new();
    if let Some(parent) = worker_build.parent()
        && !parent.as_os_str().is_empty()
    {
        path_entries.push(parent.to_path_buf());
    }
    path_entries.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let joined_path = std::env::join_paths(path_entries).unwrap();

    let status = Command::new(&worker_build)
        .current_dir(&stage_dir)
        .env("PATH", joined_path)
        .env("CARGO_TARGET_DIR", &target_dir)
        .args(["--release", "--no-opt", "-d"])
        .arg(&out_dir)
        .status()
        .expect("failed to invoke worker-build for rust-worker");
    assert!(status.success(), "worker-build failed for rust-worker");

    let mut modules = BTreeMap::new();
    collect_worker_modules(&out_dir, &out_dir, &mut modules);
    assert!(
        modules.contains_key("index.js"),
        "worker-build missing index.js"
    );
    assert!(
        modules.contains_key("index_bg.wasm"),
        "worker-build missing index_bg.wasm"
    );
    modules
}

fn collect_worker_modules(
    root: &Path,
    dir: &Path,
    modules: &mut BTreeMap<String, (String, Vec<u8>)>,
) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() == "worker" {
                continue;
            }
            collect_worker_modules(root, &path, modules);
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let mime = if rel.ends_with(".js") || rel.ends_with(".mjs") {
            "application/javascript+module"
        } else if rel.ends_with(".wasm") {
            "application/wasm"
        } else {
            continue;
        };
        modules.insert(rel, (mime.to_owned(), fs::read(&path).unwrap()));
    }
}

fn build_multipart(metadata: &Value, modules: &BTreeMap<String, (String, Vec<u8>)>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&serde_json::to_vec(metadata).unwrap());
    body.extend_from_slice(b"\r\n");
    for (name, (mime, bytes)) in modules {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn upload_and_promote(
    fixture: &Fixture,
    script: &str,
    metadata: &Value,
    modules: &BTreeMap<String, (String, Vec<u8>)>,
) -> String {
    let body = build_multipart(metadata, modules);
    let (status, _, resp, version) = fixture
        .upload_version(
            script,
            &format!("multipart/form-data; boundary={BOUNDARY}"),
            body,
        )
        .await;
    assert_eq!(
        status,
        200,
        "upload failed for {script}: {}",
        String::from_utf8_lossy(&resp)
    );
    let id = version.unwrap().to_string();
    fixture.promote(script, &id).await;
    id
}

async fn connect_worker_ws(
    fixture: &Fixture,
    script: &str,
    path: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let host = format!("{script}.{}.localhost", fixture.internal_account);
    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{}{path}", fixture.public))
        .header("host", host)
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .body(())
        .unwrap();
    let (ws, response) = tokio_tungstenite::connect_async(req)
        .await
        .expect("WebSocket upgrade failed");
    assert_eq!(response.status().as_u16(), 101);
    ws
}

async fn verify_wasm_worker(fixture: &Fixture, expected_revision: &str) {
    assert_eq!(
        fixture.invoke(WASM_SCRIPT, "/health").await,
        json!({
            "ok": true,
            "language": "wasm",
            "revision": expected_revision,
            "isWebAssemblyModule": true,
        })
    );
    let compute = fixture
        .invoke(
            WASM_SCRIPT,
            "/compute?a=19&b=23&scale=3&text=open-compute-wasm",
        )
        .await;
    assert_eq!(compute["isWebAssemblyModule"], true);
    assert_eq!(compute["sum"], 42);
    assert_eq!(compute["scaled"], 126);
    assert_eq!(compute["recorded"], json!([126]));
    assert!(compute["checksum"].as_u64().unwrap() > 0);

    let grow_ok = fixture.invoke(WASM_SCRIPT, "/memory?pages=1").await;
    assert_eq!(grow_ok["grew"], true, "{grow_ok}");
    assert!(grow_ok["afterBytes"].as_u64().unwrap() > grow_ok["beforeBytes"].as_u64().unwrap());

    let grow_capped = fixture.invoke(WASM_SCRIPT, "/memory?pages=64").await;
    assert_eq!(grow_capped["grew"], false, "{grow_capped}");
    assert_eq!(grow_capped["prevPages"], -1);

    let bindings = fixture.invoke(WASM_SCRIPT, "/bindings").await;
    assert_eq!(bindings["computed"], 45);
    assert_eq!(bindings["kvValue"], "45");
    assert_eq!(bindings["d1Row"]["score"], 45);
    assert_eq!(bindings["r2Value"], "wasm-r2:45");

    let caught = fixture.invoke(WASM_SCRIPT, "/trap-caught").await;
    assert_eq!(caught["trapped"], true, "{caught}");
    assert_eq!(caught["name"], "RuntimeError", "{caught}");

    let (status, _, _) = fixture
        .request(
            "/trap",
            "GET",
            "",
            Vec::new(),
            RequestTarget::Worker(WASM_SCRIPT),
        )
        .await;
    assert_eq!(status, 500, "uncaught Wasm trap must return 500");
    assert_eq!(
        fixture.invoke(WASM_SCRIPT, "/health").await["ok"],
        true,
        "wasm-worker must stay healthy immediately after an uncaught trap"
    );
}

async fn verify_rust_worker_features(fixture: &Fixture) {
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/health").await,
        json!({"ok": true, "language": "rust", "revision": "v1"})
    );
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/axum/items/42").await,
        json!({"router": "axum", "id": "42", "revision": "v1"})
    );

    let (status, _, stream_bytes) = fixture
        .request(
            "/stream",
            "GET",
            "",
            Vec::new(),
            RequestTarget::Worker(RUST_SCRIPT),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        String::from_utf8(stream_bytes).unwrap(),
        "rust-chunk-1|rust-chunk-2|µ☁"
    );

    // WebSocket echo + close on Rust Worker.
    let mut ws = connect_worker_ws(fixture, RUST_SCRIPT, "/ws").await;
    ws.send(WsMessage::Text("hello".into())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply.into_text().unwrap(), "rust-ws:hello");
    ws.send(WsMessage::Text("bye".into())).await.unwrap();
    let bye = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(bye.into_text().unwrap(), "rust-ws:bye");
    let _ = ws.close(None).await;

    // KV, D1 (NULL + BLOB), and R2 FixedLengthStream.
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/kv").await,
        json!({"key": "rust:v1", "value": "kv-val:v1"})
    );
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/d1").await,
        json!({"id": "row-null", "noteIsNull": true, "payloadHex": "deadbeef", "count": 7})
    );
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/r2").await,
        json!({"size": 35, "text": "rust-r2-fixed-length-stream-payload"})
    );

    // Durable Object SQLite + Alarm + Hibernatable WebSocket.
    let (inc_status, _, inc_body) = fixture
        .request(
            "/do/alpha/inc",
            "GET",
            "",
            Vec::new(),
            RequestTarget::Worker(RUST_SCRIPT),
        )
        .await;
    assert_eq!(
        inc_status,
        200,
        "Rust DO /do/alpha/inc failed: {}",
        String::from_utf8_lossy(&inc_body)
    );
    let inc1: Value = serde_json::from_slice(&inc_body).unwrap();
    assert_eq!(inc1["count"], 1, "{inc1}");
    let inc2 = fixture.invoke(RUST_SCRIPT, "/do/alpha/inc").await;
    assert_eq!(inc2["count"], 2, "{inc2}");
    let alarm_set = fixture
        .invoke(RUST_SCRIPT, "/do/alpha/alarm?delay_ms=150")
        .await;
    assert_eq!(alarm_set["scheduled"], true);

    let mut do_ws = connect_worker_ws(fixture, RUST_SCRIPT, "/do/alpha/ws").await;
    do_ws.send(WsMessage::Text("ping-do".into())).await.unwrap();
    let do_reply = tokio::time::timeout(Duration::from_secs(5), do_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(do_reply.into_text().unwrap(), "rust-do-ws:ping-do");
    let _ = do_ws.close(None).await;

    let deadline = Instant::now() + Duration::from_secs(10);
    let final_do = loop {
        let state = fixture.invoke(RUST_SCRIPT, "/do/alpha/state").await;
        if state["alarms"].as_i64().unwrap_or(0) >= 1
            && state["wsMessages"].as_i64().unwrap_or(0) >= 1
        {
            break state;
        }
        assert!(
            Instant::now() < deadline,
            "Rust DO alarm or WS counter did not persist: {state}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(final_do["count"], 2);
    assert!(final_do["alarms"].as_i64().unwrap() >= 1);
    assert!(final_do["wsMessages"].as_i64().unwrap() >= 1);

    // Queue producer + consumer on Rust Worker.
    let (status, _, send_body) = fixture
        .request(
            "/queue-send",
            "POST",
            "application/json",
            serde_json::to_vec(&json!({"id": "rust-q-1", "source": "rust", "value": 123})).unwrap(),
            RequestTarget::Worker(RUST_SCRIPT),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&send_body));

    let q_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let got = fixture.invoke(RUST_SCRIPT, "/queue-read/rust-q-1").await;
        if let Some(raw) = got["value"].as_str() {
            let parsed: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                parsed,
                json!({"id": "rust-q-1", "source": "rust", "value": 123, "consumer": "rust"})
            );
            break;
        }
        assert!(
            Instant::now() < q_deadline,
            "Rust queue consumer did not run"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Rust -> JS HTTP & JS RPC, Rust -> Python, Rust -> Wasm RPC.
    let (peer_status, _, peer_body) = fixture
        .request(
            "/service-peer",
            "GET",
            "application/json",
            Vec::new(),
            RequestTarget::Worker(RUST_SCRIPT),
        )
        .await;
    assert_eq!(
        peer_status,
        200,
        "Rust /service-peer failed: {}",
        String::from_utf8_lossy(&peer_body)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&peer_body).unwrap(),
        json!({"httpPeer": "js-pong:rust", "rpcSum": 42})
    );
    let py_call = fixture.invoke(RUST_SCRIPT, "/call-python").await;
    assert_eq!(py_call["status"], 200, "{py_call}");
    let py_body: Value = serde_json::from_str(py_call["body"].as_str().unwrap()).unwrap();
    assert_eq!(py_body["revision"], "first");
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/call-wasm").await,
        json!({"language": "wasm", "revision": "v1", "sum": 21, "scaled": 42, "recorded": [42]})
    );
}

async fn verify_rust_panic_trap_and_live_tail(fixture: &Fixture) {
    let tail = fixture
        .api(
            "/workers/observability/telemetry/live-tail",
            "POST",
            Some(json!({"scriptId": RUST_SCRIPT})),
        )
        .await;
    let tail_url = url::Url::parse(tail["wsUrl"].as_str().unwrap()).unwrap();
    let tail_path = match tail_url.query() {
        Some(q) => format!("{}?{q}", tail_url.path()),
        None => tail_url.path().to_owned(),
    };
    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{}{tail_path}", fixture.admin))
        .header("host", fixture.admin.to_string())
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .body(())
        .unwrap();
    let (mut tail_ws, resp) = tokio_tungstenite::connect_async(req)
        .await
        .expect("Live Tail WebSocket connection failed");
    assert_eq!(resp.status().as_u16(), 101);

    for path in ["/error", "/panic", "/trap"] {
        let (status, _, _) = fixture
            .request(
                path,
                "GET",
                "",
                Vec::new(),
                RequestTarget::Worker(RUST_SCRIPT),
            )
            .await;
        assert_eq!(status, 500, "{path} must fail with HTTP 500");
        assert_eq!(
            fixture.invoke(RUST_SCRIPT, "/health").await["ok"],
            true,
            "rust-worker must stay healthy immediately after {path}"
        );
    }

    let mut observed = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), tail_ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(text)))) => {
                observed.push_str(&text);
                observed.push('\n');
            }
            Ok(Some(Ok(WsMessage::Binary(bin)))) => {
                observed.push_str(&String::from_utf8_lossy(&bin));
                observed.push('\n');
            }
            _ => {}
        }
        if observed.contains("rust-worker-returned-error-log")
            && observed.contains("rust-worker-before-panic")
            && observed.contains("rust-worker-before-trap")
        {
            break;
        }
    }
    let _ = tail_ws.close(None).await;
    assert!(
        observed.contains("rust-worker-returned-error-log"),
        "Live Tail missing error log: {observed}"
    );
    assert!(
        observed.contains("rust-worker-before-panic"),
        "Live Tail missing panic log: {observed}"
    );
    assert!(
        observed.contains("rust-worker-before-trap"),
        "Live Tail missing trap log: {observed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i203_rust_wasm_and_cross_language_matrix() {
    let wasm_bytes = build_wasm_worker();
    let rust_modules = build_rust_worker();
    let python_capture = Capture::load(
        "test/fixtures/python-main",
        "test/applications/python-main/src",
        &["greeting/__init__.py", "greeting/message.json"],
    )
    .await;

    let mut fixture = Fixture::new(None).await;
    let kv_id = fixture
        .api(
            "/storage/kv/namespaces",
            "POST",
            Some(json!({"title": "i203-shared-kv"})),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d1_id = fixture
        .api(
            "/d1/database",
            "POST",
            Some(json!({"name": "i203-shared-d1"})),
        )
        .await["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let bucket = "i203-shared-bucket";
    fixture
        .api("/r2/buckets", "POST", Some(json!({"name": bucket})))
        .await;
    let queue_id = fixture
        .api("/queues", "POST", Some(json!({"queue_name": QUEUE_NAME})))
        .await["queue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture
        .api("/queues", "POST", Some(json!({"queue_name": DLQ_NAME})))
        .await;

    // 1. Deploy standalone raw `.wasm` Worker (`wasm-worker`).
    let wasm_js = fs::read(repo_root().join("test/applications/wasm-worker/src/index.js")).unwrap();
    let mut wasm_modules = BTreeMap::new();
    wasm_modules.insert(
        "index.js".to_owned(),
        ("application/javascript+module".to_owned(), wasm_js),
    );
    wasm_modules.insert(
        "math.wasm".to_owned(),
        ("application/wasm".to_owned(), wasm_bytes),
    );
    let wasm_metadata = |revision: &str| {
        json!({
            "main_module": "index.js",
            "compatibility_date": "2026-09-08",
            "compatibility_flags": [],
            "bindings": [
                {"name": "REVISION", "type": "plain_text", "text": revision},
                {"name": "KV", "type": "kv_namespace", "namespace_id": kv_id},
                {"name": "DB", "type": "d1", "id": d1_id},
                {"name": "BUCKET", "type": "r2_bucket", "bucket_name": bucket},
            ],
        })
    };
    let wasm_v1 =
        upload_and_promote(&fixture, WASM_SCRIPT, &wasm_metadata("v1"), &wasm_modules).await;

    // 2. Deploy Python peer sharing KV/D1/R2.
    let py_bindings = PythonBindings {
        kv: &kv_id,
        d1: &d1_id,
        r2: bucket,
        outbound: "http://127.0.0.1:1/",
        revision: "first",
        secret: PYTHON_SECRETS[0],
    };
    let (status, _, py_resp, py_ver) = fixture
        .upload_version(
            PYTHON_SCRIPT,
            &Capture::content_type(),
            python_capture.render(&py_bindings.metadata(), None),
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&py_resp));
    fixture
        .promote(PYTHON_SCRIPT, &py_ver.unwrap().to_string())
        .await;

    // 3. Deploy bootstrap JS hub first (so Rust can bind JS_PEER), then deploy Rust, then update JS hub with RUST_PEER.
    let js_v1 = fixture
        .upload_javascript(
            JS_SCRIPT,
            JS_HUB_SOURCE,
            &[
                json!({"name": "KV", "type": "kv_namespace", "namespace_id": kv_id}),
                json!({"name": "DB", "type": "d1", "id": d1_id}),
                json!({"name": "BUCKET", "type": "r2_bucket", "bucket_name": bucket}),
                json!({"name": "JOBS", "type": "queue", "queue_name": QUEUE_NAME}),
                json!({"name": "WASM_PEER", "type": "service", "service": WASM_SCRIPT}),
                json!({"name": "PY_PEER", "type": "service", "service": PYTHON_SCRIPT}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote(JS_SCRIPT, &js_v1).await;

    // 4. Deploy official `workers-rs` Worker (`rust-worker`) with KV, D1, R2, Queue, DO SQLite, and Service bindings.
    let rust_metadata = |revision: &str| {
        json!({
            "main_module": "index.js",
            "compatibility_date": "2026-09-08",
            "compatibility_flags": [],
            "observability": {"enabled": true},
            "exports": {
                "default": {"type": "worker"},
                "RustCounter": {"type": "durable-object", "storage": "sqlite"},
            },
            "bindings": [
                {"name": "REVISION", "type": "plain_text", "text": revision},
                {"name": "KV", "type": "kv_namespace", "namespace_id": kv_id},
                {"name": "DB", "type": "d1", "id": d1_id},
                {"name": "BUCKET", "type": "r2_bucket", "bucket_name": bucket},
                {"name": "JOBS", "type": "queue", "queue_name": QUEUE_NAME},
                {
                    "name": "OBJECTS",
                    "type": "durable_object_namespace",
                    "class_name": "RustCounter",
                    "script_name": RUST_SCRIPT,
                },
                {"name": "JS_PEER", "type": "service", "service": JS_SCRIPT},
                {"name": "PY_PEER", "type": "service", "service": PYTHON_SCRIPT},
                {"name": "WASM_PEER", "type": "service", "service": WASM_SCRIPT},
            ],
        })
    };
    let rust_v1 =
        upload_and_promote(&fixture, RUST_SCRIPT, &rust_metadata("v1"), &rust_modules).await;

    // Register Rust Worker as Queue consumer.
    fixture
        .api(
            &format!("/queues/{queue_id}/consumers"),
            "POST",
            Some(json!({
                "type": "worker",
                "script_name": RUST_SCRIPT,
                "dead_letter_queue": DLQ_NAME,
                "settings": {
                    "batch_size": 1,
                    "max_concurrency": 1,
                    "max_retries": 1,
                    "max_wait_time_ms": 0,
                    "retry_delay": 0,
                },
            })),
        )
        .await;

    // Update JS hub to also bind RUST_PEER.
    let js_v2 = fixture
        .upload_javascript(
            JS_SCRIPT,
            JS_HUB_SOURCE,
            &[
                json!({"name": "KV", "type": "kv_namespace", "namespace_id": kv_id}),
                json!({"name": "DB", "type": "d1", "id": d1_id}),
                json!({"name": "BUCKET", "type": "r2_bucket", "bucket_name": bucket}),
                json!({"name": "JOBS", "type": "queue", "queue_name": QUEUE_NAME}),
                json!({"name": "RUST_PEER", "type": "service", "service": RUST_SCRIPT}),
                json!({"name": "WASM_PEER", "type": "service", "service": WASM_SCRIPT}),
                json!({"name": "PY_PEER", "type": "service", "service": PYTHON_SCRIPT}),
            ],
            None,
            None,
        )
        .await;
    fixture.promote(JS_SCRIPT, &js_v2).await;

    // Verify standalone Wasm, official Rust workers-rs, and Live Tail.
    verify_wasm_worker(&fixture, "v1").await;
    verify_rust_worker_features(&fixture).await;
    verify_rust_panic_trap_and_live_tail(&fixture).await;

    // Verify Cross-Language Matrix: JS -> Rust/Wasm/Python + shared KV/D1/R2 + JS -> Queue -> Rust.
    let cross = fixture.invoke(JS_SCRIPT, "/cross-lang").await;
    assert_eq!(cross["rustHealth"]["language"], "rust", "{cross}");
    assert_eq!(cross["rustAxum"]["id"], "from-js", "{cross}");
    assert_eq!(cross["wasmRpc"]["scaled"], 126, "{cross}");
    assert_eq!(cross["pyRoot"]["revision"], "first", "{cross}");
    assert_eq!(cross["sharedKvRust"], "kv-val:v1", "{cross}");
    assert_eq!(cross["sharedKvWasm"], "45", "{cross}");
    assert_eq!(cross["sharedD1"]["count"], 7, "{cross}");
    assert_eq!(
        cross["sharedR2"], "rust-r2-fixed-length-stream-payload",
        "{cross}"
    );

    assert_eq!(
        fixture
            .invoke(JS_SCRIPT, "/enqueue-for-rust?id=js-to-rust-1")
            .await,
        json!({"queued": true, "id": "js-to-rust-1"})
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let got = fixture
            .invoke(RUST_SCRIPT, "/queue-read/js-to-rust-1")
            .await;
        if let Some(raw) = got["value"].as_str() {
            let parsed: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                parsed,
                json!({"id": "js-to-rust-1", "source": "javascript", "value": 99, "consumer": "rust"})
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "JS -> Queue -> Rust consumer delivery timed out"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Deploy v2 for both Rust & Wasm, restart daemon, verify state persists, then rollback to v1.
    let rust_v2 =
        upload_and_promote(&fixture, RUST_SCRIPT, &rust_metadata("v2"), &rust_modules).await;
    let wasm_v2 =
        upload_and_promote(&fixture, WASM_SCRIPT, &wasm_metadata("v2"), &wasm_modules).await;
    assert_ne!(rust_v1, rust_v2);
    assert_ne!(wasm_v1, wasm_v2);
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/health").await["revision"],
        "v2"
    );
    assert_eq!(
        fixture.invoke(WASM_SCRIPT, "/health").await["revision"],
        "v2"
    );

    fixture.restart().await;
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/health").await["revision"],
        "v2"
    );
    assert_eq!(
        fixture.invoke(WASM_SCRIPT, "/health").await["revision"],
        "v2"
    );
    let post_restart_do = fixture.invoke(RUST_SCRIPT, "/do/alpha/state").await;
    assert_eq!(
        post_restart_do["count"], 2,
        "DO SQLite state must survive restart"
    );
    assert_eq!(post_restart_do["revision"], "v2");

    // Rollback to v1.
    fixture.promote(RUST_SCRIPT, &rust_v1).await;
    fixture.promote(WASM_SCRIPT, &wasm_v1).await;
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/health").await["revision"],
        "v1"
    );
    assert_eq!(
        fixture.invoke(WASM_SCRIPT, "/health").await["revision"],
        "v1"
    );
    assert_eq!(
        fixture.invoke(RUST_SCRIPT, "/do/alpha/state").await["count"],
        2,
        "DO SQLite state must remain intact after rollback"
    );

    fixture.process.stop().await;
    println!(
        "i203-rust-wasm-evidence: {}",
        json!({
            "rustV1": rust_v1,
            "rustV2": rust_v2,
            "wasmV1": wasm_v1,
            "wasmV2": wasm_v2,
            "crossLanguageVerified": true,
            "liveTailVerified": true,
            "restartAndRollbackVerified": true,
        })
    );
}
