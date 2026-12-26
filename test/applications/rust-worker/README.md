# Rust `workers-rs` application fixture

Official `workers-rs` (`worker = "0.10.0"`, `worker-build = "0.10.0"`, `wasm-bindgen-cli = "0.2.131"`, `wasm32-unknown-unknown`) Worker application verifying Cloudflare Workers compatibility on `ocd`:

- HTTP routing (`worker::Router` + `axum 0.8`)
- Multi-chunk streaming response (`Response::from_stream`)
- WebSocket echo & close (`WebSocketPair`)
- KV, D1 (NULL & BLOB), and R2 (`FixedLengthStream`) bindings
- Queues producer (`env.queue("JOBS")`) and `#[event(queue)]` consumer
- SQLite Durable Object (`RustCounter`) with SQLite state, `alarm()`, and hibernatable WebSockets (`accept_web_socket` / `websocket_message`)
- Cross-language Service bindings & JS RPC (`JS_PEER`, `PY_PEER`, `WASM_PEER`)
- Error return (`/error`), Rust panic (`/panic`), and Wasm trap (`/trap`) observability via Live Tail and immediate post-fault recovery

Build locally (outputs go to `.temp/` during tests):

```sh
worker-build --release --no-opt -d ../../.temp/i203-rust-worker-build
```
