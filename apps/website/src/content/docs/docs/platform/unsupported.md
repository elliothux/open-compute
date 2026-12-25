---
title: "Not available"
description: "Cloudflare platform capabilities that open-compute does not currently provide."
---

An upstream type or cf field does not mean open-compute injects the corresponding capability. Unsupported configuration fails at admission instead of creating a placeholder binding.

## Current exclusions

- Cloudchamber operations outside the documented [Container management subset](/docs/containers/#management-boundary)
- Cloudflare Sandbox
- Hyperdrive
- Analytics Engine
- Full Workers for Platforms and dispatch namespaces
- General Workers AI model inference, model catalog, and AutoRAG
- Pipelines
- Rate Limiting
- mTLS certificates
- Tail Workers, distributed trace export, and Logpush

Dynamic Worker Loader is supported for JS/Wasm with documented local limits and deviations; Dynamic Python cold start remains unqualified. Full Workers for Platforms, dispatch namespaces, and the experimental `allowExperimental` and `streamingTails` controls remain outside the supported surface. AI Search and Markdown Conversion do not make unrelated Workers AI methods available.

Artifacts is a current supported product and is documented under [Artifacts](/docs/artifacts/). Browser Run is available with an explicitly configured operator-owned browser backend and documented limits; see [Browser Run](/docs/browser-run/). Standalone Containers is a separate product requiring an operator-owned Linux Broker and qualified rootful Docker Engine (not a Browser Run or Sandbox feature); see [Containers](/docs/containers/) for the runtime API, SDK, and management boundaries.

See [Products](/docs/products/) and [Compatibility](/docs/platform/compatibility/).
