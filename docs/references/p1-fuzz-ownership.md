# P1 authority parser fuzz ownership

P1 的长时 fuzz rehearsal 使用根 Cargo workspace 内由 `test/fuzz/` 独立拥有的 harness 与 corpus、
workspace Rust 1.100.1、固定 seed `6f70656e636f6d70` 和 64 KiB 单输入上限。它共享根依赖策略、
`Cargo.lock` 和构建缓存，不建立第二套 Cargo universe。运行命令是：

```bash
./test/fuzz-p1.sh --seconds 60
```

| authority target                     | deterministic owner                                                        |
| ------------------------------------ | -------------------------------------------------------------------------- |
| canonical bundle                     | `test/fuzz/src/main.rs` + `crates/workers` property tests                  |
| binding descriptor                   | `test/fuzz/src/main.rs` + `crates/workers` descriptor tests                |
| request metadata/header bridge       | `runtime_bridge_tests.rs`                                                  |
| resource/version/cursor ID codec     | `test/fuzz/src/main.rs` + typed-ID tests                                   |
| facade RPC frame/structured value    | `binding_backend_tests.rs`                                                 |
| KV cursor and metadata               | `kv/engine_tests.rs` + `kv_backend_tests.rs`                               |
| D1 SQL authorizer and result encoder | `d1/tests.rs` + `d1_protocol_tests.rs`                                     |
| R2/S3 object key builder             | `r2/tests.rs` + artifact-store tests                                       |
| snapshot manifest/path parser        | `test/fuzz/src/main.rs` + snapshot/restore tests                           |
| migration/release metadata parser    | `test/fuzz/src/main.rs` + migration tests                                  |
| scheduler/DO internal envelope       | `scheduler_tests.rs` + `runtime_bridge_tests.rs` + P0.8 stock-workerd Gate |

发现 panic、hang、OOM 或不变量失败时，先缩减输入，再把最小输入和确定性断言加入 owning crate 的普通
test；不得只把输入留在本机 corpus。
