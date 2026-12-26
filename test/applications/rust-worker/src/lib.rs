use axum::extract::Path as AxumPath;
use axum::routing::get as axum_get;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tower_service::Service;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use worker::d1::D1Type;
use worker::*;

#[derive(Debug, Serialize, Deserialize)]
pub struct QueuePayload {
    id: String,
    source: String,
    value: i32,
}

#[derive(Debug, Deserialize)]
struct D1ItemRow {
    id: String,
    note: Option<String>,
    payload: Vec<u8>,
    count: i32,
}

#[derive(Debug, Deserialize)]
struct SqlStateRow {
    count: i64,
    alarms: i64,
    ws_messages: i64,
}

#[durable_object]
pub struct RustCounter {
    state: State,
    env: Env,
}

impl DurableObject for RustCounter {
    fn new(state: State, env: Env) -> Self {
        let sql = state.storage().sql();
        let _ = sql.exec(
            "CREATE TABLE IF NOT EXISTS rust_state (id INTEGER PRIMARY KEY, count INTEGER NOT NULL, alarms INTEGER NOT NULL, ws_messages INTEGER NOT NULL)",
            None,
        );
        let _ = sql.exec(
            "INSERT OR IGNORE INTO rust_state (id, count, alarms, ws_messages) VALUES (1, 0, 0, 0)",
            None,
        );
        Self { state, env }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        match self.handle_fetch(req).await {
            Ok(resp) => Ok(resp),
            Err(err) => {
                console_error!("RustCounter fetch error: {err}");
                Response::error(format!("rust-do-err: {err}"), 418)
            }
        }
    }

    async fn alarm(&self) -> Result<Response> {
        self.state.storage().sql().exec(
            "UPDATE rust_state SET alarms = alarms + 1 WHERE id = 1",
            None,
        )?;
        Response::ok("alarm-ok")
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        self.state.storage().sql().exec(
            "UPDATE rust_state SET ws_messages = ws_messages + 1 WHERE id = 1",
            None,
        )?;
        match message {
            WebSocketIncomingMessage::String(text) => {
                ws.send_with_str(format!("rust-do-ws:{text}"))?;
            }
            WebSocketIncomingMessage::Binary(bytes) => {
                ws.send_with_bytes(bytes)?;
            }
        }
        Ok(())
    }

    async fn websocket_close(
        &self,
        _ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn websocket_error(&self, _ws: WebSocket, _error: Error) -> Result<()> {
        Ok(())
    }
}

impl RustCounter {
    async fn handle_fetch(&self, req: Request) -> Result<Response> {
        let url = req.url()?;
        let path = url.path();
        let revision = self
            .env
            .var("REVISION")
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "v1".to_string());

        if path.ends_with("/ws") {
            let pair = WebSocketPair::new()?;
            let server = pair.server;
            self.state.accept_web_socket(&server);
            return Response::from_websocket(pair.client);
        }

        if path.ends_with("/inc") {
            self.state.storage().sql().exec(
                "UPDATE rust_state SET count = count + ? WHERE id = 1",
                vec![SqlStorageValue::Integer(1)],
            )?;
            let row: SqlStateRow = self
                .state
                .storage()
                .sql()
                .exec(
                    "SELECT count, alarms, ws_messages FROM rust_state WHERE id = 1",
                    None,
                )?
                .one()?;
            return Response::from_json(&json!({
                "count": row.count,
                "alarms": row.alarms,
                "wsMessages": row.ws_messages,
                "revision": revision,
            }));
        }

        if path.ends_with("/alarm") {
            let delay_ms = url
                .query_pairs()
                .find(|(k, _)| k == "delay_ms")
                .and_then(|(_, v)| v.parse::<u64>().ok())
                .unwrap_or(150);
            self.state
                .storage()
                .set_alarm(Duration::from_millis(delay_ms))
                .await?;
            return Response::from_json(&json!({
                "scheduled": true,
                "delayMs": delay_ms,
                "revision": revision,
            }));
        }

        if path.ends_with("/state") {
            let row: SqlStateRow = self
                .state
                .storage()
                .sql()
                .exec(
                    "SELECT count, alarms, ws_messages FROM rust_state WHERE id = 1",
                    None,
                )?
                .one()?;
            return Response::from_json(&json!({
                "count": row.count,
                "alarms": row.alarms,
                "wsMessages": row.ws_messages,
                "revision": revision,
            }));
        }

        Response::error("unknown durable object route", 404)
    }
}

async fn handle_axum(req_path: &str, revision: String) -> Result<Response> {
    let mut app = axum::Router::new().route(
        "/axum/items/{id}",
        axum_get(move |AxumPath(id): AxumPath<String>| {
            let rev = revision.clone();
            async move { format!("{{\"router\":\"axum\",\"id\":\"{id}\",\"revision\":\"{rev}\"}}") }
        }),
    );
    let http_req = http::Request::builder()
        .method("GET")
        .uri(req_path)
        .body(axum::body::Body::empty())
        .map_err(|e| Error::RustError(e.to_string()))?;
    let http_res = app.call(http_req).await.expect("axum router is infallible");
    let status = http_res.status().as_u16();
    let collected = http_res
        .into_body()
        .collect()
        .await
        .map_err(|e| Error::RustError(e.to_string()))?
        .to_bytes();
    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    Ok(Response::from_bytes(collected.to_vec())?
        .with_status(status)
        .with_headers(headers))
}

