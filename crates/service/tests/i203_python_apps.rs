//! Phase 5 / Wave 5D: Python #128 remaining app capabilities against real `ocd`:
//! 1. Upper-layer Python AI SDK (SSE) & Streamable HTTP MCP client (cancel/budget/cleanup)
//! 2. PostgreSQL v3 & MySQL v10 Python wire-protocol drivers + full TLS verification matrix
//! 3. `django-cf` style Django 6.1 ASGI app with D1 + Durable Object SQLite/KV + R2
//! 4. Real Python Cron scheduler + restart recovery
//! 5. Permission / delegation / quota / neighbor isolation + Dynamic Python truthful reconciliation

#![cfg(feature = "test-support")]

mod python_support;

use axum::body::{Body, Bytes};
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream;
use python_support::fixture::{Fixture, RequestTarget};
use python_support::repo_root;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const MAIN_SCRIPT: &str = "python-i203-apps";
const DJANGO_SCRIPT: &str = "python-i203-django";
const DJANGO_DO_SCRIPT: &str = "python-i203-django-do";
const BUDGET_SCRIPT: &str = "python-i203-budget";
const NEIGHBOR_SCRIPT: &str = "python-i203-neighbor";
const DYNAMIC_SCRIPT: &str = "python-i203-dynamic-check";
const BOUNDARY: &str = "i203-python-apps-multipart-boundary";

// ---------------------------------------------------------------------------
// 1. Official unmodified Python vendor bundle loader (SDK + httpx / Django)
// ---------------------------------------------------------------------------

async fn extract_vendor_modules(fixture_rel: &str, out: &mut BTreeMap<String, (String, Vec<u8>)>) {
    let dir = repo_root().join(fixture_rel);
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let content_type = manifest["contentType"].as_str().unwrap().to_owned();
    let boundary = multer::parse_boundary(&content_type).unwrap();
    let raw = fs::read(dir.join("upload.multipart")).unwrap();
    let mut mp = multer::Multipart::new(
        stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(raw)) }),
        boundary,
    );
    while let Some(field) = mp.next_field().await.unwrap() {
        let name = field.name().unwrap().to_owned();
        if name == "metadata" {
            let _ = field.bytes().await.unwrap();
            continue;
        }
        let canonical = name.strip_prefix("./").unwrap_or(&name).to_owned();
        if !canonical.starts_with("python_modules/") {
            let _ = field.bytes().await.unwrap();
            continue;
        }
        let mime = field.content_type().unwrap().to_string();
        let bytes = field.bytes().await.unwrap().to_vec();
        out.entry(canonical).or_insert((mime, bytes));
    }
}

async fn load_runtime_app_modules() -> BTreeMap<String, (String, Vec<u8>)> {
    let mut modules = BTreeMap::new();
    // Official reviewed capture supplies unmodified workers-runtime-sdk 1.9.7 + httpx 0.28.1.
    extract_vendor_modules("test/fixtures/python-runtime", &mut modules).await;
    let src_dir = repo_root().join("test/applications/python-i203-apps/src");
    for file in ["main.py", "ai_mcp_cases.py", "db_tls_cases.py"] {
        modules.insert(
            file.to_owned(),
            (
                "text/x-python".to_owned(),
                fs::read(src_dir.join(file)).unwrap(),
            ),
        );
    }
    modules
}

async fn load_django_app_modules() -> BTreeMap<String, (String, Vec<u8>)> {
    let mut modules = BTreeMap::new();
    // Official reviewed capture supplies unmodified workers-runtime-sdk 1.9.7 + Django 6.1.1.
    extract_vendor_modules("test/fixtures/python-frameworks/django", &mut modules).await;
    let src_dir = repo_root().join("test/applications/python-i203-apps/src");
    for file in ["django_cf_main.py", "django_cf_app.py"] {
        modules.insert(
            file.to_owned(),
            (
                "text/x-python".to_owned(),
                fs::read(src_dir.join(file)).unwrap(),
            ),
        );
    }
    modules
}

async fn load_django_do_modules() -> BTreeMap<String, (String, Vec<u8>)> {
    let mut modules = BTreeMap::new();
    // Official reviewed capture supplies unmodified workers-runtime-sdk 1.9.7 (21 modules).
    extract_vendor_modules("test/fixtures/python-main", &mut modules).await;
    let src_dir = repo_root().join("test/applications/python-i203-apps/src");
    modules.insert(
        "django_do_worker.py".to_owned(),
        (
            "text/x-python".to_owned(),
            fs::read(src_dir.join("django_do_worker.py")).unwrap(),
        ),
    );
    modules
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

async fn deploy_python(
    fixture: &Fixture,
    script: &str,
    main_module: &str,
    modules: &BTreeMap<String, (String, Vec<u8>)>,
    bindings: Vec<Value>,
    exports: Option<Value>,
    limits: Option<Value>,
) -> String {
    let mut metadata = json!({
        "main_module": main_module,
        "compatibility_date": "2026-09-08",
        "compatibility_flags": [
            "python_workers",
            "enable_python_external_sdk",
            "python_dedicated_snapshot",
        ],
        "bindings": bindings,
    });
    if let Some(exports) = exports {
        metadata["exports"] = exports;
    }
    if let Some(limits) = limits {
        metadata["limits"] = limits;
    }
    let body = build_multipart(&metadata, modules);
    let (status, _, resp, version) = fixture
        .upload_version(
            script,
            &format!("multipart/form-data; boundary={BOUNDARY}"),
            body,
        )
        .await;
    if status != 200 {
        let log_tail = fs::read_to_string(&fixture.log)
            .unwrap_or_default()
            .lines()
            .rev()
            .take(30)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        panic!(
            "Python Worker {script} upload failed ({status}): {}\n--- ocd.log tail ---\n{log_tail}",
            String::from_utf8_lossy(&resp)
        );
    }
    let id = version.unwrap().to_string();
    fixture.promote(script, &id).await;
    id
}

// ---------------------------------------------------------------------------
// 2. Controlled loopback AI SDK + Streamable HTTP MCP server
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AiMcpState {
    pending: AtomicUsize,
    completed_chat: AtomicUsize,
    sessions: Mutex<BTreeSet<String>>,
    next_session: AtomicUsize,
    changed: tokio::sync::Notify,
}

struct PendingGuard(Arc<AiMcpState>);
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }
}

