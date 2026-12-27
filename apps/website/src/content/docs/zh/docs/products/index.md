---
title: "产品"
description: "open-compute 支持的 Workers、存储、计算、媒体、AI 与 Artifacts 能力。"
---

产品状态来自当前版本的 capability contract 和兼容证据。已登记实例以 `ocd capabilities --json` 为准（未登记实例时需显式传入 `--config <绝对路径>`）。清单中某个产品聚合状态为 `blocked` 表示至少有一项跟踪成员缺少资格证据（例如 Cache 软失效 `CacheContext.invalidate()` 或 Durable Object `retry`/`maxRetries`/`timeoutMs`），并不代表整个产品不可用；详见[兼容性](/zh/docs/platform/compatibility/)。

## 可用，但存在明确的单机差异

| 领域             | 产品                                                                                                                              |
| ---------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Runtime 与交付   | [Workers](/zh/docs/workers/)、Versions 与 Deployments、Static Assets、Service Bindings、Version Metadata                          |
| 存储             | [KV](/zh/docs/kv/)、[D1](/zh/docs/d1/)、[R2](/zh/docs/r2/)、Workers Cache 与 Cache API                                            |
| 有状态与调度计算 | [Durable Objects](/zh/docs/durable-objects/)、Alarms、[Queues](/zh/docs/queues/)、Cron Triggers、[Workflows](/zh/docs/workflows/) |
| 媒体与检索       | [Images](/zh/docs/images/)、[Vectorize](/zh/docs/vectorize/)、[AI Search](/zh/docs/ai-search/)、Markdown Conversion               |
| 源码 Artifacts   | [Artifacts](/zh/docs/artifacts/)                                                                                                  |

Vectorize 在单机执行确定性的精确搜索。AI Search 和 Markdown Conversion 使用 operator-configured provider，不代表支持通用 Workers AI model inference。

operator 拥有的原生扩展不是 Cloudflare 产品 Binding。它们继续使用现有 Service Binding 的 `bindings.worker` + `props` 字段，说明见[扩展](/zh/docs/extension/)。

## Browser Run

配置 operator 拥有的 managed browser 或 external CDP 后，可在已验证的 `@cloudflare/puppeteer` 和 `@cloudflare/playwright` 路径下使用 Browser binding、Quick Actions、DevTools 与 Live View（能力清单中全部 `browser_rendering` 上游成员仍保持 `blocked`）。浏览器不内嵌、不自动下载；下载文件字节交付与部分客户端行为存在明确限制。见 [Browser Run](/zh/docs/browser-run/)。

## Containers

固定 65 项 Container 运行时 API（`supported`）包含进程生命周期、exec、HTTP、WebSocket、快照和目录恢复；`@open-compute/sdk`（`cloudflare@7.5.0`）暴露了 13 个管理路由中的 10 个。Containers 需要独立运维的 Linux Broker 与通过资格检查的 rootful Linux Docker Engine。daemon 不安装或启动这两个服务。独立 Containers 是单独产品，不属于 Browser Run 或 Cloudflare Sandbox。配置、SDK 覆盖与管理边界见 [Containers](/zh/docs/containers/)。

## 未提供

Cloudflare Sandbox、Hyperdrive、Analytics Engine、完整 Workers for Platforms、通用 Workers AI inference、Pipelines、Rate Limiting 和 mTLS certificates 不是当前产品。需要未提供能力的配置会 fail closed。

当前边界参见[兼容性](/zh/docs/platform/compatibility/)、[行为差异](/zh/docs/platform/deviations/)、[限制](/zh/docs/platform/limits/)和[未提供能力](/zh/docs/platform/unsupported/)。
