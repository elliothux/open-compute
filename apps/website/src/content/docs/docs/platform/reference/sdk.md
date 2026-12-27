---
title: "Management SDK"
---

`@open-compute/sdk` is the capability-scoped TypeScript SDK for the open-compute management API. It exposes exactly the operations `ocd` has qualified against the pinned official Cloudflare OpenAPI snapshot, plus open-compute-only operations under `client.openCompute`. Every standard method delegates to the pinned official [`cloudflare`](https://www.npmjs.com/package/cloudflare) SDK implementation, so authentication, retries, pagination, multipart uploads, and error parsing match the official client exactly.

## Installation

```sh
npm install @open-compute/sdk
```

Pair the SDK `X.Y.Z` with the same `ocd` release version.

## Usage

```ts
import { createOpenComputeClient } from "@open-compute/sdk";

const client = createOpenComputeClient({
  apiToken: process.env.OPEN_COMPUTE_API_TOKEN!,
  baseURL: "https://control.example/client/v4",
});

await client.workers.scripts.versions.list("app", { account_id });
await client.d1.database.list({ account_id });
await client.containers.applications.list({ account_id });
await client.openCompute.system.status();
```

## Client rules

- `apiToken` and `baseURL` are required; the client never reads ambient credential environment variables.
- `baseURL` must be an absolute URL whose canonical path ends in `/client/v4`; plain HTTP is only accepted for loopback test addresses (such as `http://127.0.0.1:8787/client/v4`). Point `baseURL` at the daemon's control-plane listener (`[server].public_bind` / `[server].admin_bind`, or an HTTPS reverse proxy forwarding `/client/v4` to that control listener) — not at a managed [Gateway](/docs/gateway/) Worker/R2 origin or the tenant-only `[external_ingress]` [external reverse proxy](/docs/gateway/external-proxy/) listener.
- `defaultHeaders` cannot override `Authorization` or platform-internal headers.
- Construction never touches the network and never sends requests to `api.cloudflare.com`.

## Surface inventory

The exposed surface is generated from `openapi/open-compute-sdk.json` against `cloudflare@7.5.0` (OpenAPI revision `6ec8f104045b1c32c5f2e58975fb32f274d403a6`) and recorded in `packages/sdk/surface.json` (mirrored into `release.json` for every release): 159 official delegated operations, 18 observed-standard Artifacts operations (`client.artifacts`), 46 vendor operations (`client.openCompute`), and 5 recorded exclusions. Highlights:

- Workers: scripts, versions, deployments, secrets, schedules, settings, script settings, tails, assets upload, subdomain.
- Worker Script/Version upload uses one JSON `metadata` part plus named module parts and includes typed Service `props`, Artifacts bindings, and multi-step Durable Object migrations. Historical Version deletion uses the official Beta route.
- KV, D1 (including time travel), R2 objects, Queues (including metrics and message push/bulk push), Workflows, Vectorize, AI Search (including instance `move`), Containers (10 operations below), Artifacts, memberships, user, accounts.
- Vendor operations under `client.openCompute`: capabilities, system status, scheduler pause/resume/repair, cache garbage collection, image capacity, upgrade check, worker endpoints and public origins, durable object inventory, KV/D1/R2/Queues helpers.

Operations that `ocd` supports but `cloudflare@7.5.0` does not implement (5 total: `PUT /r2/buckets/{bucket_name}`, AI Search `purge_cache`, and the 3 Container routes below) are recorded as exclusions in `packages/sdk/surface.json`. Deviations on supported operations and blocked runtime members (such as Cache soft invalidation, Durable Object retry/timeout options, and Dynamic Worker experimental controls) are listed in [Behavior differences](/docs/platform/deviations/).

## Errors

Failures throw the official SDK error classes (`APIError` and its subclasses), re-exported from the package.

Browser Run public routes (`/browser-run` and `/browser-rendering`) and fixed browser clients do not imply generated management methods. The current facade does not expose Browser management methods; see [Browser Run](/docs/browser-run/) for operator-provided backend configuration, the public route subset, and limits.

## Container management boundary

`cloudflare@7.5.0` delegates **10** of the 13 implemented Container management routes:

- `client.containers.applications.{list,create,get,edit,delete}`
- `client.containers.applications.instances.{list,get}`
- `client.containers.applications.rollouts.create`
- `client.containers.images.prepare`
- `client.containers.registries.credentials.generate`

The remaining **3** implemented Container routes (`GET /accounts/{account_id}/containers/me`, `GET .../rollouts`, and `GET .../rollouts/{rollout_id}`) have no method in `cloudflare@7.5.0` and are recorded as exclusions in `packages/sdk/surface.json`. SDK coverage is separate from both the 65-member tenant runtime API (`@cloudflare/workers-types@5.20261201.1`) and operator-owned Linux Broker / rootful Docker Engine qualification; see [Containers](/docs/containers/).
