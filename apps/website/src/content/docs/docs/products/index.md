---
title: "Products"
description: "Supported open-compute Workers, storage, compute, media, AI, and artifact capabilities."
---

Product status comes from the current release capability contract and its compatibility evidence. `ocd capabilities --json` is authoritative for a registered instance (pass `--config <absolute-path>` when no instance is registered). A product-level `blocked` status in the inventory means at least one tracked member lacks qualification evidence (for example, Cache soft invalidation `CacheContext.invalidate()` or Durable Object `retry`/`maxRetries`/`timeoutMs`), not that the whole product is absent; see [Compatibility](/docs/platform/compatibility/).

## Available with documented single-node differences

| Area                           | Products                                                                                                                 |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| Runtime and delivery           | [Workers](/docs/workers/), Versions and Deployments, Static Assets, Service Bindings, Version Metadata                   |
| Storage                        | [KV](/docs/kv/), [D1](/docs/d1/), [R2](/docs/r2/), Workers Cache and Cache API                                           |
| Stateful and scheduled compute | [Durable Objects](/docs/durable-objects/), Alarms, [Queues](/docs/queues/), Cron Triggers, [Workflows](/docs/workflows/) |
| Media and retrieval            | [Images](/docs/images/), [Vectorize](/docs/vectorize/), [AI Search](/docs/ai-search/), Markdown Conversion               |
| Source artifacts               | [Artifacts](/docs/artifacts/)                                                                                            |

Vectorize uses deterministic exact search on one node. AI Search and Markdown Conversion use operator-configured providers and do not imply general Workers AI model inference.

Operator-owned native extensions are not a Cloudflare product Binding. They use the existing Service Binding `bindings.worker` + `props` fields and are documented under [Extensions](/docs/extension/).

## Browser Run

With an operator-configured managed browser or external CDP backend, Browser bindings, Quick Actions, DevTools and Live View are available for tested `@cloudflare/puppeteer` and `@cloudflare/playwright` paths (upstream `browser_rendering` members remain `blocked` at the inventory level). The browser is neither embedded nor downloaded automatically; download file delivery and some client behavior have documented limits. See [Browser Run](/docs/browser-run/).

## Containers

The fixed 65-member Container runtime API (`supported`) includes process lifecycle, exec, HTTP, WebSocket, snapshots and directory restore; 10 of 13 management routes are exposed in `@open-compute/sdk` (`cloudflare@7.5.0`). Containers require an independently operated Linux Broker and a qualified rootful Linux Docker Engine. The daemon does not install or start either service. Standalone Containers is a separate product and is not a Browser Run or Cloudflare Sandbox feature. See [Containers](/docs/containers/) for configuration, SDK coverage, and management limits.

## Not available

Cloudflare Sandbox, Hyperdrive, Analytics Engine, full Workers for Platforms, general Workers AI inference, Pipelines, Rate Limiting, and mTLS certificates are not current products. Configuration that requires an unavailable capability fails closed.

See [Compatibility](/docs/platform/compatibility/), [Behavior differences](/docs/platform/deviations/), [Limits](/docs/platform/limits/), and [Not available](/docs/platform/unsupported/) for the current boundaries.
