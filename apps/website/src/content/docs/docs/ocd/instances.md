---
title: "Instances"
description: "Register and operate isolated open-compute instances under one scoped ocd daemon."
---

One `ocd` daemon owns the selected user or system scope: its shared listeners, Gateway, scope lock, and instance registry. Each registered instance separately owns its exact `compute.toml`, `[data].path`, InstanceId, SQLite authority, object authority, credentials, cache, and supervised workerd and Provider processes.

The Cloudflare-compatible `/client/v4` wire calls this identity `account_id`. The `ocd` CLI, Dashboard, and private open-compute interfaces call it `instance_id`; they refer to the same authority.

## Registry

`<OCD_DIR>/ocd.toml` is the only managed registry. It stores no copied identity or data path:

```toml
[[instances]]
config = "instances/default/compute.toml"
autostart = true

[[instances]]
config = "/srv/open-compute/staging/compute.toml"
autostart = false
```

The daemon never scans `instances/`. Identity and data location are loaded from the exact registered configuration and its SQLite authority. Registered data roots cannot overlap.

## Create and register

The first-host workflow creates the daemon scope and its first instance:

```sh
ocd setup --yes
```

Setup always writes the local object backend. To use S3, run the interactive `ocd setup` and decline the service start, edit `[storage]` in the generated `compute.toml`, then run `ocd start`. See [object storage configuration](/docs/ocd/configuration/#storage-object-bytes). There is no migration from local to S3 after the instance has stored objects.

Create another instance through the running daemon:

```sh
ocd instance setup --name staging --yes
```

Use `--config` and `--data-dir` to choose independent absolute locations. `--autostart=false` and `--start=false` disable those defaults. To register an already initialized configuration without rewriting it:

```sh
ocd --config /srv/open-compute/staging/compute.toml instance add
```

## Operate

```sh
ocd instances
ocd instance start staging
ocd instance stop staging
ocd instance restart staging
ocd instance remove staging
```

`start`, `stop`, and `restart` do not change persisted `autostart`. `remove` stops the instance and removes only its registry entry; configuration and data remain.

Instance-scoped commands accept `--instance <id-or-name>` or an exact `--config <path>`. With neither selector, they use the sole registered instance; zero or multiple registrations require an explicit selector. Daemon commands such as `ocd start`, `stop`, `restart`, `status`, and `logs` operate on the whole selected scope.

See [Architecture and boundaries](/docs/ocd/architecture/), [Configuration](/docs/ocd/configuration/), [Dashboard](/docs/ocd/dashboard/), and the [CLI guide](/docs/cli/).

## Standalone portable instance

To run one isolated foreground instance without registering it in `ocd.toml` or installing an OS service:

```sh
ocd portable --data-dir /absolute/path/to/compute --listen 127.0.0.1:0 --lifetime-stdin
```

Portable mode binds only to loopback (`127.0.0.1:<port>` or `[::1]:<port>`), emits one JSON `ready` event on stdout (`v`, `event`, `instanceId`, `apiBaseUrl`, `origin`), rotates `<root>/run/keys/deployer.token` per launch (deleted on exit), and keeps `portable.json`, `compute.toml`, `data/`, `extensions/`, `cache/`, `run/`, and `tmp/` inside the private root. See [CLI portable mode](/docs/cli/#portable-mode) for the full contract.