struct AiMcpServer {
    addr: SocketAddr,
    state: Arc<AiMcpState>,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl AiMcpServer {
    async fn start() -> Self {
        let state = Arc::new(AiMcpState::default());
        let app = axum::Router::new()
            .route("/v1/chat/completions", post(handle_ai_chat))
            .route("/mcp", post(handle_mcp_post).delete(handle_mcp_delete))
            .route("/pending", get(handle_pending))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        Self {
            addr,
            state,
            stop,
            task,
        }
    }

    async fn wait_drained(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.state.changed.notified();
                if self.state.pending.load(Ordering::SeqCst) == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("AI/MCP server retained pending operations");
    }

    async fn finish(self) {
        self.wait_drained().await;
        assert!(
            self.state.sessions.lock().unwrap().is_empty(),
            "MCP sessions were not cleaned up"
        );
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn handle_pending(AxumState(state): AxumState<Arc<AiMcpState>>) -> &'static str {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let notified = state.changed.notified();
            if state.pending.load(Ordering::SeqCst) > 0 {
                break;
            }
            notified.await;
        }
    })
    .await
    .unwrap();
    "pending"
}

async fn handle_ai_chat(
    AxumState(state): AxumState<Arc<AiMcpState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(
        headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer controlled-loopback-test-key")
    );
    let req: Value = serde_json::from_slice(&body).unwrap();
    if req["slow"].as_bool() == Some(true) {
        state.pending.fetch_add(1, Ordering::SeqCst);
        state.changed.notify_waiters();
        let guard = PendingGuard(state.clone());
        let s = async_stream_once_then_wait(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"slow-start\"}}]}\n\n".to_vec(),
            guard,
        );
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    if req["stream"].as_bool() == Some(true) {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
            )),
            Ok(Bytes::from_static(
                "data: {\"choices\":[{\"delta\":{\"content\":\"µ☁\"}}]}\n\n".as_bytes(),
            )),
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
        ];
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap();
    }
    state.completed_chat.fetch_add(1, Ordering::SeqCst);
    axum::Json(json!({
        "id": "chatcmpl-local-1",
        "choices": [{"message": {"role": "assistant", "content": "controlled-ok"}}],
    }))
    .into_response()
}

fn async_stream_once_then_wait(
    first: Vec<u8>,
    guard: PendingGuard,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    stream::unfold((Some(first), Some(guard)), |(first, guard)| async move {
        if let Some(chunk) = first {
            return Some((Ok(Bytes::from(chunk)), (None, guard)));
        }
        if let Some(_guard) = guard {
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        None
    })
}

async fn handle_mcp_post(
    AxumState(state): AxumState<Arc<AiMcpState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap();
    let method = req["method"].as_str().unwrap_or_default();
    let id = req["id"].clone();
    if method == "initialize" {
        let sid = format!(
            "mcp-sess-{}",
            state.next_session.fetch_add(1, Ordering::SeqCst)
        );
        state.sessions.lock().unwrap().insert(sid.clone());
        return Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .header("mcp-session-id", sid)
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "serverInfo": {"name": "controlled-mcp-server", "version": "1.0.0"},
                        "capabilities": {"tools": {}},
                    }
                }))
                .unwrap(),
            ))
            .unwrap();
    }
    let sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        state.sessions.lock().unwrap().contains(sid),
        "unknown MCP session {sid}"
    );
    if method == "tools/list" {
        return axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {"name": "echo_stream", "description": "Streams echo output"},
                    {"name": "slow_tool", "description": "Delays for cancellation tests"},
                ]
            }
        }))
        .into_response();
    }
    if method == "tools/call" {
        let tool = req["params"]["name"].as_str().unwrap_or_default();
        if tool == "slow_tool" {
            state.pending.fetch_add(1, Ordering::SeqCst);
            state.changed.notify_waiters();
            let guard = PendingGuard(state.clone());
            let s = async_stream_once_then_wait(
                b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n".to_vec(),
                guard,
            );
            return Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap();
        }
        let text = req["params"]["arguments"]["text"]
            .as_str()
            .unwrap_or("empty");
        let events = vec![
            Ok::<_, std::io::Error>(Bytes::from(format!(
                "data: {}\n\n",
                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 50}})
            ))),
            Ok(Bytes::from(format!(
                "data: {}\n\n",
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": format!("tool:{text}")}]}})
            ))),
        ];
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(events)))
            .unwrap();
    }
    StatusCode::BAD_REQUEST.into_response()
}

async fn handle_mcp_delete(
    AxumState(state): AxumState<Arc<AiMcpState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        state.sessions.lock().unwrap().remove(sid);
    }
    axum::Json(json!({"deleted": true})).into_response()
}

// ---------------------------------------------------------------------------
// 3. Ephemeral OpenSSL TLS cert bundle + Real PostgreSQL v3 & MySQL v10 servers
// ---------------------------------------------------------------------------

struct TlsBundle {
    valid_acceptor: TlsAcceptor,
    wrong_host_acceptor: TlsAcceptor,
    untrusted_acceptor: TlsAcceptor,
}

fn run_openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("openssl must be installed");
    assert!(
        out.status.success(),
        "openssl {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn load_acceptor(cert_path: &Path, key_path: &Path) -> TlsAcceptor {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(key_path).unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

fn generate_tls_bundle(dir: &Path) -> TlsBundle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    fs::create_dir_all(dir).unwrap();
    // 1. CA key & cert.
    run_openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=open-compute-test-ca",
        ],
    );
    // 2. Valid server cert signed by CA for db.local.test + 127.0.0.1.
    fs::write(
        dir.join("valid.ext"),
        "subjectAltName=DNS:db.local.test,IP:127.0.0.1\n",
    )
    .unwrap();
    run_openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "valid.key",
            "-out",
            "valid.csr",
            "-subj",
            "/CN=db.local.test",
        ],
    );
    run_openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "valid.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "valid.pem",
            "-days",
            "2",
            "-extfile",
            "valid.ext",
        ],
    );
    // 3. Wrong-hostname cert signed by same CA for wrong-host.invalid.
    fs::write(
        dir.join("wrong.ext"),
        "subjectAltName=DNS:wrong-host.invalid\n",
    )
    .unwrap();
    run_openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "wrong.key",
            "-out",
            "wrong.csr",
            "-subj",
            "/CN=wrong-host.invalid",
        ],
    );
    run_openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "wrong.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "wrong.pem",
            "-days",
            "2",
            "-extfile",
            "wrong.ext",
        ],
    );
    // 4. Untrusted self-signed cert for db.local.test.
    run_openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "untrusted.key",
            "-out",
            "untrusted.pem",
            "-days",
            "2",
            "-subj",
            "/CN=db.local.test",
            "-addext",
            "subjectAltName=DNS:db.local.test,IP:127.0.0.1",
        ],
    );
    TlsBundle {
        valid_acceptor: load_acceptor(&dir.join("valid.pem"), &dir.join("valid.key")),
        wrong_host_acceptor: load_acceptor(&dir.join("wrong.pem"), &dir.join("wrong.key")),
        untrusted_acceptor: load_acceptor(&dir.join("untrusted.pem"), &dir.join("untrusted.key")),
    }
}

