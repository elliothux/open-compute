# Dashboard Upstream Provenance

This document records the upstream UI patterns, licenses, pinned commits, and
open-compute adaptations used in the R7 replacement of `apps/dashboard/`.

## Upstream Sources

| Upstream                             | Repository & Pinned Commit                                                                           | License           | Scope Adapted                                                                                                                        |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------- | ----------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| Cloudflare Local Explorer UI         | `cloudflare/workers-sdk` (`packages/local-explorer-ui`) @ `f6b0459f8873115869248c14c3f6e3ddee627322` | MIT OR Apache-2.0 | Data browser interaction patterns for KV, D1, R2, Durable Objects, and Workflows                                                     |
| FlareHub Web Console                 | `DejavuMoe/FlareHub` (`apps/web`) @ `fbd660c4c54140a005fc4af353e40e133738061b`                       | MIT               | Operator shell architecture: multi-instance switcher, `Cmd+K` command palette, EN/ZH i18n toggle, capability-scoped OpenAPI Explorer |
| Base UI (`@base-ui/react`)           | `mui/base-ui` (`1.8.0`)                                                                              | MIT               | Unstyled accessible dialog, alert-dialog, select, tabs, switch, popover, and menu primitives                                         |
| Tabler Icons (`@tabler/icons-react`) | `tabler/tabler-icons` (`3.46.0`)                                                                     | MIT               | Monochrome UI and product iconography                                                                                                |

## Intentional Adaptations & Local Boundaries

1. **Same-Origin Operator Session (`src/lib/operator-auth.tsx`)**:
   - Replaced FlareHub's external backend/credential store and Local Explorer's unauthenticated Miniflare proxy with OCD's same-origin session endpoints (`POST /operator/session/exchange`, `POST /operator/session`, `DELETE /operator/session`, and loopback `/operator/api/instances`).
   - Enforced `sessionStorage`-only tab session recovery and scrubbed `#login=<code>` immediately via `history.replaceState`.
   - Eliminated all `localStorage` usage across UI, theme, i18n, and navigation state to satisfy `dashboard_gate.rs` release invariants.
2. **Strict CSP & Zero WASM (`index.html`, `src/components/ui/code-viewer.tsx`)**:
   - Replaced `@wooorm/starry-night` / `vscode-oniguruma` WASM highlighting with a pure CSS/JS tokenizer so the bundle requires neither `'wasm-unsafe-eval'` nor external CDNs/fonts.
3. **Single Capability-Scoped Transport (`src/lib/management-client.ts`, `src/lib/query-keys.ts`)**:
   - Replaced Local Explorer's `/cdn-cgi/explorer/api` assumptions with `@open-compute/sdk` over `/client/v4`.
   - Prefixed every TanStack Query key with `instanceId`; instance switches cancel in-flight queries, clear cached data, and tear down active Live Tail sockets.
   - Separated raw binary/multipart R2 object transfers (`src/lib/r2-transfer.ts`) and Live Tail WebSocket streaming (`src/lib/live-tail-store.ts`) from JSON SDK calls.
4. **Build-Time OpenAPI Projection (`vite.config.ts`, `src/routes/explorer.tsx`)**:
   - Projects compact operation metadata from `openapi/open-compute-sdk.json` at build time into `virtual:openapi-catalog`, filtered at runtime by instance `capabilities`, with automatic secret redaction and explicit write confirmations.
5. **Truthful Capability Surfacing**:
   - Omitted Miniflare-only debug endpoints for Durable Objects; gated Browser Run bindings on `limits["browser.max_sessions"] > 0` and AI Search on `configuration.ai_search`.
