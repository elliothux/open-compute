# @open-compute/sdk

Capability-scoped Cloudflare-compatible management SDK for
[open-compute](https://open-compute.dev) (`ocd`). The package exposes exactly
the operations that `ocd` has qualified against the pinned official Cloudflare
OpenAPI snapshot, plus open-compute-only operations under `client.openCompute`.
Every standard method delegates to the pinned official
[`cloudflare`](https://www.npmjs.com/package/cloudflare) SDK implementation, so
authentication, retries, pagination, multipart uploads, and error parsing match
the official client exactly.

## Installation

```sh
npm install @open-compute/sdk
```

Pair the SDK major.minor.patch with the same `ocd` release version.

## Usage

```ts
import { createOpenComputeClient } from "@open-compute/sdk";

const client = createOpenComputeClient({
  apiToken: process.env.OPEN_COMPUTE_API_TOKEN!,
  baseURL: "https://control.example/client/v4",
});

await client.workers.scripts.versions.list("app", { account_id });
await client.d1.database.list({ account_id });
await client.r2.buckets.objects.list("assets", { account_id });
await client.artifacts.namespaces.list({ account_id });
await client.containers.applications.list({ account_id });
await client.openCompute.d1.migrations.list(account_id, database_id);
await client.openCompute.system.status();
```

`baseURL` is mandatory and must be an absolute URL whose canonical path ends in
`/client/v4`; plain HTTP is only accepted for loopback test addresses (for
example `http://127.0.0.1:8787/client/v4`). Point `baseURL` at the daemon
control-plane listener (`[server].public_bind` / `[server].admin_bind`, or an
HTTPS reverse proxy forwarding `/client/v4` to that control listener) — not at a
managed Gateway Worker/R2 origin (`https://<name>.<base_domain>`) or the
tenant-only `[external_ingress]` reverse-proxy listener (where all paths belong
to the bound Worker). The client never reads ambient credential environment
variables and never sends requests to `api.cloudflare.com`.

## Surface

Generated from `openapi/open-compute-sdk.json` against `cloudflare@7.5.0` and
OpenAPI revision `6ec8f104045b1c32c5f2e58975fb32f274d403a6`. The complete
operation inventory (159 official delegated operations, 18 observed-standard
Artifacts operations, 46 `client.openCompute` vendor operations, and 5 excluded
operations) is recorded in `packages/sdk/surface.json`.

- **Standard delegated resources**: Workers (scripts, versions, deployments,
  secrets, schedules, settings, tails, assets upload, subdomain), KV, D1, R2,
  Queues, Workflows, Vectorize, AI Search (including instance `move`),
  Containers (10 operations below), accounts, memberships, and user.
- **Artifacts**: exposed under `client.artifacts` using the pinned
  observed-standard schema and the same official transport while the upstream
  SDK has no Artifacts resource.
- **Containers**: `cloudflare@7.5.0` delegates **10** Container management
  operations: `containers.applications.{list,create,get,edit,delete}`,
  `containers.applications.instances.{list,get}`,
  `containers.applications.rollouts.create`, `containers.images.prepare`, and
  `containers.registries.credentials.generate`. The **3** excluded Container
  routes (`GET /containers/me`, `GET /rollouts`, and
  `GET /rollouts/{rollout_id}`) have no method in `cloudflare@7.5.0` and are
  recorded in `packages/sdk/surface.json`. SDK methods are distinct from the
  65-member tenant runtime API (`@cloudflare/workers-types@5.20261201.1`) and
  from operator-owned Linux Broker + qualified rootful Docker Engine
  requirements. See the [Container guide](https://open-compute.dev/docs/containers/).
- **Browser Run**: the current facade exposes no Browser management methods.
  Authenticated `/browser-run` and `/browser-rendering` Quick Actions and
  DevTools routes exist separately and require an operator-configured browser
  backend. See [Browser Run](https://open-compute.dev/docs/browser-run/).
- **Vendor operations**: open-compute-only operations (capabilities, system
  status, scheduler, cache GC, image capacity, upgrade check, worker endpoints
  and public origins, durable object inventory, KV/D1/R2/Queues helpers) live
  under `client.openCompute` only.
- **Exclusions and runtime boundaries**: other routes implemented by `ocd`
  without a method in `cloudflare@7.5.0` (`PUT /r2/buckets/{bucket_name}`, AI
  Search `purge_cache`, and the 3 Container routes above) are recorded as
  exclusions in `packages/sdk/surface.json`. Management SDK availability does
  not claim parity for blocked runtime members (such as Cache soft invalidation
  `CacheContext.invalidate()`, Durable Object retry/timeout options, Dynamic
  Worker experimental controls, or unqualified Dynamic Python cold start); check
  `ocd capabilities --json` on a registered instance (or with `--config`) for
  runtime member status. Official `ocd` v0.4.1 release binaries target macOS
  ARM64, Linux x64 (glibc ≥ 2.34), and Linux ARM64 (glibc ≥ 2.34).

## Errors

Failures throw the official SDK error classes
(`APIError` and its subclasses), re-exported from this package.
