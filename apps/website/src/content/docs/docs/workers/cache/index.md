---
title: "Workers Cache"
---

HTTP response cache driven by deployment config, plus the tenant Cache API.

```ts
import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "cached",
    entrypoint: "src/index.ts",
    compatibilityDate: "2026-09-08",
    cache: {
      enabled: true,
      crossVersionCache: false,
    },
    exports: {
      Admin: {
        type: "worker",
        cache: {
          enabled: false,
        },
      },
    },
  },
});
```

`cache.enabled` turns on the default HTTP cache. `cache.crossVersionCache` (serialized as `cross_version_cache` on the `/client/v4` upload wire contract) allows sharing across deployment versions; isolation is the default. `exports.<name>` may only override cache policy for a named Worker entrypoint. Automatic caching requires an explicit `s-maxage` or `max-age`.

The Cache API (`caches.default` / `caches.open`) is documented at [Runtime APIs · Cache](/docs/workers/runtime-apis/cache/).

## Compatibility

| Topic                                                                                                                 | Cloudflare                                                                                          | open-compute                                                                                                                                       |
| --------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cache.enabled`, entrypoint overrides, `crossVersionCache` (wire: `cross_version_cache`)                              | Yes — [Workers Cache configuration](https://developers.cloudflare.com/workers/cache/configuration/) | Matching config and wire shapes                                                                                                                    |
| Cache API symbols                                                                                                     | Yes — [Cache API](https://developers.cloudflare.com/workers/runtime-apis/cache/)                    | 14 of 15 tracked members supported; soft invalidation (`CacheContext.invalidate()`) remains blocked                                                |
| Cache authority                                                                                                       | Global / colo                                                                                       | Single-node local authority                                                                                                                        |
| Automatic cache TTL                                                                                                   | May include heuristic TTL                                                                           | Requires explicit `s-maxage` or `max-age`; no heuristic TTL                                                                                        |
| Global replication / purge propagation / tiered cache / Cache Rules / Cache Deception Armor / plan-dependent behavior | Yes                                                                                                 | Not provided                                                                                                                                       |
| Object size quota                                                                                                     | Cloudflare product quota                                                                            | Default 16 MiB per cached object and 1 GiB of logical body bytes per Worker; live values from `ocd capabilities --json` (pass `--config` if clean) |
