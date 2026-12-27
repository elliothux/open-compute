---
title: "兼容性"
description: "open-compute 当前 Cloudflare Workers 兼容范围与明确的单机差异。"
---

open-compute 在单机实现声明的 Cloudflare Workers 编程模型。Worker 代码与受支持 binding 遵循 Cloudflare 公开 API；placement、replication、quota 和 management 由选中的 instance authority 拥有。

查看运行中 release 的精确合同：

```sh
ocd capabilities --json
# 未登记实例或存在多个实例时：
ocd --config /absolute/path/compute.toml capabilities --json
```

无参数 `ocd capabilities --json` 只在当前作用域恰好登记了一个实例时生效。在未登记任何实例的干净作用域中，它会返回 `INSTANCE_NOT_FOUND`，而不是无条件输出内嵌默认值；未登记或存在多个实例时，需显式传入有效的 `--config <绝对路径>`（或对已登记实例使用 `--instance <id-or-name>`）。

## 支持的产品组

- Module Workers、Versions、Deployments、Static Assets、Service Bindings、Version Metadata、WebSockets 与文档列出的 runtime APIs
- KV、D1、R2、Durable Objects、Alarms、Queues、Cron、Workflows、Workers Cache 与 Cache API
- Images、Vectorize、AI Search、Markdown Conversion、Workers Logs/realtime tail 与 Artifacts
- Containers（65 项运行时 API，需独立运维的 Linux Broker 与通过资格的 rootful Docker Engine；见 [Containers](/zh/docs/containers/)）
- Cloudflare-compatible `/client/v4` 管理 API、文档所述的 cf 工作流、`@open-compute/sdk`（`cloudflare@7.5.0`）和 operator Dashboard

`ocd capabilities --json` 跟踪 `@cloudflare/workers-types@5.20261201.1` 的 3,077 个 stable 成员与重载（1,674 个 `supported`、596 个 `supported_with_deviation`、807 个 `blocked`）。多数产品状态为 `supported_with_deviation`，因为它们运行在单机 local authority，而非 Cloudflare 托管全球拓扑。产品级聚合状态为 `blocked` 表示该产品至少有一项跟踪成员缺少资格证据，既不意味着整个产品不可用，也不代表与托管平台完全对等：

- **Cache API（`blocked`）：** 15 项成员中 14 项为 `supported_with_deviation`；`CacheContext.invalidate()`（软失效）保持 `blocked`，因为 open-compute 实现的是硬清除（hard purge）。
- **Durable Objects（`blocked`）：** 118 项成员中 115 项为 `supported_with_deviation`；`DurableObjectNamespaceGetDurableObjectOptions.retry` 与 `DurableObjectRetryOptions.{maxRetries,timeoutMs}` 保持 `blocked`。
- **Workers、Workflows 与 Artifacts（`blocked`）：** 既有核心接口均受支持（分别为 `1,543/1,796`、`71/157`、`42/60`），上游新增的部分 stable 签名在完成资格验证前保持 `blocked`。

Vectorize 使用确定性的精确搜索。AI Search 与 Markdown Conversion 使用 operator-configured provider，不代表提供完整 Workers AI inference。单独提供类型的 `open-compute:manual` AI Search source 是 namespaced open-compute API superset，不计入 Cloudflare stable-member inventory。

Browser Run 支持显式配置的 external CDP 与 managed backend，以及已验证的 `@cloudflare/puppeteer` / `@cloudflare/playwright` 路径、DevTools、Live View 和九项 Quick Actions（能力清单中的全部 444 项 `browser_rendering` 上游成员仍标记为 `blocked`）；见 [Browser Run](/zh/docs/browser-run/)。独立 Containers 是单独的产品，不属于 Browser Run 或 Cloudflare Sandbox。

## Runtime 与项目合同

正式 release 内嵌由 formal runtime lock 选择并校验 checksum 的 `elliothux/workerd` fork，生产启动保持离线。正式二进制覆盖 4 个官方平台：macOS ARM64、Linux x64/ARM64（glibc 2.34 或更高版本）和 Windows x64（`ocd-v0.5.0-windows-x64.exe`，静态 CRT，无需 VC++ 运行库）。macOS Intel 仍需手动从源码构建；Windows Authenticode 签名将于 GA 前完成。`ocd portable` 在独立前台根目录内运行相同的单机合同。项目使用标准 `cloudflare.config.ts` 和项目内 cf。exact binary 校验每个 Version 原样保存的 compatibility date/flags；reflection catalog 只用于能力发现，不是第二套 admission policy。

Dynamic Worker Loader 由原生 runtime 提供，对 JS/Wasm 执行文档列出的本地 CPU、memory、subrequest、startup 与 simultaneous-connection 上限，并支持有效的显式及委托 child `limits`。Dynamic Python 冷启动尚未通过资格验证，两个实验控制成员（`allowExperimental`、`streamingTails`）保持 blocked，因此不代表完整 Workers for Platforms 产品。

参见[产品](/zh/docs/products/)、[日志与实时 Tail](/zh/docs/workers/observability/)、[行为差异](/zh/docs/platform/deviations/)、[限制](/zh/docs/platform/limits/)、[未提供能力](/zh/docs/platform/unsupported/)和 [API 与产品索引](/zh/docs/platform/reference/api/)。
