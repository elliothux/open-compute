# I202 官方构建工具链与双语文档

**§1（[#213](https://github.com/elliothux/open-compute/issues/213)）已在 `dev` 交付（`0869175`）；§2–§3（[#211](https://github.com/elliothux/open-compute/issues/211)、[#212](https://github.com/elliothux/open-compute/issues/212)）留待 Phase 3 实施。** [#211](https://github.com/elliothux/open-compute/issues/211) 和 [#212](https://github.com/elliothux/open-compute/issues/212) 共用一套经过实际构建与部署验证的官方工具，随工具链切换同步更新当前文档。生产路径只支持选定的新接口。

## 1. 先纠正当前使用说明

- [x] 在中英文 README、安装页和运维页的命令前写明 [v0.4.1 升级条件](releases/0.4.1.md)。分别解释 DO 百分比旧键、保留 Worker 版本和同版本快照恢复。列出预检拒绝后的保留与恢复步骤，链接 [R5](r5-upgrade-reliability.md)。新流程上线前只描述已交付的操作。
- [x] Quickstart 先指向有实际构建脚本的项目。区分 daemon 在线、入口就绪和经认证的实例 `/health/status`。故障手册对齐 `DISK_SOFT_LIMIT`、`DISK_HARD_LIMIT`。无登记实例时注明 capabilities 所需的显式配置。
- [x] 从[网站源码](../apps/website/src/content/docs/)逐段提取完整的 `cloudflare.config.ts`，按语言和文件定位。用锁定加载器在临时目录验证，不执行普通示例片段。现有 40 段中两种语言各有 13 段缺 `worker.compatibilityDate`。AI Search 改用 `worker.env` 下的 `bindings.aiSearchNamespace` 和 `bindings.aiSearch`，Cache 改用 `crossVersionCache`。协议字段保留各自拼写。
- [x] 将示例解析加入网站检查，缺必填项、未知字段、同页某一语言漏测均要报错。核对 D1、DO、Limits、兼容标志与 Python Build Output v1 路径。站内链接通过不能代替实际加载。
- [x] 按[生成 API](../openapi/open-compute-sdk.json)核对 SDK README、Containers、Browser Run、Cache、DO、Dynamic Worker 限制和每个成员的支持状态。区分 SDK 操作、运行时能力、Broker 依赖及已验证平台。分别说明 Gateway 和外部反向代理的适用地址。
- [x] 校准首页、两份 README、发布索引、`llms.txt` 和安装目标。发布接口不可用时链接正式 Releases，移除过期版本兜底。保留历史发布正文与捕获，内存问题引用 [#201 的关闭结论](https://github.com/elliothux/open-compute/issues/201)，只写已测时长。

## 2. 选定同一组构建输入

下表是 2026-12-25 核对的候选。实施时重新检查官方 stable 及其依赖范围，锁定精确版本与完整性摘要。更新候选后重新运行受影响检查。

| 输入                                                                                                                                   | 仓库基线                   | 候选与约束                                                                                                            |
| -------------------------------------------------------------------------------------------------------------------------------------- | -------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| [cf](https://github.com/cloudflare/cf/releases/tag/cf@1.4.0)                                                                           | 1.0.0-rc.7                 | 1.4.0，Node ≥22.19.0。同步 launcher、共享 CI、示例、发布演练和网站构建环境                                            |
| [Vite 插件](https://registry.npmjs.org/@cloudflare/vite-plugin/2.2.3) 与 [config](https://registry.npmjs.org/@cloudflare/config/1.3.1) | 2.0.0-rc.8、1.0.0-rc.5     | 2.2.3、1.3.1。核对 cf 和插件实际解析到的 config、Miniflare、Build Output 依赖。Vite 8.3.0 → 8.4.6 单独验证            |
| [API schema](https://github.com/cloudflare/api-schemas/commit/194ec6f335455631b89ae8d33a1ceb991831076b) 与管理 SDK                     | 6ec8f104、cloudflare 7.5.0 | 使用链接中的完整提交，SDK 保持 7.5.0。按[上游刷新流程](references/cloudflare-upstream-refresh.md)复核已选操作         |
| [workers-py](https://pypi.org/project/workers-py/1.17.10/)                                                                             | 用户安装，主样例 uv 0.12.3 | Python 3.14、workers-py 1.17.10、uv 0.13.9。该工具要求 uv ≥0.13.4 且 <0.13.10。官方构建调用的 Wrangler 候选为 4.177.0 |
| [workers-runtime-sdk](https://github.com/cloudflare/workers-py/releases/tag/workers-runtime-sdk-v1.9.7)                                | 1.9.2                      | 1.9.7。单独重建 Python 依赖和捕获，验证 1.9.6 的 WSGI 修复和 1.9.7 的 FormData 修复                                   |

## 3. 一次切换 cf 与 Python 构建

1. **入口。** [项目识别](../crates/service/src/cf_project.rs)和[启动器](../crates/service/src/cf_launcher.rs)只接受当前 cf 项目。旧配置给出指向准确文件的 `cf migrate --wrangler-config ./wrangler.jsonc --dry-run` 提示。预检不写文件、不注入凭据。移除 RC 特判和旧 minor 判断，比较项目实际 CLI 与通过验证的版本并报告差异。
2. **构建。** 在干净目录验证[官方 Python 路径](https://developers.cloudflare.com/workers/languages/python/)。若官方工具可完整生成所需输出就删除[临时脚本](../scripts/build-python.ts)。否则只保留调用官方 PyWrangler 所需的最小构建步骤，按[现行接口](https://github.com/cloudflare/workers-sdk/blob/d92e7ce427afbca4ec01240e6a983e4c78a615a6/packages/config/src/config-loader.ts)读取 `loaded.config`，删除 `loaded.result`。项目级构建没有部署凭据，生产启动不需要工具链。
3. **上传。** 保持唯一的 cf 预构建部署入口。验证 sync、mode、preview、数据文件、静态资源、临时配置冲突和失败清理。让[捕获工具](../test/conformance/applications/prepare-python-main.ts)校验真实 CLI 身份并重新捕获 multipart、MIME、`python_modules/`、SDK JS 与入口文件。不得给 RC 录制改标签。单列开发热更新的实际可用范围。
4. **生成。** 更新[工作区](../package.json)、bun.lock、上游锁、runtime 锁中的共享工具元数据、[基线](../test/conformance/baseline.json)、能力声明和 API/SDK 生成物。复核 cf 省略默认值、AI Search namespace 和版本操作，单独核对 Vinext 固定依赖。工具更新不连带更换正式 workerd、Pyodide 或类型版本。
5. **部署验证。** 干净安装后检查构建和捕获套件，通过真实 ocd 验证账号选择、版本创建、触发器、资源操作、回滚。覆盖 `workers`、`cf-cli`、`cloudflare-sdk`、受影响的 Browser 与 Containers，以及网站构建和预览。

## 4. 关闭条件

- **#213（已在 `0869175` 交付）** 两种语言的完整示例均可解析，网站构建、链接、锚点和生成声明核对通过。用相应发行版复核安装、健康和升级说明。
- **#211** 新版本锁、生成物、实际 CLI 请求和使用说明一致。cf 切换必须同时通过 #212 的构建与上传部分，避免只升级 JavaScript 路径。
- **#212** 按[七个 Python 目标](references/testing.md)验证真实预构建部署、准备产物、冷请求、绑定、重启和回滚。覆盖 Flask 并发上下文、断开回收、FormData、原生 wheel，分别记录构建来源和嵌入 Pyodide。当前限制下重测 Dynamic Python 冷启动，后续语言能力归 [I203](i203-worker-languages.md)。
