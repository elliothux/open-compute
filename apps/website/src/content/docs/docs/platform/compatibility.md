---
title: "Compatibility"
description: "Current Cloudflare Workers compatibility and the intentional single-node differences in open-compute."
---

open-compute implements the declared Cloudflare Workers programming model on one node. Worker code and supported bindings follow Cloudflare's public APIs; placement, replication, quotas, and management remain local to the selected instance authority.

Inspect the exact running release:

```sh
ocd capabilities --json
# When no instance (or more than one instance) is registered:
ocd --config /absolute/path/compute.toml capabilities --json
```

Bare `ocd capabilities --json` selects the sole registered instance in the current scope. When no instance is registered in a clean scope, it returns `INSTANCE_NOT_FOUND` rather than unconditional embedded defaults; pass an explicit valid `--config <absolute-path>` (or `--instance <id-or-name>` when multiple instances are registered).

## Supported product families

- Module Workers, Versions, Deployments, Static Assets, Service Bindings, Version Metadata, WebSockets, and the documented runtime APIs
- KV, D1, R2, Durable Objects, Alarms, Queues, Cron, Workflows, Workers Cache, and Cache API
- Images, Vectorize, AI Search, Markdown Conversion, Workers Logs/realtime tail, and Artifacts
- Containers (65-member runtime API with an operator-owned Linux Broker and qualified rootful Docker Engine; see [Containers](/docs/containers/))
- Cloudflare-compatible `/client/v4` management APIs, the documented cf workflow, `@open-compute/sdk` (`cloudflare@7.5.0`), and the operator Dashboard

In `ocd capabilities --json`, the inventory tracks 3,077 stable members and overloads from `@cloudflare/workers-types@5.20261201.1` (1,674 `supported`, 596 `supported_with_deviation`, 807 `blocked`). Most products use `supported_with_deviation` because they run on a single local authority instead of Cloudflare's hosted global topology. An aggregate product status of `blocked` means at least one tracked stable member in that product lacks qualification evidence — not that the entire product is absent, nor a claim of hosted parity:

- **Cache API (`blocked`):** 14 of 15 members are `supported_with_deviation`; `CacheContext.invalidate()` (soft invalidation) remains `blocked` because open-compute implements hard purge.
- **Durable Objects (`blocked`):** 115 of 118 members are `supported_with_deviation`; `DurableObjectNamespaceGetDurableObjectOptions.retry` and `DurableObjectRetryOptions.{maxRetries,timeoutMs}` remain `blocked`.
- **Workers, Workflows, and Artifacts (`blocked`):** existing core surfaces are supported (`1,543/1,796`, `71/157`, and `42/60` members respectively), while newly added upstream stable signatures remain `blocked` until qualified.

Vectorize uses deterministic exact search. AI Search and Markdown Conversion use operator-configured providers; full Workers AI inference is not implied. The separately typed `open-compute:manual` AI Search source is a namespaced open-compute API superset and is excluded from the Cloudflare stable-member inventory.

Browser Run supports configured external CDP and managed backends with tested `@cloudflare/puppeteer` / `@cloudflare/playwright` paths, DevTools, Live View, and nine Quick Actions (while all 444 upstream `browser_rendering` stable members remain `blocked` at the inventory level); see [Browser Run](/docs/browser-run/). Standalone Containers is a separate product and is not a Browser Run or Cloudflare Sandbox feature.

## Runtime and project contract

The release embeds a checksum-verified `elliothux/workerd` fork selected by the formal runtime lock. Production startup remains offline. Formal binaries cover 4 official platforms: macOS ARM64, Linux x64/ARM64 (glibc 2.34 or newer), and Windows x64 (`ocd-v0.5.0-windows-x64.exe`, static CRT, no VC++ Redistributable required). macOS Intel remains a manual source build, and Windows Authenticode signing is pending pre-GA. `ocd portable` runs the same single-node contract inside a standalone foreground root. Projects use standard `cloudflare.config.ts` and project-local cf. The exact binary validates each Version's unchanged compatibility date and flags; its reflected catalog is exposed for discovery and is not a second admission policy.

Dynamic Worker Loader support is native and enforces the documented local CPU, memory, subrequest, startup, and simultaneous-connection ceilings for JS/Wasm, including valid explicit and delegated child `limits`. Dynamic Python child cold start remains unqualified, and the two experimental controls (`allowExperimental`, `streamingTails`) remain blocked, so this is not a claim of the complete Workers for Platforms product.

See [Products](/docs/products/), [Logs and live tail](/docs/workers/observability/), [Behavior differences](/docs/platform/deviations/), [Limits](/docs/platform/limits/), [Not available](/docs/platform/unsupported/), and the [API and product index](/docs/platform/reference/api/).