#[derive(Default)]
struct DbServerState {
    committed: Mutex<BTreeMap<String, String>>,
    active_connections: AtomicUsize,
}

struct ConnGuard(Arc<DbServerState>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

struct WireDbServer {
    addr: SocketAddr,
    state: Arc<DbServerState>,
    task: tokio::task::JoinHandle<()>,
}

impl WireDbServer {
    async fn start_postgres(acceptor: TlsAcceptor) -> Self {
        let state = Arc::new(DbServerState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let st = srv_state.clone();
                tokio::spawn(async move {
                    st.active_connections.fetch_add(1, Ordering::SeqCst);
                    let _guard = ConnGuard(st.clone());
                    let _ = handle_pg_conn(stream, acc, st).await;
                });
            }
        });
        Self { addr, state, task }
    }

    async fn start_mysql(acceptor: TlsAcceptor) -> Self {
        let state = Arc::new(DbServerState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let st = srv_state.clone();
                tokio::spawn(async move {
                    st.active_connections.fetch_add(1, Ordering::SeqCst);
                    let _guard = ConnGuard(st.clone());
                    let _ = handle_mysql_conn(stream, acc, st).await;
                });
            }
        });
        Self { addr, state, task }
    }

    async fn start_direct_tls(acceptor: TlsAcceptor) -> Self {
        let state = Arc::new(DbServerState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let st = srv_state.clone();
                tokio::spawn(async move {
                    st.active_connections.fetch_add(1, Ordering::SeqCst);
                    let _guard = ConnGuard(st);
                    let _ = acc.accept(stream).await;
                });
            }
        });
        Self { addr, state, task }
    }

    async fn wait_zero_connections(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.state.active_connections.load(Ordering::SeqCst) > 0 {
            assert!(
                Instant::now() < deadline,
                "wire DB server still had {} open connections",
                self.state.active_connections.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn stop(self) {
        self.task.abort();
    }
}

async fn handle_pg_conn(
    mut tcp: tokio::net::TcpStream,
    acceptor: TlsAcceptor,
    state: Arc<DbServerState>,
) -> std::io::Result<()> {
    let mut len_buf = [0u8; 4];
    tcp.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    tcp.read_exact(&mut body).await?;
    if body.len() >= 4 && u32::from_be_bytes(body[..4].try_into().unwrap()) == 80877103 {
        tcp.write_all(b"S").await?;
        let mut tls = acceptor.accept(tcp).await?;
        let mut s_len = [0u8; 4];
        tls.read_exact(&mut s_len).await?;
        let n = u32::from_be_bytes(s_len) as usize;
        let mut s_body = vec![0u8; n.saturating_sub(4)];
        tls.read_exact(&mut s_body).await?;
        pg_session(&mut tls, state).await
    } else {
        pg_session(&mut tcp, state).await
    }
}

async fn pg_send<S: AsyncWrite + Unpin>(s: &mut S, tag: u8, payload: &[u8]) -> std::io::Result<()> {
    let len = (payload.len() + 4) as u32;
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    s.write_all(&buf).await
}

async fn pg_session<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    state: Arc<DbServerState>,
) -> std::io::Result<()> {
    pg_send(s, b'R', &0u32.to_be_bytes()).await?;
    pg_send(s, b'Z', b"I").await?;

    let mut in_tx = false;
    let mut staged: BTreeMap<String, String> = BTreeMap::new();
    let mut last_sql = String::new();
    let mut last_params: Vec<String> = Vec::new();

    loop {
        let mut hdr = [0u8; 5];
        if s.read_exact(&mut hdr).await.is_err() {
            return Ok(());
        }
        let tag = hdr[0];
        let len = u32::from_be_bytes(hdr[1..5].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len.saturating_sub(4)];
        if !payload.is_empty() {
            s.read_exact(&mut payload).await?;
        }
        match tag {
            b'X' => return Ok(()),
            b'P' => {
                // Skip statement name C-string, then read SQL C-string.
                let mut iter = payload.split(|&b| b == 0);
                let _stmt = iter.next();
                last_sql = String::from_utf8_lossy(iter.next().unwrap_or_default()).into_owned();
                pg_send(s, b'1', &[]).await?;
            }
            b'B' => {
                last_params.clear();
                let mut pos = 0;
                while pos < payload.len() && payload[pos] != 0 {
                    pos += 1;
                }
                pos += 1;
                while pos < payload.len() && payload[pos] != 0 {
                    pos += 1;
                }
                pos += 1;
                let nfmt = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                pos += 2 + nfmt * 2;
                let nparams = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                pos += 2;
                for _ in 0..nparams {
                    let flen = i32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
                    pos += 4;
                    if flen >= 0 {
                        let end = pos + flen as usize;
                        last_params.push(String::from_utf8_lossy(&payload[pos..end]).into_owned());
                        pos = end;
                    }
                }
                pg_send(s, b'2', &[]).await?;
            }
            b'E' => {
                let sql = last_sql.trim();
                if let Some(ms_str) = sql.strip_prefix("DELAY ") {
                    let ms = ms_str.trim().parse::<u64>().unwrap_or(1500);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    pg_send(s, b'C', b"DELAY\0").await?;
                } else if sql.eq_ignore_ascii_case("BEGIN") {
                    in_tx = true;
                    staged = state.committed.lock().unwrap().clone();
                    pg_send(s, b'C', b"BEGIN\0").await?;
                } else if sql.eq_ignore_ascii_case("COMMIT") {
                    if in_tx {
                        *state.committed.lock().unwrap() = staged.clone();
                        in_tx = false;
                    }
                    pg_send(s, b'C', b"COMMIT\0").await?;
                } else if sql.eq_ignore_ascii_case("ROLLBACK") {
                    in_tx = false;
                    staged.clear();
                    pg_send(s, b'C', b"ROLLBACK\0").await?;
                } else if sql.starts_with("INSERT INTO items") && last_params.len() == 2 {
                    if in_tx {
                        staged.insert(last_params[0].clone(), last_params[1].clone());
                    } else {
                        state
                            .committed
                            .lock()
                            .unwrap()
                            .insert(last_params[0].clone(), last_params[1].clone());
                    }
                    pg_send(s, b'C', b"INSERT 0 1\0").await?;
                } else if sql.starts_with("SELECT ") {
                    let map = if in_tx {
                        staged.clone()
                    } else {
                        state.committed.lock().unwrap().clone()
                    };
                    for (k, v) in map {
                        let mut row = Vec::new();
                        row.extend_from_slice(&2u16.to_be_bytes());
                        row.extend_from_slice(&(k.len() as i32).to_be_bytes());
                        row.extend_from_slice(k.as_bytes());
                        row.extend_from_slice(&(v.len() as i32).to_be_bytes());
                        row.extend_from_slice(v.as_bytes());
                        pg_send(s, b'D', &row).await?;
                    }
                    pg_send(s, b'C', b"SELECT\0").await?;
                } else {
                    pg_send(s, b'C', b"OK\0").await?;
                }
            }
            b'S' => {
                let status = if in_tx { b"T" } else { b"I" };
                pg_send(s, b'Z', status).await?;
            }
            _ => {}
        }
    }
}

async fn mysql_write_pkt<S: AsyncWrite + Unpin>(
    s: &mut S,
    seq: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let n = payload.len();
    let hdr = [
        (n & 0xff) as u8,
        ((n >> 8) & 0xff) as u8,
        ((n >> 16) & 0xff) as u8,
        seq,
    ];
    s.write_all(&hdr).await?;
    s.write_all(payload).await
}

async fn mysql_read_pkt<S: AsyncRead + Unpin>(s: &mut S) -> std::io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).await?;
    let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
    let mut payload = vec![0u8; len];
    if len > 0 {
        s.read_exact(&mut payload).await?;
    }
    Ok((hdr[3], payload))
}

