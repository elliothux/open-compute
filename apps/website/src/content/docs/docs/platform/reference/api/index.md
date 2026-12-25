---
title: "API and product index"
---

Worker signatures follow [Workers runtime APIs](https://developers.cloudflare.com/workers/runtime-apis/). This page links the shipped products and the machine-readable management surface. Differences from Cloudflare's hosted environment: [Behavior differences](/docs/platform/deviations/).

| Product               | Docs                                                                   |
| --------------------- | ---------------------------------------------------------------------- |
| Workers               | [Workers](/docs/workers/), [Runtime APIs](/docs/workers/runtime-apis/) |
| Dynamic Workers       | [Worker Loader](/docs/workers/runtime-apis/bindings/#dynamic-workers)  |
| Static Assets         | [Static Assets](/docs/workers/static-assets/)                          |
| Service Bindings      | [Bindings](/docs/workers/runtime-apis/bindings/)                       |
| Logs and live tail    | [Observability](/docs/workers/observability/)                          |
| KV                    | [KV](/docs/kv/)                                                        |
| R2                    | [R2](/docs/r2/)                                                        |
| D1                    | [D1](/docs/d1/)                                                        |
| Durable Objects       | [Durable Objects](/docs/durable-objects/)                              |
| Alarms                | [Alarms](/docs/durable-objects/alarms/)                                |
| Queues                | [Queues](/docs/queues/)                                                |
| Cron                  | [Cron triggers](/docs/workers/configuration/cron-triggers/)            |
| Workflows             | [Workflows](/docs/workflows/)                                          |
| Cache API             | [Cache API](/docs/workers/runtime-apis/cache/)                         |
| Workers Cache         | [Workers Cache](/docs/workers/cache/)                                  |
| Images                | [Images](/docs/images/)                                                |
| Vectorize             | [Vectorize](/docs/vectorize/)                                          |
| AI Search             | [AI Search](/docs/ai-search/)                                          |
| Artifacts             | [Artifacts](/docs/artifacts/)                                          |
| Browser Run           | [Browser Run](/docs/browser-run/) (operator-provided browser backend)  |
| Containers            | [Containers](/docs/containers/) (operator-owned Linux Broker)          |
| Version Metadata      | [Bindings](/docs/workers/runtime-apis/bindings/)                       |
| WebSocket hibernation | [WebSockets](/docs/workers/runtime-apis/websockets/)                   |

Release identity and live runtime/management inventory come from `ocd capabilities --json` on a registered instance (pass `--config <absolute-path>` when no instance is registered).

## Management API and SDK

The Cloudflare-compatible management API is served under `/client/v4` on the control-plane listener (`[server].public_bind` / `[server].admin_bind`), separate from managed Gateway Worker/R2 origins and the tenant-only `[external_ingress]` reverse-proxy listener. Use the [Management SDK](/docs/platform/reference/sdk/) (`cloudflare@7.5.0`) for the typed TypeScript client. The committed `openapi/open-compute-sdk.json` and `packages/sdk/surface.json` files describe the generated SDK surface (159 official delegated operations, 18 Artifacts operations, 46 `client.openCompute` operations, and 5 exclusions). `ocd capabilities --json` also lists implemented management routes outside that surface.

For Containers, 10 of the 13 implemented `/client/v4/accounts/{account_id}/containers/...` routes are part of the pinned upstream OpenAPI subset and generated `@open-compute/sdk` surface; the remaining 3 cf-observed read routes (`GET /containers/me`, `GET /rollouts`, `GET /rollouts/{rollout_id}`) remain excluded from the SDK facade and are recorded in `packages/sdk/surface.json` and `openapi/cloudflare-subset-manifest.json`. See [Containers](/docs/containers/) for the separate runtime API, SDK, and Broker/provider boundaries.
