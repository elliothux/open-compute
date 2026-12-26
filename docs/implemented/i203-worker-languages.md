# I203 Python、Rust 与 Worker 部署限制

状态：**已完成（2026-12-26，`952c3cf`）**。[#128](https://github.com/elliothux/open-compute/issues/128) 与 [#218](https://github.com/elliothux/open-compute/issues/218) 已交付并在 `dev` 验证。平台现对齐 Cloudflare 官方 64 MiB 未压缩模块上限，交付流式 O(1)-FD 上传与持久读取分离、同实例跨脚本 Durable Object/Workflow 绑定、经典 DO 类运行时兼容、`workers-rs` 0.10.0 / 原始 `.wasm` / Python #128 应用能力与跨语言互通，并如实记录 Dynamic Python 1 秒冷启动限制。

## 目标与关键决策

- **对齐官方 64 MiB 未压缩限制**：[`workers.max_total_module_bytes`](../../crates/core/src/config/product_limits.rs)（默认 `67,108,864` 字节，仅允许下调 `1..=67,108,864`）取代已删除的 `workers.max_bundle_bytes`；预检遇到旧键直接失败关闭并给出迁移提示。能力 API 同时暴露 `workers.official_max_total_module_bytes` 与有效 `workers.max_total_module_bytes`。
- **流式 O(1)-FD 上传与持久读取分离**：上传前执行并发与暂存字节预准入，所有模块流式写入单一共享暂存 blob，避免大包或多模块（最多 4,096 模块）耗尽内存或 FD。已持久化版本的装载、重启、回滚、下载与克隆始终按 `BundleLimits::DEFAULT` 读取，不受调低后的准入上限影响。
- **同实例跨脚本 DO / Workflow 与删除保护**：允许引用同实例活跃所有者 Worker 的 DO 命名空间与 Workflow 定义，按所有者活跃部署分派，阻止非强制删除仍被跨脚本引用的生产者或退役其 DO 类。
- **零生产工具链依赖**：Rust/Python 工程识别与缺失工具提示仅用于开发侧 `cf` 预检，不改变 `ocd` 离线启动合同；经典非 `DurableObject` 子类（含 `workers-rs` DO）在运行时包装层补齐官方兼容。
- **Dynamic Python 保持 fail closed**：不放宽官方 1 秒启动 CPU 上限，亦不在 I203 提前合入 R8.2 原型快照接线；直接冷加载失败与 R8.2 快照验证结论一并记录。

## 最终结果

### 1. 64 MiB 限制、O(1)-FD 流式上传与持久读取分离

- **配置与产物上界**：[`WorkersConfig`](../../crates/core/src/config/product_limits.rs) 与 [`default-config.toml`](../../share/default-config.toml) 设为 `workers.max_total_module_bytes = 67108864`，[`config.rs`](../../crates/core/src/config.rs) 拒绝旧 `workers.max_bundle_bytes`。[`BundleLimits`](../../crates/workers/src/bundle.rs) 默认原始模块上限 64 MiB，按溢出检查推导产物上界 `68,157,452` 字节（64 MiB + 1 MiB manifest + 12 字节头部）；`ModuleType::SourceMap` 按 `application/source-map` 校验 UTF-8 JSON 后保留下载，不参与运行时加载。
- **并发预算与单文件暂存**：[`http.rs`](../../crates/service/src/http.rs) 仅对 `PUT .../scripts/{script}` 与 `POST .../scripts/{script}/versions` 放宽请求体至 `multipart::MAX_BODY_BYTES`。[`multipart.rs`](../../crates/service/src/workers_http/v4/multipart.rs) 引入 `UploadAdmission`（4 并发、256 MiB 暂存预算、120 秒超时、429 `AdmissionBusy`、RAII `UploadLease` 回收）与单一共享暂存 blob（`(offset, size)` → `StagedBundle::build_from_staged_blob`），使 4,096 模块（含 3,779 模块 Django 6.1）维持 O(1) FD，`ENOSPC` 映射为 `StoragePressure`，私有 `0700` 暂存目录在异常时自动清理。
- **冷加载内存与读取分离**：[`runtime_source.rs`](../../crates/workers/src/runtime_source.rs) 流式编码 base64，[`module-values.ts`](../../packages/runtime/src/loader/module-values.ts) 使用 `Uint8Array.fromBase64` 与 48 KiB 分块 `atob` 回退，[`shared.ts`](../../packages/runtime/src/loader/shared.ts) 跳过超大快照的 V8 热驻留。[`resolution.rs`](../../crates/workers/src/runtime_source/resolution.rs)、[`download.rs`](../../crates/service/src/workers_http/v4/download.rs)、[`versions.rs`](../../crates/service/src/workers_http/v4/handlers/versions.rs) 与 [`cloning.rs`](../../crates/service/src/workers_http/v4/cloning.rs) 均按持久读取上界校验。

### 2. 跨脚本 Durable Object 与 Workflow 绑定

- **解析与投影**：[`upload.rs`](../../crates/service/src/workers_http/v4/domain/upload.rs)、[`projection.rs`](../../crates/service/src/workers_http/v4/projection.rs) 与 [`bindings.rs`](../../crates/workers/src/pipeline/bindings.rs) 接受同实例跨脚本 `durable_object_namespace` 与 `workflow` 绑定（含显式或推导 `class_name`），`public_bindings` 仅对跨脚本绑定投影 `script_name`；拒绝跨实例引用及同脚本劫持他属 Workflow 定义（`WorkflowNameConflict`）。
- **所有者分派与保护**：[`namespaces.rs`](../../crates/storage/src/durable_objects/namespaces.rs) 拆分调用方鉴权与所有者活跃版本解析，保留同脚本 `DoVersionStale` 并确保跨脚本调用始终命中所有者活跃代码。[`deployments.rs`](../../crates/storage/src/worker_repository/deployments.rs)、[`durable_object_migrations.rs`](../../crates/storage/src/durable_object_migrations.rs) 与 [`workflows/bindings.rs`](../../crates/storage/src/workflows/bindings.rs) 阻止非强制删除被跨脚本引用的生产者（`ResourceReferenced` / `WorkflowReferenced`）及退役其 DO 类；`force=true` 后后续调用失败关闭且同名重建隔离。

### 3. 开发侧识别、经典 DO 兼容与 Rust / Wasm / 跨语言矩阵

- **开发侧预检**：[`cf_project.rs`](../../crates/service/src/cf_project.rs) 只读识别 `Cargo.toml`/`Cargo.lock` 与 `pyproject.toml`/`uv.lock`，对 Cargo workspace、Rust+Python 共存及多子目录入口要求显式指定（`--project <dir>` 或 `cloudflare.config.ts`），并离线提示缺失工具（`wasm32-unknown-unknown`、`worker-build`、`uv`、`pywrangler`）。
- **经典 DO 类修复**：[`durable-object.ts`](../../packages/runtime/src/loader/wrappers/durable-object.ts) 将未继承 `DurableObject` 的经典 DO 类（含 `workers-rs` `wasm-bindgen` DO）包装为 `DurableObject` 子类，补齐 `workerd` JSRPC 宿主方法并按需转发 `webSocketMessage` / `webSocketClose` / `webSocketError` / `connect`。
- **Rust / `.wasm` 与四语言矩阵**：[`rust-worker`](../../test/applications/rust-worker/README.md)（`worker 0.10.0`、`worker-build 0.10.0`、`wasm-bindgen-cli 0.2.131`、`axum 0.8`）覆盖路由、流、WebSocket、KV/D1（NULL/BLOB）/R2（`FixedLengthStream`）、Queues 收发、SQLite DO（`alarm()` + 休眠 WebSocket）、Service HTTP/RPC 及 `/error`/`/panic`/`/trap` Live Tail 观测与恢复；[`wasm-worker`](../../test/applications/wasm-worker/README.md)（`#![no_std]` `--max-memory=2097152`）以 `application/wasm` `WebAssembly.Module` 覆盖导入导出、线性内存、`memory.grow` 上界、KV/D1/R2、RPC 与 trap 恢复。矩阵另覆盖 `JS ↔ Python ↔ Rust/Wasm` 跨语言调用、`JS → Queue → Rust`、共享 KV/D1/R2 与重启/回滚。

### 4. Python #128 应用库、数据库 TLS 与 Cron

- [`python-i203-apps`](../../test/applications/python-i203-apps/README.md) 使用 Python 3.14 及未修改 `workers-runtime-sdk==1.9.7`、`httpx==0.28.1`、`Django==6.1.1` 在真实 `ocd` 验证：
  - **AI / MCP**：受控回环服务下 OpenAI 兼容 JSON/SSE 流、取消清理、子请求上限，以及 Streamable HTTP MCP `initialize`/`tools/list`/`tools/call` SSE、取消与 `DELETE` 会话清理（零付费凭据）。
  - **PG / MySQL + TLS**：经 `cloudflare:sockets` `startTls()` / `secureTransport="on"` 对接真实 PostgreSQL v3.0 / MySQL v10 回环服务，验证参数化查询、事务提交/回滚、错误主机名与自签证书拒绝、连接拒绝/超时/取消与零连接泄漏。
  - **Django 6.1.1、Cron 与隔离**：`django-cf` 风格视图覆盖 D1、跨脚本 Python SQLite DO 与 R2 并跨 `ocd` 重启；真实 Cron `scheduled()` 写 KV/D1 并在重启后恢复；邻居隔离与递归 Service 委托深度上限通过。

## 验证结果

`952c3cf` 在合并工作树通过：`./test/check-source-policy.sh`、`./test/check-boundaries.sh`、`cargo fmt --all --check`、Prettier、`@open-compute/runtime` `typecheck`/`test`（497/497）、`bun run check:generated`、四 crate 严格生产/测试 Clippy（0 警告）、单元测试（`core` 61、`workers` 21、`storage` 12、`service` 68 含 4,096 模块常驻 FD 测试），以及四组真实 `ocd` 集成测试 `i203_limits`（2/2）、`i203_cross_script`（1/1）、`i203_rust_wasm`（1/1）、`i203_python_apps`（2/2）。

## 已接受的限制

- **Dynamic Python 冷启动（与 R8.2 共识）**：未准备快照的 Dynamic Python 直接冷加载仍超出官方 1 秒启动 CPU 上限（`Worker exceeded CPU time limit.`，I203 约 1,070 ms，[R8.2](../r8-2-hybrid-runtime-prototype.md#5-隔离原型验收实测六项全通过) 1,889 ms），保持 fail closed 且未资格化（[`OC-WKR-LIMIT-001`](../references/p1-deviations.md)、[#126](https://github.com/elliothux/open-compute/issues/126)）；R8.2 已证实专用快照 prepare/restore 可通过（31,473,456 B 快照、523 ms 恢复），留待生产快照接线跟进。
- **Python TLS 路径**：Pyodide 3.14 标准库 `ssl.wrap_bio` 抛出 `NotImplementedError`，`outbound-network` 与 Cloudflare 一致启用 `trustBrowserCas = true`；Python 出站 TCP TLS 须走 `cloudflare:sockets` `startTls()` / `secureTransport="on"`。
- **其余边界**：跨脚本 DO/Workflow 仅限同一实例；静态单文件 25 MiB、isolate 128 MiB 与 1 秒启动 CPU 保持独立约束；Rust 夹具构建在 `.temp/` 暂存以维持仓库单根锁文件策略。
