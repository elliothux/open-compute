# P29 从 Git 仓库部署、持续构建与模板目录

状态：**已完成（2026-12-26，`7793f47`）**。[#215](https://github.com/elliothux/open-compute/issues/215)、[#216](https://github.com/elliothux/open-compute/issues/216) 与 [#217](https://github.com/elliothux/open-compute/issues/217) 已在 `dev` 交付。平台现提供统一的 `DeployPlan -> BuildArtifact -> PublishVersion` 部署管线，串联 `ocd deploy` / `ocd templates` CLI、Artifacts Git 推送触发、租约围栏 Workers Builds 与预览、Ed25519 签名模板目录、R7 Dashboard `/deploy` 向导与 `/templates` 目录，以及官网静态 `/deploy/` 一键启动器。

## 目标与关键决策

- **单一发布权威**：CLI、Git 推送、Deploy Hooks、外部 Webhook、Dashboard 向导与模板全部进入同一 [`deploy`](../../crates/service/src/deploy/mod.rs) 管线，复用 [`workers_http::v4::domain`](../../crates/service/src/workers_http/v4/domain.rs) 与 `VersionController` 创建不可变版本并切换流量指针，不复制上传、校验或发布路径。
- **控制库只增不改**：追加 `V30`–`V32` 共 3 份 `STRICT` 零触发器控制库迁移，保持既有 `V1`–`V29` 不可变；所有记录按 `instance_id` 隔离并记录版本来源（`version_provenance`）。
- **不可信输入边界前置**：公开 HTTPS Git 远端拒绝内嵌凭据、非 443 端口、查询/片段与非公网 IP；固定提交检出由 `gix` 原生完成（不调用外部 `git`），拒绝路径穿越、符号链接与隐式子模块。静态预检阶段零代码执行；密钥仅通过独立通道注入，不落盘于仓库、命令行或部署记录。
- **离线优先与显式同步**：内嵌签名模板目录与 3 份精选模板源码随 [`build.rs`](../../crates/service/build.rs) 编入 `ocd`，启动保持完全离线；远程更新须显式同步并经 Ed25519 验签，失败时自动保留既有已验证目录。
- **租约围栏与跨分片脱敏**：Workers Builds 任务以实例内租约围栏防止迟到结果覆盖生产或已取消任务；构建日志在持久化与流式返回前统一经过跨分片 [`ChunkedRedactor`](../../crates/service/src/builds/logs.rs) 清理。

## 最终结果

### 1. 控制库 `V30`–`V32` 迁移与持久模型

- [`V30__deploy_operations.sql`](../../crates/storage/refinery-migrations/control/V30__deploy_operations.sql)：新增 `deploy_operations` 表，持久化单次部署的操作状态（`planned`/`running`/`succeeded`/`failed`/`cleaned_up`）、固定提交、新建资源清单与版本 ID，用于幂等重试与仅清理可证明归属本次操作的新建资源。
- [`V31__artifact_push_intents_and_deploy_hooks.sql`](../../crates/storage/refinery-migrations/control/V31__artifact_push_intents_and_deploy_hooks.sql)：新增 `artifact_push_intents`（`pending`/`committed`/`paused`）、`artifact_outbox_events`（支持 `build`/`queue`/`workflow` 幂等去重与有限重试）与 `deploy_hooks`（仅存 `token_sha256`、含速率上限与撤销时间戳）。
- [`V32__workers_builds_and_previews.sql`](../../crates/storage/refinery-migrations/control/V32__workers_builds_and_previews.sql)：新增 `build_connections`、`build_jobs`（含 `lease_owner`/`lease_expires_at_ms` 及 `build_jobs_active_hook` 唯一部分索引）、`build_external_deliveries`、`worker_preview_routes` 与 `version_provenance`。仓储实现收敛在 [`crates/storage/src/deploy_builds/`](../../crates/storage/src/deploy_builds.rs)。

### 2. 有界固定提交检出、统一管线与 CLI

- **有界检出**：[`checkout.rs`](../../crates/artifacts/src/git_repo/checkout.rs) 复用 [`import_http.rs`](../../crates/artifacts/src/git_repo/import_http.rs) 校验公开 HTTPS URL，通过 `checkout_pinned_subtree` 按 `CheckoutLimits`（默认最多 4,096 文件、64 MiB 总字节、32 层深度）解压指定 40 位提交 OID 与子目录，拒绝凭据 URL、目录穿越、符号链接与子模块。
- **统一管线**：[`inspect.rs`](../../crates/service/src/deploy/inspect.rs) 静态识别配置、语言与待解析输入；[`plan.rs`](../../crates/service/src/deploy/plan.rs) 按实例实时能力生成只读 `DeployPlan`（区分 `direct_upload`、`local_build` 与 `broker_build`）；[`executor.rs`](../../crates/service/src/deploy/executor.rs) 在独立目录执行已确认的构建或直传准备；[`publish.rs`](../../crates/service/src/deploy/publish.rs) 复用或预建绑定资源、写入不可变版本、记录 `version_provenance` 并更新操作状态。
- **CLI 入口**：[`cli/deploy.rs`](../../crates/service/src/cli/deploy.rs) 与 [`cli/model.rs`](../../crates/service/src/cli/model.rs) 提供 `ocd deploy`（支持 `--ref`、`--subdir`、`--name`、`--template`、`--build-mode`、`--plan`、`--yes`、`--json`）与 `ocd templates list|show|sync|deploy`。

### 3. Artifacts 推送触发、Deploy Hooks、Workers Builds 与预览

- **Git 推送持久意图与 Outbox**：[`artifact_git_http.rs`](../../crates/service/src/artifact_git_http.rs) 在 Git Smart HTTP ref 更新前写入 `artifact_push_intents`，按预期旧 OID 更新裸仓库，随后在同一 SQLite 事务中提交意图并写入 `artifact_outbox_events`；[`scheduler.rs`](../../crates/service/src/builds/scheduler.rs) 启动对账未完成意图，无法证明一致性时将对应 ref 置为 `paused` 以阻止误发布。
- **Deploy Hooks 去重与脱敏**：[`hooks.rs`](../../crates/service/src/builds/hooks.rs) 提供创建、轮换、撤销、令牌 SHA-256 校验、每分钟限流与 `scrub_deploy_hook_path` 路径脱敏；同一 hook 已有 `queued` 或 `initializing` 任务时通过 `build_jobs_active_hook` 直接返回原 `build_uuid`。
- **租约围栏构建、Webhook 与预览**：[`cloudflare_v4/builds.rs`](../../crates/service/src/cloudflare_v4/builds.rs) 挂载鉴权管理路由（`/accounts/{account_id}/open-compute/deploy/*`、`.../open-compute/templates/*`、`.../builds/{connections,jobs,deploy_hooks,previews,versions/{version_id}/provenance}`）与独立令牌/HMAC 公开入口（`/deploy-hooks/{token}`、`/builds/webhooks/{provider}/{connection_id}`）。[`webhooks.rs`](../../crates/service/src/builds/webhooks.rs) 支持 GitHub、GitLab、Gitea、Forgejo 验签与 `(provider, delivery_id)` 幂等去重；[`previews.rs`](../../crates/service/src/builds/previews.rs) 管理非生产分支预览路由并在删分支时清理在途任务与路由；[`logs.rs`](../../crates/service/src/builds/logs.rs) 以 `ChunkedRedactor` 保留重叠尾部缓冲区防止跨分片密钥泄漏，并将日志限制在 2 MiB / 4,096 行内按内容哈希落盘。

### 4. Ed25519 签名模板目录、Dashboard 向导与官网启动器

- **签名模板目录**：[`share/templates/`](../../share/templates/catalog.json) 收录 3 份内置精选模板（`kv-counter`、`d1-tasks`、`r2-files`）及 `catalog.json` / `catalog.json.sig`，由 `build.rs` 嵌入二进制。[`verify.rs`](../../crates/service/src/templates/verify.rs) 基于 `rustls` `aws-lc-rs` 校验 64 字节原始 Ed25519 签名；[`sync.rs`](../../crates/service/src/templates/sync.rs) 支持带 `ETag` 的显式远端同步、版本回退拒绝与原子替换；[`catalog.rs`](../../crates/service/src/templates/catalog.rs) 按分类、关键字与 `ocd` 版本能力过滤。
- **R7 Dashboard 向导与模板页**：基于 [R7 新 Dashboard](r7-dashboard-replacement.md) 新增 [`/deploy`](../../apps/dashboard/src/routes/deploy.tsx) 向导与 [`/templates`](../../apps/dashboard/src/routes/templates.tsx) 目录页（外网路径 `/operator/deploy` 与 `/operator/templates`），纳入 [`app-shell.tsx`](../../apps/dashboard/src/components/layout/app-shell.tsx) 侧边栏与命令面板；[`operator-auth.tsx`](../../apps/dashboard/src/lib/operator-auth.tsx) 仅允许登录后恢复白名单 `/deploy`、`/templates` 路径及受控查询参数，展示只读 `DeployPlan`、构建模式回退、任务日志、取消与重试。
- **官网静态 `/deploy/` 启动器**：[`apps/website/src/pages/deploy/`](../../apps/website/src/pages/deploy/index.astro) 提供纯静态一键部署启动器（[`_deploy-launcher.tsx`](../../apps/website/src/pages/deploy/_deploy-launcher.tsx)、[`_deploy-utils.ts`](../../apps/website/src/pages/deploy/_deploy-utils.ts)），实例列表仅存浏览器本地，严格校验公开 HTTPS 仓库地址与标识符、禁止经跳转传递凭据，并生成安全引用的 POSIX / PowerShell CLI 命令。

## 已接受的限制

- 无 Container Broker 时拒绝服务端自定义构建脚本（`broker_build`），由调用方明确切换至开发端 `local_build` 或直接上传兼容产物；`ocd` 启动保持完全离线。
- 已提交的 D1 业务迁移无法随 Worker 流量指针自动回滚，重试与清理仅撤回可证明属于当前 `operation_id` 且无后续引用的新建资源。
- 内置签名模板目录首批包含 3 份覆盖 KV、D1 与 R2 的直传模板；后续扩展更大规模模板集与定期上游发现提案在独立维护流程中推进。