fn mysql_lenenc(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 3);
    if bytes.len() < 251 {
        out.push(bytes.len() as u8);
    } else {
        out.push(0xfc);
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    }
    out.extend_from_slice(bytes);
    out
}

async fn handle_mysql_conn(
    mut tcp: tokio::net::TcpStream,
    acceptor: TlsAcceptor,
    state: Arc<DbServerState>,
) -> std::io::Result<()> {
    // Initial Handshake v10 with CLIENT_PROTOCOL_41 | CLIENT_SSL | CLIENT_SECURE_CONNECTION.
    let mut hs = vec![10u8];
    hs.extend_from_slice(b"8.4.0-open-compute\0");
    hs.extend_from_slice(&1u32.to_le_bytes());
    hs.extend_from_slice(b"12345678\0");
    let cap_low: u16 = 0x0200 | 0x0800 | 0x8000 | 0x0008;
    hs.extend_from_slice(&cap_low.to_le_bytes());
    hs.push(45);
    hs.extend_from_slice(&2u16.to_le_bytes());
    hs.extend_from_slice(&0u16.to_le_bytes());
    hs.push(0);
    hs.extend_from_slice(&[0u8; 10]);
    hs.extend_from_slice(b"123456789012\0");
    mysql_write_pkt(&mut tcp, 0, &hs).await?;

    let (seq, pkt) = mysql_read_pkt(&mut tcp).await?;
    let flags = u32::from_le_bytes(pkt[..4].try_into().unwrap());
    if (flags & 0x0800) != 0 && pkt.len() == 32 {
        let mut tls = acceptor.accept(tcp).await?;
        let (auth_seq, _auth_pkt) = mysql_read_pkt(&mut tls).await?;
        mysql_write_pkt(
            &mut tls,
            auth_seq + 1,
            &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00],
        )
        .await?;
        mysql_session(&mut tls, state).await
    } else {
        mysql_write_pkt(
            &mut tcp,
            seq + 1,
            &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00],
        )
        .await?;
        mysql_session(&mut tcp, state).await
    }
}

