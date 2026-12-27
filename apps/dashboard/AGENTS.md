# AGENTS – Dashboard

This file applies to `apps/dashboard/**` and supplements the repository-level `AGENTS.md`.

## Product and Design

- Reproduce Cloudflare Dashboard and Local Explorer interactions only for capabilities declared as supported by OCD. Do not expose controls that the management API rejects or cannot persist.
- Build UI with Tailwind CSS v4 tokens in `src/app.css` and shared accessible primitives in `src/components/ui/*` (backed by `@base-ui/react`). Do not reintroduce `@cloudflare/kumo`, `jotai`, or WASM syntax highlighters.
- Preserve the multi-instance switcher: one account maps one-to-one to an OCD instance and its data directory. Prefix every TanStack Query key with `instanceId`, and abort in-flight queries, clear cache, and stop Live Tail on instance switch.
- Keep loading, empty, error, destructive-confirmation, and narrow-screen (390px) states usable.

## Architecture & Invariants

- Route files live flat under `src/routes/` (no `_authenticated/` wrapper; `src/routes/__root.tsx` enforces authentication and wraps authenticated views in `AppShell`).
- Shared state lives in lean `src/lib/*` modules (`operator-auth.tsx`, `query-keys.ts`, `live-tail-store.ts`, `r2-transfer.ts`, `theme-store.ts`, `i18n-store.ts`, `toast-store.ts`, `navigation-store.ts`).
- Use the generated `@open-compute/sdk` management client for JSON v4 routes, `src/lib/r2-transfer.ts` for raw binary/multipart R2 transfers, and `src/lib/operator-auth.tsx` for `/operator/session*` and `/operator/api/instances*`.
- **Hard release invariants** (enforced by `dashboard_gate.rs` and `test/check-source-policy.sh`):
  - Keep `<title>open-compute dashboard</title>` in `index.html`.
  - Never reference `localStorage`, sourcemaps, external CDNs/fonts, or WASM (`'wasm-unsafe-eval'`). Use `sessionStorage` for tab auth recovery and in-memory state for preferences.
  - Keep every file and folder name under `apps/dashboard/` lowercase kebab-case (except `AGENTS.md` and TanStack `$camelCase` route params).
  - Do not hand-edit `src/route-tree.gen.ts`.

## Validation

- Run `bun run --filter @open-compute/dashboard test`, `bun run --filter @open-compute/dashboard build`, and `bun run check:frontend` before handoff.
- Store disposable browser artifacts under `.temp/`; never commit `dist/`.
