---
title: "Operate open-compute"
description: "Configure, monitor, back up, upgrade, and recover one open-compute host."
---

One scoped `ocd run` process can own multiple explicitly registered instances. Each instance keeps its own configured data directory, SQLite authority, object authority, and supervised pinned workerd child; data directories cannot overlap.

## Daily operation

```sh
ocd instances
ocd status
ocd logs --follow
ocd restart
```

`ocd logs` prints the last 100 daemon log lines, and `--follow` keeps streaming new lines. On Linux it reads the systemd journal of the scope's unit. On macOS, launchd writes daemon output to `ocd.log` in the scope root (`~/.open-compute` or `/var/lib/open-compute`); rotation is not configured yet. On Windows, `ocd logs` reads `ocd.log` in the scope root (`%LOCALAPPDATA%\OpenCompute` or `%ProgramData%\OpenCompute`).

`ocd status` reports the selected user or system daemon's liveness. `ocd instances` reads live instance states from its control socket; when the daemon is offline, it lists explicit manifest entries as stopped. A held scope lock with an unavailable control socket is an error, not a stopped result.

Use `ocd instance start|stop|restart <id-or-name>` to change one registered instance without changing its `autostart` intent. `status` and `instances` select only the current user or explicit `--system` scope; they do not accept `--instance` or `--config`.

Instance-scoped commands require an explicit selector when more than one instance is registered. For example, open the Dashboard with `ocd --instance <id-or-name> dashboard`. See [Instances](/docs/ocd/instances/) and [Dashboard](/docs/ocd/dashboard/).

`GET /health/live` reports daemon process liveness. `GET /health/ready` reports only that the shared daemon entrance is serving — it does not aggregate instance health. Inspect an individual instance's readiness and component state with `ocd instances` or authenticated `GET /health/status` on `<instance_id>.localhost` (see [Health checks](/docs/ocd/health/)). Diagnose a failed instance check before restarting:

```sh
ocd doctor
ocd doctor --full
ocd capabilities --json
```

Bare `ocd capabilities --json` selects the sole registered instance in the current scope; if no instance (or more than one instance) is registered, pass `--config <absolute-path>` or `--instance <id-or-name>`. `doctor --full` is an explicit mutation: it performs an object-storage canary and a temporary runtime compile/start/stop check.

## Configuration and data

The default setup is user-owned at `~/.open-compute/instances/default/compute.toml` (Windows: `%LOCALAPPDATA%\OpenCompute\instances\default\compute.toml`, registered as a per-user Task Scheduler task), with explicit `[data].path` pointing to its `data` sibling. `ocd setup --system --yes` is the explicit system alternative at `/var/lib/open-compute/instances/default/compute.toml` (Windows: `%ProgramData%\OpenCompute\instances\default\compute.toml`, registered as Windows SCM service `NT SERVICE\OpenCompute`). Both register the exact config in their scope's `ocd.toml`; `instances/` is not a discovery mechanism. Root execution without `--system` is rejected. For a standalone foreground instance without OS service registration or global registry access, see [CLI portable mode](/docs/cli/#portable-mode).

Secrets are references to environment variables or owner-only files, never inline values. Local object storage is the default; S3 is an explicit alternative authority and is not a runtime fallback.

Read [platform configuration](/docs/ocd/configuration/) before exposing listeners or selecting S3. Public HTTPS routing is owned either by the shared managed [Gateway](/docs/gateway/) or by your own [external reverse proxy](/docs/gateway/external-proxy/) forwarding to the separate tenant-only `[external_ingress]` listener. Local native extensions are registered per instance and documented under [Extensions](/docs/extension/).

## Backup, upgrade, and recovery

Backups are offline, authenticated full-platform snapshots. Stop the instance, create and verify a snapshot, and rehearse restore into a fresh data directory. **Same-release snapshot restore** is distinct from receipt-managed `ocd upgrade`: restoring a snapshot always requires a verified binary of the exact same release and a brand-new data directory. See [Backup and retention](/docs/ocd/backup/) and the [incident handbook](/docs/ocd/incidents/).

### Before you upgrade (v0.4.0 → v0.4.1)

