---
title: "API 与产品索引"
---

Worker 签名以 [Workers runtime APIs](https://developers.cloudflare.com/workers/runtime-apis/) 为准。本页连接已提供产品与 machine-readable 管理 surface。与托管环境的差异见[行为差异](/zh/docs/platform/deviations/)。

| 产品                  | 文档                                                                       |
| --------------------- | -------------------------------------------------------------------------- |
| Workers               | [Workers](/zh/docs/workers/)、[运行时 API](/zh/docs/workers/runtime-apis/) |
| Dynamic Workers       | [Worker Loader](/zh/docs/workers/runtime-apis/bindings/#dynamic-workers)   |
| Static Assets         | [Static Assets](/zh/docs/workers/static-assets/)                           |
| Service Bindings      | [Bindings](/zh/docs/workers/runtime-apis/bindings/)                        |
| 日志与实时 Tail       | [Observability](/zh/docs/workers/observability/)                           |
| KV                    | [KV](/zh/docs/kv/)                                                         |
| R2                    | [R2](/zh/docs/r2/)                                                         |
| D1                    | [D1](/zh/docs/d1/)                                                         |
| Durable Objects       | [Durable Objects](/zh/docs/durable-objects/)                               |
| Alarms                | [Alarms](/zh/docs/durable-objects/alarms/)                                 |
| Queues                | [Queues](/zh/docs/queues/)                                                 |
| Cron                  | [Cron 触发器](/zh/docs/workers/configuration/cron-triggers/)               |
| Workflows             | [Workflows](/zh/docs/workflows/)                                           |
| Cache API             | [Cache API](/zh/docs/workers/runtime-apis/cache/)                          |
| Workers Cache         | [Workers Cache](/zh/docs/workers/cache/)                                   |
| Images                | [Images](/zh/docs/images/)                                                 |
| Vectorize             | [Vectorize](/zh/docs/vectorize/)                                           |
| AI Search             | [AI Search](/zh/docs/ai-search/)                                           |
| Artifacts             | [Artifacts](/zh/docs/artifacts/)                                           |
| Browser Run           | [Browser Run](/zh/docs/browser-run/)（需 operator 提供浏览器 backend）     |
| Containers            | [Containers](/zh/docs/containers/)（需独立运维 Linux Broker）              |
| Version Metadata      | [Bindings](/zh/docs/workers/runtime-apis/bindings/)                        |
| WebSocket hibernation | [WebSockets](/zh/docs/workers/runtime-apis/websockets/)                    |

运行中的发行身份与实时能力清单以 `ocd capabilities --json` 为准（未登记实例时需显式传入 `--config <绝对路径>`）。

## 管理 API 与 SDK

Cloudflare-compatible 管理 API 位于控制面监听端口（`[server].public_bind` / `[server].admin_bind`）的 `/client/v4`，与托管 Gateway 的 Worker/R2 公网域名和纯租户 `[external_ingress]` 反向代理端口互相独立。类型化 TypeScript client 见[管理 SDK](/zh/docs/platform/reference/sdk/)（`cloudflare@7.5.0`）。仓库提交的 `openapi/open-compute-sdk.json` 与 `packages/sdk/surface.json` 描述生成的 SDK 范围（159 个官方委托操作、18 个 Artifacts 操作、46 个 `client.openCompute` 操作与 5 个排除项）。`ocd capabilities --json` 另列出 SDK 范围之外的已实现管理路由。

Containers 已实现的 13 个 `/client/v4/accounts/{account_id}/containers/...` 路由中，有 10 个位于固定上游 OpenAPI 子集并已生成到 `@open-compute/sdk`；其余 3 个 cf 观察只读路由（`GET /containers/me`、`GET /rollouts`、`GET /rollouts/{rollout_id}`）保留在 SDK facade 之外，并记录于 `packages/sdk/surface.json` 与 `openapi/cloudflare-subset-manifest.json`。运行时 API、SDK 与 Broker/provider 的独立边界见 [Containers](/zh/docs/containers/)。
