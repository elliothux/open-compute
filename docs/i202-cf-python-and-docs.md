# I202 官方构建工具链与双语文档

**§1（[#213](https://github.com/elliothux/open-compute/issues/213)）已在 `dev` 交付（`0869175`）；§2–§4（[#211](https://github.com/elliothux/open-compute/issues/211)、[#212](https://github.com/elliothux/open-compute/issues/212)）已在 Phase 3 完成实施与验证。** [#211](https://github.com/elliothux/open-compute/issues/211) 和 [#212](https://github.com/elliothux/open-compute/issues/212) 共用一套经过实际构建与部署验证的官方工具，随工具链切换同步更新当前文档。生产路径只支持选定的新接口。

## 1. 先纠正当前使用说明

- [x] 在中英文 README、安装页和运维页的命令前写明 [v0.4.1 升级条件](releases/0.4.1.md)。分别解释 DO 百分比旧键、保留 Worker 版本和同版本快照恢复。列出预检拒绝后的保留与恢复步骤，链接 [R5](r5-upgrade-reliability.md)。新流程上线前只描述已交付的操作。
- [x] Quickstart 先指向有实际构建脚本的项目。区分 daemon 在线、入口就绪和经认证的实例 `/health/status`。故障手册对齐 `DISK_SOFT_LIMIT`、`DISK_HARD_LIMIT`。无登记实例时注明 capabilities 所需的显式配置。
- [x] 从[网站源码](../apps/website/src/content/docs/)逐段提取完整的 `cloudflare.config.ts`，按语言和文件定位。用锁定加载器在临时目录验证，不执行普通示例片段。现有 40 段中两种语言各有 13 段缺 `worker.compatibilityDate`。AI Search 改用 `worker.env` 下的 `bindings.aiSearchNamespace` 和 `bindings.aiSearch`，Cache 改用 `crossVersionCache`。协议字段保留各自拼写。
- [x] 将示例解析加入网站检查，缺必填项、未知字段、同页某一语言漏测均要报错。核对 D1、DO、Limits、兼容标志与 Python Build Output v1 路径。站内链接通过不能代替实际加载。
- [x] 按[生成 API](../openapi/open-compute-sdk.json)核对 SDK README、Containers、Browser Run、Cache、DO、Dynamic Worker 限制和每个成员的支持状态。区分 SDK 操作、运行时能力、Broker 依赖及已验证平台。分别说明 Gateway 和外部反向代理的适用地址。
- [x] 校准首页、两份 README、发布索引、`llms.txt` 和安装目标。发布接口不可用时链接正式 Releases，移除过期版本兜底。保留历史发布正文与捕获，内存问题引用 [#201 的关闭结论](https://github.com/elliothux/open-compute/issues/201)，只写已测时长。

## 2. 选定同一组构建输入

下表在 2026-12-26 实施时重新核对官方 stable 与依赖范围，并完成精确版本、完整性摘要和实际构建/部署验证：

| 输入                                                                                                                                   | 仓库基线                   | 实测结果与锁定版本                                                                                                                                                                                                                                                                       |
| -------------------------------------------------------------------------------------------------------------------------------------- | -------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [cf](https://github.com/cloudflare/cf/releases/tag/cf@1.4.0)                                                                           | 1.0.0-rc.7                 | **已切换 `1.4.0`**（Node ≥22.19.0）。同步 launcher、项目预检、示例、测试、生成物与网站构建环境；`cf@1.4.0` 以 `--<flag>:file` 取代 `--body @file`                                                                                                                                        |
| [Vite 插件](https://registry.npmjs.org/@cloudflare/vite-plugin/2.2.3) 与 [config](https://registry.npmjs.org/@cloudflare/config/1.3.1) | 2.0.0-rc.8、1.0.0-rc.5     | **已切换 `2.2.3`、`1.3.1`**。`cf@1.4.0` 与插件统一解析 `@cloudflare/config@1.3.1`、`miniflare@5.20261217.1`、`@cloudflare/build-output-utils@1.0.5`；**Vite 单独验证并升级至 `8.4.6`**                                                                                                   |
| [API schema](https://github.com/cloudflare/api-schemas/commit/194ec6f335455631b89ae8d33a1ceb991831076b) 与管理 SDK                     | 6ec8f104、cloudflare 7.5.0 | 按[上游刷新流程](references/cloudflare-upstream-refresh.md)运行 `scanner.ts`：`194ec6f3` 改动 47 个已选操作及 19 个新 schema 而 `cloudflare@7.5.0` 仍为最新 stable，判定为 **`blocked`**；采用 `ready` 三方闭包 **`6ec8f104` + `cloudflare@7.5.0` + `cf@1.4.0`**                         |
| [workers-py](https://pypi.org/project/workers-py/1.17.10/)                                                                             | 用户安装，主样例 uv 0.12.3 | **已验证 `workers-py==1.17.10`、`uv==0.13.9`、Python 3.14（`cpython-3.14.10` + `pyodide-3.14.2-emscripten-wasm32-musl`）、`wrangler@4.177.0`**。`pywrangler` 仍需临时 `wrangler.jsonc` / `wrangler.config.ts`，保留最小官方桥接 `scripts/build-python.ts` 并切到 `loaded.config`         |
| [workers-runtime-sdk](https://github.com/cloudflare/workers-py/releases/tag/workers-runtime-sdk-v1.9.7)                                | 1.9.2                      | **已切换 `1.9.7`**（wheel SHA-256 `2bda7f2d640aef09cb7c3d2f3c07ad87e649340b313b80b08a06a85b2202bd1e`，21 个 runtime 模块）。全部 10 份 Python 捕获在干净目录重建并经真实 `cf@1.4.0` 重新捕获；验证 1.9.6 WSGI 修复与 1.9.7 FormData 修复；内嵌 Pyodide 保持 `314.0.6_2026-08-17_13` 不变 |

## 3. 一次切换 cf 与 Python 构建

1. **入口。** [项目识别](../crates/service/src/cf_project.rs)和[启动器](../crates/service/src/cf_launcher.rs)只接受当前 cf 项目。旧配置给出指向准确文件的 `cf migrate --wrangler-config ./wrangler.jsonc --dry-run` 提示。预检不写文件、不注入凭据。移除 RC 特判和旧 minor 判断，比较项目实际 CLI 与通过验证的版本并报告差异。
2. **构建。** 在干净目录验证[官方 Python 路径](https://developers.cloudflare.com/workers/languages/python/)。实测 `workers-py==1.17.10` 仍需通过 `pywrangler sync` + `wrangler build --experimental-new-config --experimental-cf-build-output` 生成 Build Output v1，因此保留调用官方 PyWrangler 所需的最小[构建桥接](../scripts/build-python.ts)，按[现行接口](https://github.com/cloudflare/workers-sdk/blob/d92e7ce427afbca4ec01240e6a983e4c78a615a6/packages/config/src/config-loader.ts)读取 `loaded.config`，删除 `loaded.result`（同步更新网站示例校验器）。项目级构建没有部署凭据，生产启动不需要工具链。
3. **上传。** 保持唯一的 cf 预构建部署入口。验证 sync、mode、preview、数据文件、静态资源、临时配置冲突和失败清理。[捕获工具](../test/conformance/applications/prepare-python-main.ts)校验 `node_modules/cf/package.json` 与真实 `cf --version` 身份（`1.4.0`），重新捕获全部 10 份 Python 捕获的 multipart、MIME、`python_modules/`、SDK JS 与入口文件，不给 RC 录制改标签。
4. **生成。** 更新[工作区](../package.json)、`bun.lock`、`openapi/upstream/cloudflare-openapi.lock.json`、`packages/runtime/workerd.lock.json` 中仅共享工具元数据（`workersSdk.{cfVersion,vitePluginVersion}`）、[基线](../test/conformance/baseline.json)、`test/conformance/applications/vinext.json` 根锁摘要、能力声明和 API/SDK 生成物。Vinext 固定依赖保持独立并通过 `vinext-application.test.mjs`。正式 workerd、Caddy、Pyodide（`314.0.6_2026-08-17_13`）与 `@cloudflare/workers-types`（`5.20261201.1`）版本均未更换。
5. **部署验证。** 干净安装并构建全工作区后，通过真实 `ocd` 与固定 `workerd` 验证 `workers`、`cf-cli`、`cf-resources`、`cloudflare-sdk`、全部 7 个 `python-*` 目标、Containers/Browser 受影响构建与协议测试，以及双语文档与网站构建。

## 4. 关闭条件

- **#213（已在 `0869175` 交付）** 两种语言的完整示例均可解析，网站构建、链接、锚点和生成声明核对通过。用相应发行版复核安装、健康和升级说明。
- **#211（已完成）** 新版本锁（`cf@1.4.0`、`@cloudflare/vite-plugin@2.2.3`、`@cloudflare/config@1.3.1`、`vite@8.4.6`）、生成物、实际 CLI 请求（含 `cf-cli`、`cf-resources`、`workers`、`cloudflare-sdk`、`p23-cf-wire`）与双语使用说明一致；同时通过 #212 的 Python 构建与上传路径。
- **#212（已完成）** 按[七个 Python 目标](references/testing.md)全部通过真实 `ocd` 预构建部署、准备产物、冷请求、绑定、重启和回滚验证（`python-main`、`python-frameworks`、`python-services`、`python-queues`、`python-durable-objects`、`python-workflows`、`python-runtime`）：覆盖 Flask `/stream`（`@stream_with_context`）4 路并发上下文隔离与原始 TCP 提前断开回收、`POST /formdata` 与 `FormData`/`File` 往返、FastAPI 原生 Emscripten wheel（`_pydantic_core.cpython-314-wasm32-emscripten.so`），以及 `python-runtime` 中当前 1 秒限制下的 Dynamic Python 冷启动基线复测；分别记录构建来源（`workers-py==1.17.10` / `uv==0.13.9` / `wrangler@4.177.0` / `workers-runtime-sdk==1.9.7`）与未变更的内嵌 Pyodide（`314.0.6_2026-08-17_13`）。后续语言能力归 [I203](i203-worker-languages.md)。