Back up each instance's persistent data root and review the [v0.4.1 release notes](https://github.com/elliothux/open-compute/blob/main/docs/releases/0.4.1.md#before-you-upgrade) before running `ocd upgrade`:

1. **Remove legacy Durable Object percentage keys:** Inspect `[durable_objects]` in each active `compute.toml` and remove `disk_high_watermark_percent` and `disk_stop_writes_percent` if present (v0.4.0 `ocd setup` writes both by default; v0.4.1 rejects them and defaults to 10 GiB degraded / 2 GiB stop free-space reserves, configurable after upgrade via `disk_degraded_free_bytes` and `disk_stop_writes_free_bytes` — see [Durable Object disk reserves](/docs/ocd/configuration/#durable-object-disk-reserves)). Removing these keys is necessary where present, **but does not make retained executable Worker Versions compatible with v0.4.1**.
2. **Retained Worker Versions blocker:** v0.4.1 updates the immutable Worker loader schema (Loader format 2 → 3). Instances without incompatible retained executable Worker Versions (for example, D1/KV data without retained legacy Worker Versions) can upgrade in place after preflight passes. With an **active** daemon, the v0.4.0 `ocd upgrade` caller rejects retained executable Worker Versions from v0.4.0 (or earlier releases such as 0.3.0 / 0.2.x) before the installed binary is replaced. With a **stopped** daemon, however, the already-released v0.4.0 caller skips target compatibility preflight: its `--dry-run` returns without replacing the binary (so it can falsely report success), and a subsequent real `ocd upgrade` can replace the binary despite incompatible retained versions (newer callers fix this, but v0.4.0 itself is unchanged). Do not treat a stopped-daemon v0.4.0 dry-run as proof of safety; keep the daemon active for preflight or run target-side verification against every registered instance before replacing the binary.
3. **If preflight refuses:** Preserve the existing installation, configuration, and data untouched — do not reset or delete old data to bypass the guard. Install v0.4.1 separately into a fresh instance, transfer application data, redeploy Workers, verify, and switch traffic. A same-host data-preserving migration flow for every older installation is planned in [R5](https://github.com/elliothux/open-compute/blob/main/docs/r5-upgrade-reliability.md) ([#159](https://github.com/elliothux/open-compute/issues/159)).

When the preconditions above are satisfied for a receipt-managed installation, preview first and then upgrade:

```sh
ocd upgrade --dry-run
ocd upgrade
```

Upgrade downloads and verifies the target, then asks that staged target binary to validate every active registered config and migrate a read-only SQLite snapshot before replacing the installed binary. It retains binary and receipt backups until restart/readiness succeeds; a normal restart failure restores the prior release. If interruption leaves a backup behind, later upgrade attempts fail closed until the operator runs `ocd upgrade --restore`.

Upgrade and uninstall operate on every explicit registration in the selected daemon scope. A missing or invalid registered config makes `ocd.toml` invalid and fails closed before binary mutation because the manifest intentionally contains no duplicate identity or data fallback. `ocd uninstall` removes the receipt-owned program after unregistering those instances and preserves config and data unless purge is explicit.

Data removal is always explicit and irreversible:

```sh
ocd purge --instance <id> --dry-run
ocd purge --instance <id> --yes
ocd --config /exact/path/config.toml purge --yes
ocd uninstall --purge --yes
```

Purge prints and validates the complete plan while the scoped daemon is offline. It rejects changed configuration, symlinks, root/home targets, hard-linked or special entries, active daemon ownership, and data roots shared or overlapping with another registered instance. Local objects live inside the instance data root and are removed with it; an S3 authority is always retained and reported for manual handling.

On Linux x86_64 sparse traffic (251 requests over ~4 hours 10 minutes under a 1 GiB cgroup limit), v0.4.1 (`workerd` R27) private dirty memory moved from 96 MiB to 101 MiB (peak 103 MiB) with no restarts, whereas v0.4.0 reached the limit and swapped ([#201](https://github.com/elliothux/open-compute/issues/201)); longer 8–16 hour soak results are not claimed. Optional browser setup is described in [Browser Run](/docs/browser-run/).