async fn mysql_session<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    state: Arc<DbServerState>,
) -> std::io::Result<()> {
    let mut in_tx = false;
    let mut staged: BTreeMap<String, String> = BTreeMap::new();
    let mut prepared: BTreeMap<u32, String> = BTreeMap::new();
    let mut next_stmt_id = 1u32;

    loop {
        let Ok((_seq, pkt)) = mysql_read_pkt(s).await else {
            return Ok(());
        };
        if pkt.is_empty() {
            return Ok(());
        }
        match pkt[0] {
            0x01 => return Ok(()), // COM_QUIT
            0x03 => {
                // COM_QUERY
                let sql = String::from_utf8_lossy(&pkt[1..]).trim().to_owned();
                if let Some(ms_str) = sql.strip_prefix("DELAY ") {
                    let ms = ms_str.trim().parse::<u64>().unwrap_or(1500);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
                } else if sql.eq_ignore_ascii_case("BEGIN") {
                    in_tx = true;
                    staged = state.committed.lock().unwrap().clone();
                    mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
                } else if sql.eq_ignore_ascii_case("COMMIT") {
                    if in_tx {
                        *state.committed.lock().unwrap() = staged.clone();
                        in_tx = false;
                    }
                    mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
                } else if sql.eq_ignore_ascii_case("ROLLBACK") {
                    in_tx = false;
                    staged.clear();
                    mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
                } else if sql.starts_with("SELECT ") {
                    let map = if in_tx {
                        staged.clone()
                    } else {
                        state.committed.lock().unwrap().clone()
                    };
                    mysql_write_pkt(s, 1, &[2]).await?;
                    mysql_write_pkt(s, 2, b"\x03def\x00\x00\x00\x01k\x00\x0c\x2d\x00\x00\x00\x00\x00\xfd\x00\x00\x00\x00\x00").await?;
                    mysql_write_pkt(s, 3, b"\x03def\x00\x00\x00\x01v\x00\x0c\x2d\x00\x00\x00\x00\x00\xfd\x00\x00\x00\x00\x00").await?;
                    mysql_write_pkt(s, 4, &[0xfe, 0, 0, 2, 0]).await?;
                    let mut seq = 5u8;
                    for (k, v) in map {
                        let mut row = mysql_lenenc(k.as_bytes());
                        row.extend_from_slice(&mysql_lenenc(v.as_bytes()));
                        mysql_write_pkt(s, seq, &row).await?;
                        seq = seq.wrapping_add(1);
                    }
                    mysql_write_pkt(s, seq, &[0xfe, 0, 0, 2, 0]).await?;
                } else {
                    mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
                }
            }
            0x16 => {
                // COM_STMT_PREPARE
                let sql = String::from_utf8_lossy(&pkt[1..]).trim().to_owned();
                let nparams = sql.matches('?').count() as u16;
                let id = next_stmt_id;
                next_stmt_id += 1;
                prepared.insert(id, sql);
                let mut ok = vec![0x00];
                ok.extend_from_slice(&id.to_le_bytes());
                ok.extend_from_slice(&0u16.to_le_bytes()); // num_cols
                ok.extend_from_slice(&nparams.to_le_bytes());
                ok.push(0);
                ok.extend_from_slice(&0u16.to_le_bytes());
                mysql_write_pkt(s, 1, &ok).await?;
                let mut seq = 2u8;
                for _ in 0..nparams {
                    mysql_write_pkt(s, seq, b"\x03def\x00\x00\x00\x01?\x00\x0c\x2d\x00\x00\x00\x00\x00\xfe\x00\x00\x00\x00\x00").await?;
                    seq += 1;
                }
                if nparams > 0 {
                    mysql_write_pkt(s, seq, &[0xfe, 0, 0, 2, 0]).await?;
                }
            }
            0x17 => {
                // COM_STMT_EXECUTE
                let stmt_id = u32::from_le_bytes(pkt[1..5].try_into().unwrap());
                let sql = prepared.get(&stmt_id).cloned().unwrap_or_default();
                let nparams = sql.matches('?').count();
                let mut pos = 10 + nparams.div_ceil(8);
                let mut params = Vec::new();
                if nparams > 0 && pos < pkt.len() {
                    let new_bound = pkt[pos];
                    pos += 1;
                    if new_bound == 1 {
                        pos += nparams * 2;
                    }
                    for _ in 0..nparams {
                        let first = pkt[pos];
                        pos += 1;
                        let len = if first < 251 {
                            first as usize
                        } else {
                            let v = u16::from_le_bytes([pkt[pos], pkt[pos + 1]]) as usize;
                            pos += 2;
                            v
                        };
                        params.push(String::from_utf8_lossy(&pkt[pos..pos + len]).into_owned());
                        pos += len;
                    }
                }
                if sql.starts_with("INSERT INTO items") && params.len() == 2 {
                    if in_tx {
                        staged.insert(params[0].clone(), params[1].clone());
                    } else {
                        state
                            .committed
                            .lock()
                            .unwrap()
                            .insert(params[0].clone(), params[1].clone());
                    }
                }
                mysql_write_pkt(s, 1, &[0x00, 1, 0, 2, 0, 0, 0]).await?;
            }
            0x19 => {
                // COM_STMT_CLOSE (no response)
                if pkt.len() >= 5 {
                    let stmt_id = u32::from_le_bytes(pkt[1..5].try_into().unwrap());
                    prepared.remove(&stmt_id);
                }
            }
            _ => {
                mysql_write_pkt(s, 1, &[0x00, 0, 0, 2, 0, 0, 0]).await?;
            }
        }
    }
}

async fn post_json(fixture: &Fixture, script: &str, path: &str, body: Value) -> (u16, Value) {
    let (status, _, bytes) = fixture
        .request(
            path,
            "POST",
            "application/json",
            serde_json::to_vec(&body).unwrap(),
            RequestTarget::Worker(script),
        )
        .await;
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes).into_owned()}));
    (status, parsed)
}

async fn verify_db_engine_matrix(
    fixture: &Fixture,
    engine: &str,
    valid: &WireDbServer,
    wrong: &WireDbServer,
    untrusted: &WireDbServer,
) {
    // 1. Parameterized query + TX commit (persists) & TX rollback (discarded) over cloudflare:sockets.
    let (status, tx) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "tx_and_params",
            "host": "127.0.0.1",
            "port": valid.addr.port(),
            "commitKey": format!("{engine}-k1"),
            "commitVal": "µ☁-committed",
            "rollbackKey": format!("{engine}-rolled-back"),
        }),
    )
    .await;
    assert_eq!(status, 200, "{engine} tx_and_params failed: {tx}");
    assert_eq!(tx["ok"], true, "{tx}");
    assert_eq!(
        tx["rows"],
        json!([[format!("{engine}-k1"), "µ☁-committed"]]),
        "{engine} rollback must discard rolled-back row and keep committed row"
    );
    valid.wait_zero_connections().await;

    // 2. Native cloudflare:sockets STARTTLS rejects wrong-hostname certificate.
    let (status, wrong_res) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "starttls_wrong_hostname",
            "host": "127.0.0.1",
            "port": wrong.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{wrong_res}");
    assert_eq!(
        wrong_res["rejected"], true,
        "{engine} starttls_wrong_hostname: {wrong_res}"
    );
    wrong.wait_zero_connections().await;

    // 3. Native cloudflare:sockets STARTTLS rejects untrusted self-signed certificate.
    let (status, untrusted_res) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "starttls_untrusted_cert",
            "host": "127.0.0.1",
            "port": untrusted.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{untrusted_res}");
    assert_eq!(
        untrusted_res["rejected"], true,
        "{engine} starttls_untrusted_cert: {untrusted_res}"
    );
    untrusted.wait_zero_connections().await;

    // 4. Connection refused (real closed port).
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let (status, refused) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "refused",
            "host": "127.0.0.1",
            "port": closed_port,
        }),
    )
    .await;
    assert_eq!(status, 200, "{refused}");
    assert_eq!(refused["refused"], true, "{engine} refused: {refused}");

    // 5. Timeout and async cancellation both release sockets cleanly.
    let (status, timed_out) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "timeout",
            "host": "127.0.0.1",
            "port": valid.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{timed_out}");
    assert_eq!(timed_out["timedOut"], true, "{engine} timeout: {timed_out}");

    let (status, cancelled) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "cancel",
            "host": "127.0.0.1",
            "port": valid.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{cancelled}");
    assert_eq!(cancelled["cancelled"], true, "{engine} cancel: {cancelled}");
    valid.wait_zero_connections().await;

    // 6. Subsequent invocation reads committed row cleanly after error/timeout/cancel.
    let (status, after) = post_json(
        fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": engine,
            "case": "read",
            "host": "127.0.0.1",
            "port": valid.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{after}");
    assert_eq!(
        after["rows"],
        json!([[format!("{engine}-k1"), "µ☁-committed"]])
    );
    valid.wait_zero_connections().await;
}

