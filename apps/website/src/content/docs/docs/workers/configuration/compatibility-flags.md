---
title: "Compatibility flags"
---

Projects declare `worker.compatibilityDate` and `worker.compatibilityFlags` in `cloudflare.config.ts` (serialized as `compatibility_date` and `compatibility_flags` on the `/client/v4` upload wire contract). open-compute preserves them unchanged; the pinned workerd binary accepts or rejects the complete date/flag combination.

```ts
import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "hello-typescript",
    entrypoint: "src/index.ts",
    compatibilityDate: "2026-09-08",
    compatibilityFlags: [],
  },
});
```

Use camelCase (`compatibilityDate`, `compatibilityFlags`) in `cloudflare.config.ts` and snake_case (`compatibility_date`, `compatibility_flags`) on the `/client/v4` upload metadata wire contract. `GET /client/v4/open-compute/capabilities` returns every enable/disable input reflected from the exact binary, including default dates, implications, and experimental status. This catalog is for discovery; deployment still runs workerd validation. Internal system flags remain executable identity and are not copied into project configuration.

The formal self-host runtime runs workerd's experimental process mode, so catalog entries marked experimental can be admitted when the binary accepts them. Cloudflare's hosted Dynamic Workers documentation says experimental flags cannot be enabled in production; do not treat local admission as hosted-production availability.

| Topic                                              | Cloudflare                                                                                                     | open-compute                                  |
| -------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | --------------------------------------------- |
| Flag names and semantics                           | [Cloudflare compatibility flags](https://developers.cloudflare.com/workers/configuration/compatibility-flags/) | Same names from workerd                       |
| `compatibilityFlags` (wire: `compatibility_flags`) | Yes                                                                                                            | Persisted and validated per immutable Version |
| Unknown, duplicate, or conflicting flags           | Upload fails                                                                                                   | Pinned workerd rejects the candidate          |
| Live supported set                                 | Dashboard / cf                                                                                                 | Exact binary's embedded compatibility catalog |