#[event(queue)]
pub async fn queue(
    message_batch: MessageBatch<QueuePayload>,
    env: Env,
    _ctx: Context,
) -> Result<()> {
    let kv = env.kv("KV")?;
    for message in message_batch.messages()? {
        let body = message.body();
        let encoded = serde_json::to_string(&json!({
            "id": body.id,
            "source": body.source,
            "value": body.value,
            "consumer": "rust",
        }))
        .map_err(|e| Error::RustError(e.to_string()))?;
        kv.put(&format!("queue:{}", body.id), encoded)?
            .execute()
            .await?;
    }
    message_batch.ack_all();
    Ok(())
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let revision = env
        .var("REVISION")
        .map(|v| v.to_string())
        .unwrap_or_else(|_| "v1".to_string());
    let path = req.path();
    if path.starts_with("/axum/") {
        return handle_axum(&path, revision).await;
    }

    let router = Router::new();
    router
        .get_async("/health", |_req, ctx| async move {
            let revision = ctx
                .var("REVISION")
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "v1".to_string());
            Response::from_json(&json!({
                "ok": true,
                "language": "rust",
                "revision": revision,
            }))
        })
        .get_async("/stream", |_req, _ctx| async move {
            let chunks = vec![
                Ok::<Vec<u8>, Error>(b"rust-chunk-1|".to_vec()),
                Ok(b"rust-chunk-2|".to_vec()),
                Ok("µ☁".as_bytes().to_vec()),
            ];
            let stream = futures_util::stream::iter(chunks);
            Response::from_stream(stream)
        })
        .get_async("/ws", |_req, _ctx| async move {
            let pair = WebSocketPair::new()?;
            let server = pair.server;
            server.accept()?;
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(mut events) = server.events() {
                    while let Some(Ok(event)) = events.next().await {
                        match event {
                            WebsocketEvent::Message(msg) => {
                                if let Some(text) = msg.text() {
                                    let _ = server.send_with_str(format!("rust-ws:{text}"));
                                    if text == "bye" {
                                        let _ = server.close(Some(1000), Some("bye"));
                                        break;
                                    }
                                }
                            }
                            WebsocketEvent::Close(_) => break,
                        }
                    }
                }
            });
            Response::from_websocket(pair.client)
        })
        .get_async("/kv", |_req, ctx| async move {
            let kv = ctx.kv("KV")?;
            let revision = ctx
                .var("REVISION")
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "v1".to_string());
            let key = format!("rust:{revision}");
            kv.put(&key, format!("kv-val:{revision}"))?
                .execute()
                .await?;
            let got = kv.get(&key).text().await?;
            Response::from_json(&json!({
                "key": key,
                "value": got,
            }))
        })
        .get_async("/d1", |_req, ctx| async move {
            let db = ctx.d1("DB")?;
            db.prepare(
                "CREATE TABLE IF NOT EXISTS rust_d1 (id TEXT PRIMARY KEY, note TEXT, payload BLOB NOT NULL, count INTEGER NOT NULL)",
            )
            .run()
            .await?;
            let blob = [0xdeu8, 0xad, 0xbe, 0xef];
            db.prepare(
                "INSERT OR REPLACE INTO rust_d1 (id, note, payload, count) VALUES (?1, ?2, ?3, ?4)",
            )
            .bind_refs(&[
                D1Type::Text("row-null"),
                D1Type::Null,
                D1Type::Blob(&blob),
                D1Type::Integer(7),
            ])?
            .run()
            .await?;
            let row = db
                .prepare("SELECT id, note, payload, count FROM rust_d1 WHERE id = ?1")
                .bind_refs(&[D1Type::Text("row-null")])?
                .first::<D1ItemRow>(None)
                .await?
                .ok_or_else(|| Error::RustError("missing d1 row".into()))?;
            Response::from_json(&json!({
                "id": row.id,
                "noteIsNull": row.note.is_none(),
                "payloadHex": row.payload.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "count": row.count,
            }))
        })
        .get_async("/r2", |_req, ctx| async move {
            let bucket = ctx.bucket("BUCKET")?;
            let payload = b"rust-r2-fixed-length-stream-payload".to_vec();
            let fixed = FixedLengthStream::wrap(
                futures_util::stream::iter([Ok(payload.clone())]),
                payload.len() as u64,
            );
            bucket
                .put("rust/stream.txt", fixed)
                .execute()
                .await?;
            let obj = bucket
                .get("rust/stream.txt")
                .execute()
                .await?
                .ok_or_else(|| Error::RustError("missing r2 object".into()))?;
            let size = obj.size();
            let text = obj
                .body()
                .ok_or_else(|| Error::RustError("missing r2 body".into()))?
                .text()
                .await?;
            Response::from_json(&json!({
                "size": size,
                "text": text,
            }))
        })
        .post_async("/queue-send", |mut req, ctx| async move {
            let payload: QueuePayload = req.json().await?;
            let queue = ctx.env.queue("JOBS")?;
            queue.send(&payload).await?;
            Response::from_json(&json!({
                "sent": true,
                "id": payload.id,
            }))
        })
        .get_async("/queue-read/:id", |_req, ctx| async move {
            let id = ctx.param("id").cloned().unwrap_or_default();
            let kv = ctx.kv("KV")?;
            let value = kv.get(&format!("queue:{id}")).text().await?;
            Response::from_json(&json!({
                "id": id,
                "value": value,
            }))
        })
        .get_async("/do/:name/:action", |req, ctx| async move {
            let name = ctx.param("name").cloned().unwrap_or_else(|| "default".into());
            let action = ctx.param("action").cloned().unwrap_or_else(|| "state".into());
            let ns = ctx.durable_object("OBJECTS")?;
            let stub = ns.id_from_name(&name)?.get_stub()?;
            if action == "ws" {
                return stub.fetch_with_request(req).await;
            }
            let query = req
                .url()?
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            match stub
                .fetch_with_str(&format!("https://rust-do.invalid/{action}{query}"))
                .await
            {
                Ok(res) => Ok(res),
                Err(err) => Response::error(format!("do-stub-err: {err}"), 500),
            }
        })
        .get_async("/service-peer", |_req, ctx| async move {
            let peer = ctx.service("JS_PEER")?;
            let mut http_res = peer.fetch("https://js-peer.invalid/ping?from=rust", None).await?;
            let http_text = http_res.text().await?;

            // Invoke JS RPC method `rpcAdd(19, 23)` directly on the Service binding Fetcher.
            // Stock workerd Fetcher RPC properties are JSG_CALLABLE (`typeof === "function"`)
            // rather than `instanceof Function`, so invoke via `Reflect.apply`.
            let raw_fetcher: JsValue = peer.into();
            let rpc_fn = js_sys::Reflect::get(&raw_fetcher, &JsValue::from_str("rpcAdd"))?;
            if !rpc_fn.is_function() {
                return Err(Error::RustError("rpcAdd method missing on JS_PEER".into()));
            }
            let args = js_sys::Array::of2(&JsValue::from_f64(19.0), &JsValue::from_f64(23.0));
            let promise = js_sys::Reflect::apply(
                rpc_fn.unchecked_ref::<js_sys::Function>(),
                &raw_fetcher,
                &args,
            )?;
            let rpc_result: JsValue =
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(promise)).await?;
            let sum = rpc_result.as_f64().unwrap_or(-1.0);

            Response::from_json(&json!({
                "httpPeer": http_text,
                "rpcSum": sum as i64,
            }))
        })
        .get_async("/call-python", |_req, ctx| async move {
            let py = ctx.service("PY_PEER")?;
            let mut res = py.fetch("https://py-peer.invalid/", None).await?;
            let body = res.text().await?;
            Response::from_json(&json!({
                "status": res.status_code(),
                "body": body,
            }))
        })
        .get_async("/call-wasm", |_req, ctx| async move {
            let wasm = ctx.service("WASM_PEER")?;
            let raw: JsValue = wasm.into();
            let rpc_fn = js_sys::Reflect::get(&raw, &JsValue::from_str("wasmCompute"))?;
            if !rpc_fn.is_function() {
                return Err(Error::RustError("wasmCompute missing on WASM_PEER".into()));
            }
            let args = js_sys::Array::of3(
                &JsValue::from_f64(10.0),
                &JsValue::from_f64(11.0),
                &JsValue::from_f64(2.0),
            );
            let promise = js_sys::Reflect::apply(
                rpc_fn.unchecked_ref::<js_sys::Function>(),
                &raw,
                &args,
            )?;
            let value: JsValue =
                wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(promise)).await?;
            let json_str = js_sys::JSON::stringify(&value)?
                .as_string()
                .unwrap_or_else(|| "null".into());
            let headers = Headers::new();
            headers.set("content-type", "application/json")?;
            Ok(Response::ok(json_str)?.with_headers(headers))
        })
        .get("/panic", |_req, _ctx| {
            console_error!("rust-worker-before-panic");
            panic!("rust-worker-intentional-panic");
        })
        .get("/trap", |_req, _ctx| {
            console_error!("rust-worker-before-trap");
            core::arch::wasm32::unreachable();
        })
        .get("/error", |_req, _ctx| {
            console_error!("rust-worker-returned-error-log");
            Err(Error::RustError("rust-worker-returned-error".into()))
        })
        .run(req, env)
        .await
}