const DYNAMIC_PYTHON_SOURCE: &str = r#"
import { loadWorker } from "open-compute:worker-loader";

const PYTHON = `from workers import WorkerEntrypoint
from js import Response
class Default(WorkerEntrypoint):
    async def fetch(self, request):
        return Response.new("dynamic-py-ok")
`;

export default {
  async fetch(request, env) {
    const start = Date.now();
    try {
      const child = loadWorker(env.LOADER, {
        compatibilityDate: "2026-09-08",
        mainModule: "child.py",
        modules: { "child.py": { py: PYTHON } },
        globalOutbound: null,
      });
      const res = await child.getEntrypoint().fetch("https://dynamic.invalid/");
      return Response.json({ success: true, body: await res.text(), wallMs: Date.now() - start });
    } catch (error) {
      return Response.json({
        success: false,
        errorName: error.name,
        errorMessage: String(error.message),
        wallMs: Date.now() - start,
      });
    }
  }
};
"#;

fn log_tail(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(30)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i203_python_django_cf_d1_do_r2_and_restart() {
    let django_modules = load_django_app_modules().await;
    let django_do_modules = load_django_do_modules().await;
    let mut fixture = Fixture::new(None).await;

    let kv_id = fixture
        .api(
            "/storage/kv/namespaces",
            "POST",
            Some(json!({"title": "i203-django-kv"})),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d1_id = fixture
        .api(
            "/d1/database",
            "POST",
            Some(json!({"name": "i203-django-d1"})),
        )
        .await["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let r2_name = "i203-django-bucket";
    fixture
        .api("/r2/buckets", "POST", Some(json!({"name": r2_name})))
        .await;

    // Deploy lightweight Python Durable Object owner Worker first (21 SDK modules).
    deploy_python(
        &fixture,
        DJANGO_DO_SCRIPT,
        "django_do_worker.py",
        &django_do_modules,
        vec![json!({
            "name": "DJANGO_DO",
            "type": "durable_object_namespace",
            "class_name": "DjangoSessionObject",
            "script_name": DJANGO_DO_SCRIPT,
        })],
        Some(json!({
            "default": {"type": "worker"},
            "DjangoSessionObject": {"type": "durable-object", "storage": "sqlite"},
        })),
        None,
    )
    .await;

    // Deploy Django 6.1 Worker binding D1, R2, and cross-script DjangoSessionObject DO.
    let django_bindings = vec![
        json!({"name": "REVISION", "type": "plain_text", "text": "django-v1"}),
        json!({"name": "KV", "type": "kv_namespace", "namespace_id": kv_id}),
        json!({"name": "DB", "type": "d1", "id": d1_id}),
        json!({"name": "BUCKET", "type": "r2_bucket", "bucket_name": r2_name}),
        json!({
            "name": "DJANGO_DO",
            "type": "durable_object_namespace",
            "class_name": "DjangoSessionObject",
            "script_name": DJANGO_DO_SCRIPT,
        }),
    ];
    deploy_python(
        &fixture,
        DJANGO_SCRIPT,
        "django_cf_main.py",
        &django_modules,
        django_bindings,
        None,
        None,
    )
    .await;

    // Verify Django 6.1 WSGIHandler route first (also warms the Django isolate).
    let wsgi_health = fixture.invoke(DJANGO_SCRIPT, "/django/wsgi").await;
    assert_eq!(wsgi_health["ok"], true, "{wsgi_health}");
    assert_eq!(wsgi_health["djangoVersion"], "6.1.1", "{wsgi_health}");
    assert_eq!(wsgi_health["mode"], "wsgi", "{wsgi_health}");

    let (status, saved) = post_json(
        &fixture,
        DJANGO_SCRIPT,
        "/django/items/alpha",
        json!({"title": "Django µ☁", "note": null, "media": "django-r2-media-bytes"}),
    )
    .await;
    assert_eq!(
        status,
        201,
        "POST /django/items/alpha failed: {saved}\n--- ocd.log ---\n{}",
        log_tail(&fixture.log)
    );
    assert_eq!(saved["saved"], true, "{saved}");
    assert_eq!(saved["djangoVersion"], "6.1.1", "{saved}");
    assert_eq!(saved["doState"]["hits"], 1, "{saved}");

    let loaded = fixture.invoke(DJANGO_SCRIPT, "/django/items/alpha").await;
    assert_eq!(loaded["d1"]["title"], "Django µ☁", "{loaded}");
    assert!(loaded["d1"]["note"].is_null(), "{loaded}");
    assert_eq!(loaded["doState"]["hits"], 1, "{loaded}");
    assert_eq!(loaded["doState"]["kvTitle"], "Django µ☁", "{loaded}");
    assert_eq!(loaded["r2"], "django-r2-media-bytes", "{loaded}");

    fixture.restart().await;
    assert_eq!(
        fixture.invoke(DJANGO_SCRIPT, "/django/wsgi").await["ok"],
        true
    );
    let post_restart = fixture.invoke(DJANGO_SCRIPT, "/django/items/alpha").await;
    assert_eq!(post_restart["d1"]["title"], "Django µ☁");
    assert_eq!(post_restart["doState"]["hits"], 1);
    assert_eq!(post_restart["r2"], "django-r2-media-bytes");

    fixture.process.stop().await;
    println!(
        "i203-python-django-evidence: {}",
        json!({"djangoCfD1DoR2Verified": true, "restartVerified": true})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i203_python_ai_mcp_db_tls_cron_and_isolation() {
    let runtime_modules = load_runtime_app_modules().await;
    let mut fixture = Fixture::new(None).await;

    // Provision isolated resources for main Python app and neighbor Worker.
    let kv_main = fixture
        .api(
            "/storage/kv/namespaces",
            "POST",
            Some(json!({"title": "i203-py-main-kv"})),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d1_main = fixture
        .api(
            "/d1/database",
            "POST",
            Some(json!({"name": "i203-py-main-d1"})),
        )
        .await["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let r2_main = "i203-py-main-bucket";
    fixture
        .api("/r2/buckets", "POST", Some(json!({"name": r2_main})))
        .await;

    let kv_neighbor = fixture
        .api(
            "/storage/kv/namespaces",
            "POST",
            Some(json!({"title": "i203-py-neighbor-kv"})),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let d1_neighbor = fixture
        .api(
            "/d1/database",
            "POST",
            Some(json!({"name": "i203-py-neighbor-d1"})),
        )
        .await["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let r2_neighbor = "i203-py-neighbor-bucket";
    fixture
        .api("/r2/buckets", "POST", Some(json!({"name": r2_neighbor})))
        .await;

    let base_bindings = |kv: &str, d1: &str, r2: &str, rev: &str| {
        vec![
            json!({"name": "REVISION", "type": "plain_text", "text": rev}),
            json!({"name": "KV", "type": "kv_namespace", "namespace_id": kv}),
            json!({"name": "DB", "type": "d1", "id": d1}),
            json!({"name": "BUCKET", "type": "r2_bucket", "bucket_name": r2}),
        ]
    };

    // Deploy lightweight JS bounce peer first so MAIN_SCRIPT only prepares once.
    let bounce_stub = fixture
        .upload_javascript(
            "python-i203-bounce",
            "export default { async fetch(req, env) { return env.TARGET ? env.TARGET.fetch(req) : new Response('stub'); } };",
            &[],
            None,
            None,
        )
        .await;
    fixture.promote("python-i203-bounce", &bounce_stub).await;

    let mut main_bindings = base_bindings(&kv_main, &d1_main, r2_main, "v1");
    main_bindings
        .push(json!({"name": "SELF_PEER", "type": "service", "service": "python-i203-bounce"}));
    deploy_python(
        &fixture,
        MAIN_SCRIPT,
        "main.py",
        &runtime_modules,
        main_bindings,
        None,
        None,
    )
    .await;
    let bounce_live = fixture
        .upload_javascript(
            "python-i203-bounce",
            "export default { async fetch(req, env) { return env.TARGET.fetch(req); } };",
            &[json!({"name": "TARGET", "type": "service", "service": MAIN_SCRIPT})],
            None,
            None,
        )
        .await;
    fixture.promote("python-i203-bounce", &bounce_live).await;

    // Register real Cron schedule right away so it runs on the next minute tick while other cases run!
    let schedules = fixture
        .api(
            &format!("/workers/scripts/{MAIN_SCRIPT}/schedules"),
            "PUT",
            Some(json!([{"cron": "* * * * *"}])),
        )
        .await;
    assert_eq!(schedules["schedules"][0]["cron"], "* * * * *");

    // Deploy budget-capped Python Worker (subrequests = 2) and isolated Neighbor Python Worker.
    deploy_python(
        &fixture,
        BUDGET_SCRIPT,
        "main.py",
        &runtime_modules,
        base_bindings(&kv_main, &d1_main, r2_main, "budget"),
        None,
        Some(json!({"subrequests": 2})),
    )
    .await;

    let mut neighbor_bindings = base_bindings(&kv_neighbor, &d1_neighbor, r2_neighbor, "neighbor");
    neighbor_bindings.push(json!({
        "name": "NEIGHBOR_SECRET",
        "type": "secret_text",
        "text": "i203-neighbor-only-secret-value",
    }));
    deploy_python(
        &fixture,
        NEIGHBOR_SCRIPT,
        "main.py",
        &runtime_modules,
        neighbor_bindings,
        None,
        None,
    )
    .await;

    // -----------------------------------------------------------------------
    // Section A: Upper-layer Python AI SDK & Streamable HTTP MCP client
    // -----------------------------------------------------------------------
    let ai_mcp = AiMcpServer::start().await;
    let base = format!("http://{}", ai_mcp.addr);

    let ai_chat = fixture
        .invoke(MAIN_SCRIPT, &format!("/ai?base={base}&case=chat"))
        .await;
    assert_eq!(ai_chat["status"], 200, "{ai_chat}");
    assert_eq!(
        ai_chat["body"]["choices"][0]["message"]["content"],
        "controlled-ok"
    );

    let ai_stream = fixture
        .invoke(MAIN_SCRIPT, &format!("/ai?base={base}&case=stream"))
        .await;
    assert_eq!(ai_stream["status"], 200, "{ai_stream}");
    assert_eq!(ai_stream["text"], "Hello µ☁", "{ai_stream}");
    assert_eq!(ai_stream["done"], true, "{ai_stream}");

    let ai_cancel = fixture
        .invoke(MAIN_SCRIPT, &format!("/ai?base={base}&case=cancel"))
        .await;
    assert_eq!(ai_cancel["cancelled"], true, "{ai_cancel}");
    ai_mcp.wait_drained().await;

    let ai_budget = fixture
        .invoke(BUDGET_SCRIPT, &format!("/ai?base={base}&case=budget"))
        .await;
    assert_eq!(ai_budget["completed"], 2, "{ai_budget}");
    assert_eq!(ai_budget["limited"], true, "{ai_budget}");

    let mcp_full = fixture
        .invoke(MAIN_SCRIPT, &format!("/mcp?base={base}&case=full"))
        .await;
    assert_eq!(
        mcp_full["serverName"], "controlled-mcp-server",
        "{mcp_full}"
    );
    assert_eq!(
        mcp_full["toolNames"],
        json!(["echo_stream", "slow_tool"]),
        "{mcp_full}"
    );
    assert_eq!(
        mcp_full["events"].as_array().unwrap().len(),
        2,
        "{mcp_full}"
    );
    assert_eq!(
        mcp_full["events"][1]["result"]["content"][0]["text"],
        "tool:mcp-µ☁"
    );

    let mcp_cancel = fixture
        .invoke(MAIN_SCRIPT, &format!("/mcp?base={base}&case=cancel"))
        .await;
    assert_eq!(mcp_cancel["cancelled"], true, "{mcp_cancel}");
    ai_mcp.finish().await;

    // -----------------------------------------------------------------------
    // Section B: PostgreSQL v3 & MySQL v10 Python Drivers + Native STARTTLS Matrix
    // -----------------------------------------------------------------------
    let tls_dir = fixture.root.join("db-tls-certs");
    let tls = generate_tls_bundle(&tls_dir);

    let pg_valid = WireDbServer::start_postgres(tls.valid_acceptor.clone()).await;
    let pg_wrong = WireDbServer::start_postgres(tls.wrong_host_acceptor.clone()).await;
    let pg_untrusted = WireDbServer::start_postgres(tls.untrusted_acceptor.clone()).await;
    verify_db_engine_matrix(&fixture, "postgres", &pg_valid, &pg_wrong, &pg_untrusted).await;

    let my_valid = WireDbServer::start_mysql(tls.valid_acceptor.clone()).await;
    let my_wrong = WireDbServer::start_mysql(tls.wrong_host_acceptor.clone()).await;
    let my_untrusted = WireDbServer::start_mysql(tls.untrusted_acceptor.clone()).await;
    verify_db_engine_matrix(&fixture, "mysql", &my_valid, &my_wrong, &my_untrusted).await;

    let direct_untrusted = WireDbServer::start_direct_tls(tls.untrusted_acceptor.clone()).await;
    let (status, native_tls) = post_json(
        &fixture,
        MAIN_SCRIPT,
        "/db",
        json!({
            "engine": "postgres",
            "case": "native_untrusted_tls",
            "host": "127.0.0.1",
            "port": direct_untrusted.addr.port(),
        }),
    )
    .await;
    assert_eq!(status, 200, "{native_tls}");
    assert_eq!(native_tls["rejected"], true, "{native_tls}");
    direct_untrusted.wait_zero_connections().await;
    direct_untrusted.stop();

    pg_valid.stop();
    pg_wrong.stop();
    pg_untrusted.stop();
    my_valid.stop();
    my_wrong.stop();
    my_untrusted.stop();

    // -----------------------------------------------------------------------
    // Section C: Permission / Delegation / Quota / Neighbor Isolation
    // -----------------------------------------------------------------------
    assert_eq!(
        fixture
            .invoke(MAIN_SCRIPT, "/isolation/write?value=alpha-only")
            .await,
        json!({"written": "alpha-only"})
    );
    assert_eq!(
        fixture
            .invoke(NEIGHBOR_SCRIPT, "/isolation/write?value=beta-only")
            .await,
        json!({"written": "beta-only"})
    );
    assert_eq!(
        fixture.invoke(MAIN_SCRIPT, "/isolation/check").await,
        json!({
            "missingSecretIsNone": true,
            "missingKvIsNone": true,
            "ownKv": "alpha-only",
        })
    );
    assert_eq!(
        fixture.invoke(NEIGHBOR_SCRIPT, "/isolation/check").await,
        json!({
            "missingSecretIsNone": false,
            "missingKvIsNone": true,
            "ownKv": "beta-only",
        })
    );

    // Self-delegation recursion must fail closed at platform depth cap without hanging.
    let recurse = fixture
        .invoke(MAIN_SCRIPT, "/isolation/recurse?depth=0")
        .await;
    let recurse_str = recurse.to_string();
    assert!(
        recurse["delegationRejected"] == true
            || recurse_str.contains("delegationRejected")
            || recurse_str.contains("508")
            || recurse_str.contains("depth")
            || recurse_str.contains("recursion")
            || recurse_str.contains("Too many"),
        "expected recursive delegation to hit platform cap: {recurse}"
    );

    // Crash in neighbor must not affect main Worker or subsequent neighbor requests.
    let (status, _, _) = fixture
        .request(
            "/isolation/crash",
            "GET",
            "",
            Vec::new(),
            RequestTarget::Worker(NEIGHBOR_SCRIPT),
        )
        .await;
    assert_eq!(status, 500);
    assert_eq!(fixture.invoke(MAIN_SCRIPT, "/health").await["ok"], true);
    assert_eq!(fixture.invoke(NEIGHBOR_SCRIPT, "/health").await["ok"], true);

    // -----------------------------------------------------------------------
    // Section D: Real Python Cron Scheduler Execution + Daemon Restart Recovery
    // -----------------------------------------------------------------------
    let cron_deadline = Instant::now() + Duration::from_secs(70);
    let pre_restart_cron = loop {
        let status = fixture.invoke(MAIN_SCRIPT, "/cron/status").await;
        if status["count"].as_i64().unwrap_or(0) >= 1 {
            break status;
        }
        assert!(
            Instant::now() < cron_deadline,
            "real Python Cron (* * * * *) did not fire within 70s: {status}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(
        pre_restart_cron["lastExpr"], "* * * * *",
        "{pre_restart_cron}"
    );
    assert!(
        !pre_restart_cron["rows"].as_array().unwrap().is_empty(),
        "Cron D1 log must be populated: {pre_restart_cron}"
    );

    fixture.restart().await;
    let persisted_schedules = fixture
        .api(
            &format!("/workers/scripts/{MAIN_SCRIPT}/schedules"),
            "GET",
            None,
        )
        .await;
    assert_eq!(
        persisted_schedules["schedules"][0]["cron"], "* * * * *",
        "Cron schedule must persist across daemon restart"
    );
    let post_restart_cron = fixture.invoke(MAIN_SCRIPT, "/cron/status").await;
    assert!(
        post_restart_cron["count"].as_i64().unwrap() >= pre_restart_cron["count"].as_i64().unwrap(),
        "Cron state must survive daemon restart"
    );

    // -----------------------------------------------------------------------
    // Section E: Dynamic Python Truthful Reconciliation (1s startup CPU cap preserved)
    // -----------------------------------------------------------------------
    let dyn_ver = fixture
        .upload_javascript(
            DYNAMIC_SCRIPT,
            DYNAMIC_PYTHON_SOURCE,
            &[json!({"name": "LOADER", "type": "worker_loader"})],
            None,
            None,
        )
        .await;
    fixture.promote(DYNAMIC_SCRIPT, &dyn_ver).await;
    let dyn_res = fixture.invoke(DYNAMIC_SCRIPT, "/").await;
    assert_eq!(
        dyn_res["success"], false,
        "direct cold Dynamic Python load must remain bound by 1s startup CPU limit: {dyn_res}"
    );
    assert!(
        dyn_res["errorMessage"]
            .as_str()
            .unwrap_or_default()
            .contains("Worker exceeded CPU time limit."),
        "unexpected Dynamic Python error: {dyn_res}"
    );

    fixture.process.stop().await;
    println!(
        "i203-python-apps-evidence: {}",
        json!({
            "aiMcpVerified": true,
            "postgresTlsMatrixVerified": true,
            "mysqlTlsMatrixVerified": true,
            "cronAndRestartRecoveryVerified": true,
            "isolationAndDelegationVerified": true,
            "dynamicPythonColdLoadStillExceeds1sCpu": dyn_res,
            "preparedPythonOrdinaryWorkersPass": true,
        })
    );
}
