---
title: "Disk pressure"
---

Trigger: authenticated instance `GET /health/status` (on `<instance_id>.localhost`) reports readiness reason `DISK_SOFT_LIMIT` or `DISK_HARD_LIMIT`, `platform_disk_emergency_headroom_bytes` is near zero, or a mutation returns `storage_pressure`/507. Blast radius is anything that can grow local state: Worker, KV, D1, DO, object staging, and snapshots. With the Local object backend, objects are always under `<data.path>/objects` on the instance data filesystem.

Read-only diagnosis:

```sh
ocd instances
/opt/open-compute/ocd --config /var/lib/open-compute/instances/default/compute.toml doctor --json
/usr/bin/df -k /var/lib/open-compute
# Local objects are under the selected instance data path.
```

Allowed mutations are only delete/GC of known owners, exact snapshot delete, and growing the affected filesystem. Stop large uploads first. Expect new writes to fail closed under hard pressure while reads, doctor, and emergency cleanup stay bounded. Unidentifiable file owner, read-only filesystem, SQLite I/O error, or zero emergency headroom are stop conditions. Do not delete DB, WAL, DO, Local object envelopes, multipart journals, marker files, or lock files. Rollback is reversing a capacity-policy change, not restoring deleted tenant data. Verification: both applicable filesystems have recovered headroom, doctor passes, 507 is gone, and staging/reservation is back to steady state.
