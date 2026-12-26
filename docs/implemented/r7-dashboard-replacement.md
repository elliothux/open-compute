# R7 整体替换内嵌 Dashboard

状态：**已完成（2026-12-26，`2749b34`）**。[#214](https://github.com/elliothux/open-compute/issues/214) 在单个变更中将 [`apps/dashboard/`](../../apps/dashboard/) 整体替换为新应用，并同批删除全部旧页面、路由、状态层、请求包装与构建依赖。发行物继续由 [`build.rs`](../../crates/service/build.rs) 嵌入唯一 `/operator/` 静态入口，构建产物较旧版缩减 39.8% 至 70 个文件、2.17 MiB，且不含 WASM、`localStorage` 或 sourcemap。

## 目标与关键决策

- **上游来源与本地边界**：以 Cloudflare Local Explorer UI（`cloudflare/workers-sdk` `@ f6b0459f`）的数据浏览模式与 FlareHub Web Console（`DejavuMoe/FlareHub` `@ fbd660c4`）的多实例外壳为设计参照，基于 `@base-ui/react@1.8.0`、Tailwind CSS v4、`@tabler/icons-react` 与 TanStack Router/Query 重新实现，将上游提交、许可证与差异集中在 [`upstream-provenance.md`](../../apps/dashboard/upstream-provenance.md)。
- **一次切换、零旧栈残留**：彻底删除 `@cloudflare/kumo`、`jotai`、`@wooorm/starry-night`、`vscode-oniguruma`、`hast-util-to-html`、旧 `_authenticated/` 路由树与冗余静态资源，不保留双入口或兼容开关。
- **单一会话与多实例隔离**：继续复用 [`operator_session.rs`](../../crates/service/src/operator_session.rs) 与 [`dashboard_auth.rs`](../../crates/service/src/dashboard_auth.rs) 的同源登录码交换、CSRF 校验与服务端注销。读取 `#login=<code>` 后立即通过 `history.replaceState` 清理地址，仅用 `sessionStorage` 恢复标签页会话；全量 TanStack Query 键以 `instanceId` 为前缀，切换实例时中止在途请求、清空缓存并断开 Live Tail。
- **能力作用域传输与 OpenAPI Explorer**：JSON 管理请求统一经 `@open-compute/sdk` 走 `/client/v4`，R2 原始二进制/分片传输与 Live Tail WebSocket 独立分流。构建期从 [`open-compute-sdk.json`](../../openapi/open-compute-sdk.json) 投影轻量 `virtual:openapi-catalog`，运行期按实例 `capabilities` 过滤可执行操作，自动脱敏敏感字段并要求写操作显式确认。

## 最终结果

### 1. 前端栈、构建管线与产物审计

- **栈与结构**：路由扁平化至 `apps/dashboard/src/routes/`（由 `__root.tsx` 统一鉴权并包裹 `AppShell`）；共用原语收敛至 `src/components/ui/*`（含纯 CSS/JS 代码高亮，移除 meta CSP 中的 `'wasm-unsafe-eval'`）；状态收敛至 `src/lib/*`（`operator-auth`、`query-keys`、`live-tail-store`、`r2-transfer` 与纯内存 `theme`/`i18n`/`toast`/`navigation` 存储）。同步更新 [`apps/dashboard/AGENTS.md`](../../apps/dashboard/AGENTS.md) 与 [`apps/dashboard/upstream-provenance.md`](../../apps/dashboard/upstream-provenance.md)。
- **分发与产物**：继续通过 `vite.config.ts`（`base: "/operator/"`、`sourcemap: false`）构建并由 [`embedded_dashboard.rs`](../../crates/service/src/embedded_dashboard.rs) 嵌入。实测 `apps/dashboard/dist/` 为 **70 文件、2.17 MiB（2,278,744 B）**（较基线 96 文件 / 3.61 MB 缩减 **39.8%**），**0 `.wasm`**、**0 `localStorage`**、**0 `.map` / `sourceMappingURL`**，保留 `<title>open-compute dashboard</title>`。

### 2. 全部 12 项冻结功能面与 OpenAPI Explorer

1. **登录、会话与多实例外壳（`login`、`__root`、`app-shell`）**：一次性登录码交换与 URL hash 清理、401 自动失效、`DELETE /operator/session` 注销、多实例切换与回环守护启停、`Cmd+K` 命令面板、EN/ZH 切换、主题切换与 390px 窄屏抽屉。
2. **概览与平台状态（`index`、`platform`）**：展示当前实例身份、健康状态、支持能力、限额与服务配置。
3. **Workers（`workers/*`）**：新建、上传、版本详情、全部 14 类绑定（经不可变版本创建、验证与部署保存）、路由、回滚、`binary_maximum_date` 约束，以及按 `public_origin > local_origin` 选择并保留非默认端口的 Visit 地址。
4. **KV（`kv/*`）**：命名空间 CRUD、重命名与绑定片段复制；前缀搜索与分页键值浏览、TTL/元数据编辑、上传/下载、批量读写删及 OCD 备份/恢复。
5. **D1（`d1/*`）**：数据库 CRUD 与重命名；表结构与行浏览、SQL/Raw 控制台、导出/导入轮询、迁移列表与应用、Time Travel（书签/检查点查看与原地恢复确认分离）及 OCD 备份/恢复。
6. **R2（`r2/*`）**：桶 CRUD、用量、服务端搜索与分页及空桶删除；前缀目录浏览、可直接刷新的对象详情页；文件与目录相对路径流式/分片上传、原始二进制下载与 fail-closed 递归删除。
7. **Durable Objects（`durable-objects/*`）**：命名空间与对象实例分页浏览，按真实能力暴露，不伪造 Miniflare 私有调试接口。
8. **Queues（`queues/*`）**：队列 CRUD、指标、保留/延迟/暂停/重命名设置、单条与批量消息推送、内联 Worker 消费者编辑及实时运行统计。
9. **Workflows（`workflows/*`）**：两步创建、定义编辑、删除与账户默认保留配置；版本与实例列表、创建/批量操作、步骤历史、暂停/恢复/重启/终止与发送事件。
10. **可观测性（`observability`）**：持久日志与用量查询，以及 Live Tail 流式接收、15 秒心跳、100 行上限、有限重连、断线提示与切换 Worker/实例自动停止。
11. **Vectorize（`vectorize/*`）**：索引 CRUD 与信息；分页向量列表、NDJSON 插入/更新、按 ID 查询/删除、带元数据过滤的相似度查询及元数据索引 CRUD。
12. **AI Search（`ai-search/*`）**：按 `capabilities.configuration.ai_search` 门控；命名空间 CRUD 与说明编辑、多步实例创建（内置及同账户 R2）、任务与日志、服务端分页文档列表/上传/详情/重建/下载/删除、缓存清理，以及 CF 形态搜索与 SSE 流式聊天 Playground。

- **能力作用域 OpenAPI Explorer（`explorer`）**：覆盖 Containers、Artifacts、Browser Run 及当前实例声明的全部管理操作，自动脱敏凭据并在写操作前要求显式确认。

## 验证结果

`2749b34` 在合并工作树通过：`./test/check-source-policy.sh`、`./test/check-boundaries.sh`、`sort-package-json`、Prettier、`oxlint --disable-nested-config --deny-warnings apps/dashboard`（0 警告、0 错误）、`knip`（0 问题）、全仓 `bun run typecheck`、`@open-compute/dashboard` 单元测试（23/23，81 断言）与构建、Playwright 19 份用例共 68 项发现检查、`cargo test -p open-compute-service --features test-support --test dashboard_gate`（1/1），以及 `operator_session`、`dashboard_auth`、`dashboard_tests` 全部 10 项测试。

## 已接受的限制与后续归属

- 主题、语言与导航偏好保存于内存状态，不使用 `localStorage` 以维持内嵌发布包的离线与安全不变量。
- Durable Objects 不提供 Miniflare 私有存储调试接口；Browser Run 绑定受 `limits["browser.max_sessions"] > 0` 门控，AI Search 受 `configuration.ai_search` 门控。
- 后续 [P29](../p29-deploy-builds-templates.md) 的 `/operator/deploy` 部署向导与 `/operator/templates` 模板目录直接接入本新应用。
