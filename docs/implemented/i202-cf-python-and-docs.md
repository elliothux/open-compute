# I202 官方构建工具链与双语文档

状态：**已完成（2026-12-26，`0869175`、`6f4241a`）**。[#213](https://github.com/elliothux/open-compute/issues/213)、[#211](https://github.com/elliothux/open-compute/issues/211) 与 [#212](https://github.com/elliothux/open-compute/issues/212) 已全部交付并在 `dev` 验证。仓库现使用同一套经真实构建与部署验证的官方稳定工具链，双语文档、示例校验与 Python 捕获已同步收口。

## 目标与关键决策

- **先修正现行文档与示例校验（#213）**：在切换工具链前先校准 v0.4.1 升级、安装、运维与 SDK 文档，并把网站双语 `cloudflare.config.ts` 示例实际加载校验接入静态检查。
- **统一稳定版官方工具链（#211）**：`cf`、`@cloudflare/vite-plugin`、`@cloudflare/config` 与 `vite` 同步切换至稳定版；项目识别与启动器仅接受当前 `cf` 项目，移除 RC 与旧 minor 特判。
- **严格遵守 OpenAPI 三方闭包**：按[上游刷新流程](../references/cloudflare-upstream-refresh.md)运行 `scanner.ts`：`194ec6f335455631b89ae8d33a1ceb991831076b` 变更 47 个已选操作并新增 19 个尚未进入最新稳定版 `cloudflare@7.5.0` 的 schema，判定为 `blocked`；因此采用 `ready` 三方闭包 **`6ec8f104`（`6ec8f104045b1c32c5f2e58975fb32f274d403a6`）+ `cloudflare@7.5.0` + `cf@1.4.0`**。
- **官方 Python 构建与干净重建（#212）**：保留调用官方 `pywrangler` 所需的最小桥接，切换至 `loaded.config` 并移除旧 `loaded.result` 分支；所有 10 份 Python 捕获在干净目录重建并经真实 `cf@1.4.0` 重新捕获，不给 RC 录制改标签。正式 `workerd`、`caddy`、内嵌 Pyodide 与 `@cloudflare/workers-types` 版本保持不变。

## 锁定版本与闭包

| 输入                  | 最终锁定版本                                                                                                                       | 说明                                                                                                                                        |
| --------------------- | ---------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `cf`                  | `1.4.0`（Node ≥22.19.0）                                                                                                           | 取代 `1.0.0-rc.7`；`--<flag>:file` 替代 `--body @file`                                                                                      |
| Vite 与官方插件       | `@cloudflare/vite-plugin@2.2.3`、`@cloudflare/config@1.3.1`、`vite@8.4.6`                                                          | 与 `cf@1.4.0` 统一解析 `miniflare@5.20261217.1`、`@cloudflare/build-output-utils@1.0.5`、`@cloudflare/runtime-types@1.0.8`                  |
| OpenAPI 与管理 SDK    | `6ec8f104` + `cloudflare@7.5.0` + `cf@1.4.0`                                                                                       | `ready` 三方闭包；`194ec6f3` 因 `cloudflare@7.5.0` 缺少 19 个新 schema 判定为 `blocked`                                                     |
| Python 构建工具链     | `workers-py==1.17.10`、`uv==0.13.9`、`wrangler@4.177.0`、Python 3.14（`cpython-314.10` + `pyodide-3.14.2-emscripten-wasm32-musl`） | `pywrangler` 仍需临时 `wrangler.jsonc` / `wrangler.config.ts`，保留最小官方桥接                                                             |
| `workers-runtime-sdk` | `1.9.7`（wheel SHA-256 `2bda7f2d640aef09cb7c3d2f3c07ad87e649340b313b80b08a06a85b2202bd1e`，21 个 runtime 模块）                    | 验证 1.9.6 WSGI 流式上下文修复与 1.9.7 `FormData`/`File` 修复；内嵌 Pyodide（`314.0.6_2026-08-17_13`）与 `@cloudflare/workers-types` 未变更 |

## 最终结果

### #213 当前使用说明与示例校验（`0869175`）

- 补齐中英文 README、安装页与运维页的 [v0.4.1 升级条件](../releases/0.4.1.md)（含 DO 旧键、版本保留、快照恢复与 [R5](../r5-upgrade-reliability.md) 预检说明）、Quickstart 健康路径区分、`DISK_SOFT_LIMIT`/`DISK_HARD_LIMIT` 对齐、SDK README 支持状态与 [#201](https://github.com/elliothux/open-compute/issues/201) 已测结论。
- 将网站双语完整 `cloudflare.config.ts` 示例加载校验加入 [`check-config-examples.ts`](../../apps/website/scripts/check-config-examples.ts)，补全缺失的 `worker.compatibilityDate`，并校准 AI Search 与 Cache 配置字段。

### #211 官方工具链切换与生成物同步（`6f4241a`）

- [`cf_project.rs`](../../crates/service/src/cf_project.rs) 与 [`cf_launcher.rs`](../../crates/service/src/cf_launcher.rs) 仅接受 `cloudflare.config.ts`，对旧 Wrangler 配置给出指向准确文件的 `cf migrate --wrangler-config ./<file> --dry-run` 提示（不写文件、不注入凭据），移除 RC / `1.0.x` 特判并按 semver 比较版本差异，将 Node 最低版本检查提升至 `22.19.0`。
- 同步更新 `package.json`、`bun.lock`、[`cloudflare-openapi.lock.json`](../../openapi/upstream/cloudflare-openapi.lock.json)、[`workerd.lock.json`](../../packages/runtime/workerd.lock.json) 中仅共享工具元数据（`workersSdk.{cfVersion,vitePluginVersion}`）、[`baseline.json`](../../test/conformance/baseline.json)、[`vinext.json`](../../test/conformance/applications/vinext.json) 根锁摘要、OpenAPI/SDK/能力生成物与双语用户及参考文档（[兼容矩阵](../references/cloudflare-compatibility.md)）。

### #212 官方 Python 构建与 10 份捕获重建（`6f4241a`）

- [`build-python.ts`](../../scripts/build-python.ts) 与 [`check-config-examples.ts`](../../apps/website/scripts/check-config-examples.ts) 统一读取 `loaded.config` 并移除 `loaded.result`；[`prepare-python-main.ts`](../../test/conformance/applications/prepare-python-main.ts) 校验 `node_modules/cf/package.json` 与真实 `cf --version`（`1.4.0`）。
- 全部 10 份 Python 捕获在干净目录重建并重新捕获（含 FastAPI 原生 Emscripten wheel `_pydantic_core.cpython-314-wasm32-emscripten.so`）；[`workflow.rs`](../../crates/service/src/runtime_bridge/workflow.rs) 中 `probe_workflow` 有界超时从 10 秒调整为 30 秒，避免冷恢复 `workers-runtime-sdk@1.9.7`（21 模块）快照时误报 `WORKFLOW_RUNTIME_UNAVAILABLE`。

## 验证结果

- 工作区与静态检查：`bun run build`、`bun run check:frontend`（含 `check-docs.ts` 73 EN / 73 ZH 与 `check-config-examples.ts` 20 EN / 20 ZH）、`bun run check:generated`、`bun run test:js:ci`（576/576）、`vinext-application.test.mjs` / `p23-cf-wire.test.mjs` / `cf-config.test.mjs`（16/16）、`cargo fmt --all --check`、`./test/check-source-policy.sh`、`./test/check-boundaries.sh` 与 `open-compute-service` 严格 Clippy 全部通过。
- 真实 `ocd` 与固定 `workerd` Gate 12/12 目标通过（目标定义见[测试说明](../references/testing.md)）：`contract`、`workers`、`cf-cli`、`cf-resources`、`cloudflare-sdk` 以及全部 7 个 Python 目标（`python-main` 含 `POST /formdata` 与 `File` 往返、`python-frameworks` 含 Flask `@stream_with_context` 4 路并发隔离与原始 TCP 提前断开回收及 FastAPI 原生 wheel、`python-services`、`python-queues`、`python-durable-objects`、`python-workflows`、`python-runtime` 含当前 1 秒限制下 Dynamic Python 冷启动基线）。

## 已接受的限制与宿主说明

- **实时 `browser` Gate**：Phase 3 开发机上的 Playwright `chrome-headless-shell` 非固定 `HeadlessChrome/153.*`，未在该机执行实时 `browser` Gate；对应构建、`browser-actions`、`browser-preparation.test.mjs` 与 `worker-browser-binding.test.ts` 已通过。
- **实时 `containers` Gate**：Phase 3 开发机 `OPEN_COMPUTE_TEST_CONTAINERS_INPUT` 指向 `build-input.json` 且无 CI rootful Broker 宿主环境，未在该机执行实时 `containers` Gate；`containers-fixture`（24/24）、`container-surface-fixture` 与 `p23-cf-wire.test.mjs`（7/7）已通过。
- **上游边界与后续归属**：OpenAPI `194ec6f3` 留待后续新版稳定 `cloudflare` SDK 闭合；`pywrangler` 仍依赖 `scripts/build-python.ts` 生成临时配置。64 MiB 原始模块上限、Rust Workers、Python 应用库与跨语言绑定已由 [I203](i203-worker-languages.md) 交付归档。
