import assert from "node:assert/strict";
import test from "node:test";
import { importRuntime } from "../compiled-runtime.mjs";

const { handleKvAdmin, KV_ADMIN_PATHS } = await importRuntime("kv/admin.ts");

function createFakeKvEnv() {
  const namespaces = new Map();
  const blobs = new Map();
  let blobReads = 0;

  function getNs(name) {
    let ns = namespaces.get(name);
    if (!ns) {
      ns = {
        dir: `actor-${name.replace(/[^a-z0-9]/gi, "_")}`,
        entries: new Map(),
        reserved: new Map(),
        version: 0,
      };
      namespaces.set(name, ns);
    }
    return ns;
  }

  return {
    get blobReads() {
      return blobReads;
    },
    blobs,
    SHARD: {
      idFromName(name) {
        const ns = getNs(name);
        return {
          _name: name,
          toString() {
            return ns.dir;
          },
        };
      },
      get(id) {
        const ns = getNs(id._name);
        return {
          async read(keys) {
            const now = Date.now();
            return {
              version: ns.version,
              rows: keys.map((key) => {
                const row = ns.entries.get(key);
                if (!row) return null;
                if (row.expiration !== null && row.expiration <= now)
                  return null;
                return {
                  value: row.value ? new Uint8Array(row.value) : null,
                  blob: row.blob,
                  expiration: row.expiration,
                  metadata: row.metadata,
                };
              }),
            };
          },
          async reserve(key, blob) {
            ns.reserved.set(blob, key);
          },
          async write(key, value, blob, expiration, metadata) {
            if (blob !== null) {
              assert.equal(ns.reserved.get(blob), key);
              ns.reserved.delete(blob);
            }
            ns.entries.set(key, {
              value: value ? new Uint8Array(value) : null,
              blob,
              expiration,
              metadata,
            });
            return ++ns.version;
          },
          async remove(key) {
            ns.entries.delete(key);
            return ++ns.version;
          },
          async list(prefix, after, limit) {
            const now = Date.now();
            return [...ns.entries.entries()]
              .filter(
                ([key, row]) =>
                  key > after &&
                  key.startsWith(prefix) &&
                  (row.expiration === null || row.expiration > now),
              )
              .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
              .slice(0, limit)
              .map(([key, row]) => ({
                key,
                expiration: row.expiration,
                metadata: row.metadata,
              }));
          },
          async collectAll() {},
        };
      },
    },
    BLOBS: {
      async fetch(input, init = {}) {
        const url = new URL(typeof input === "string" ? input : input.url);
        const path = url.pathname.slice(1);
        const method = init.method ?? "GET";
        if (method === "PUT") {
          const bytes = new Uint8Array(
            init.body instanceof Uint8Array
              ? init.body
              : await new Response(init.body).arrayBuffer(),
          );
          blobs.set(path, bytes);
          return new Response(null, { status: 204 });
        }
        if (method === "DELETE") {
          blobs.delete(path);
          return new Response(null, { status: 204 });
        }
        if (blobs.has(path)) {
          blobReads += 1;
          return new Response(new Uint8Array(blobs.get(path)), { status: 200 });
        }
        const prefix = `${path}/`;
        const children = [...blobs.keys()]
          .filter((key) => key.startsWith(prefix))
          .map((key) => ({ name: key.slice(prefix.length), type: "file" }));
        if (children.length > 0) {
          return Response.json(children);
        }
        return new Response(null, { status: 404 });
      },
    },
  };
}

function postJson(path, body) {
  return new Request(`http://loader-host${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

test("KV admin CRUD, metadata without blob read, special keys, bulk, export/import, and namespace delete", async () => {
  assert.equal(KV_ADMIN_PATHS.size, 11);
  const env = createFakeKvEnv();
  const ns =
    "019c0000-0000-7000-8000-000000000001:019c0000-0000-7000-8000-000000000002";

  // 1. PUT large >64 KiB binary value under a key containing '/', '..', '%', spaces, UTF-8
  const trickyKey = "dir/../%2F spaces/键";
  const large = new Uint8Array(80 * 1024);
  for (let i = 0; i < large.length; i++) large[i] = i & 0xff;
  const putRes = await handleKvAdmin(
    new Request("http://loader-host/internal/admin/kv/values/put", {
      method: "POST",
      headers: {
        "x-open-compute-kv-namespace": ns,
        "x-open-compute-kv-key-base64": Buffer.from(trickyKey, "utf8").toString(
          "base64",
        ),
        "x-open-compute-kv-expiration-ttl": "120",
        "x-open-compute-kv-metadata-base64": Buffer.from(
          JSON.stringify({ large: true }),
          "utf8",
        ).toString("base64"),
      },
      body: large,
    }),
    env,
  );
  assert.equal(putRes.status, 200);
  assert.equal(env.blobs.size, 1);

  // 2. metadata/get reads directly from SHARD without touching BLOBS!
  const readsBefore = env.blobReads;
  const metaRes = await handleKvAdmin(
    postJson("/internal/admin/kv/metadata/get", {
      namespace: ns,
      key: trickyKey,
    }),
    env,
  );
  assert.equal(metaRes.status, 200);
  assert.deepEqual(await metaRes.json(), { metadata: { large: true } });
  assert.equal(env.blobReads, readsBefore);

  // 3. values/get returns raw binary bytes + expiration header
  const getRes = await handleKvAdmin(
    postJson("/internal/admin/kv/values/get", {
      namespace: ns,
      key: trickyKey,
    }),
    env,
  );
  assert.equal(getRes.status, 200);
  assert.ok(Number(getRes.headers.get("x-open-compute-kv-expiration")) > 0);
  const gotBytes = new Uint8Array(await getRes.arrayBuffer());
  assert.deepEqual(gotBytes, large);
  assert.equal(env.blobReads, readsBefore + 1);

  // 4. bulk/put + keys pagination + bulk/get
  const bulkPutRes = await handleKvAdmin(
    postJson("/internal/admin/kv/bulk/put", {
      namespace: ns,
      items: [
        {
          key: "a:1",
          value_base64: Buffer.from("one").toString("base64"),
          metadata: { n: 1 },
        },
        {
          key: "a:2",
          value_base64: Buffer.from("two").toString("base64"),
        },
        {
          key: "..",
          value_base64: Buffer.from("bad").toString("base64"),
        },
      ],
    }),
    env,
  );
  assert.equal(bulkPutRes.status, 200);
  assert.deepEqual(await bulkPutRes.json(), {
    successful_key_count: 2,
    unsuccessful_keys: [".."],
  });

  const page1Res = await handleKvAdmin(
    postJson("/internal/admin/kv/keys", {
      namespace: ns,
      prefix: "a:",
      limit: 1,
    }),
    env,
  );
  const page1 = await page1Res.json();
  assert.equal(page1.list_complete, false);
  assert.equal(page1.keys.length, 1);
  assert.equal(page1.keys[0].name, "a:1");
  assert.deepEqual(page1.keys[0].metadata, { n: 1 });
  assert.ok(page1.cursor);

  const page2Res = await handleKvAdmin(
    postJson("/internal/admin/kv/keys", {
      namespace: ns,
      prefix: "a:",
      limit: 1,
      cursor: page1.cursor,
    }),
    env,
  );
  const page2 = await page2Res.json();
  assert.equal(page2.list_complete, true);
  assert.equal(page2.keys[0].name, "a:2");

  const bulkGetRes = await handleKvAdmin(
    postJson("/internal/admin/kv/bulk/get", {
      namespace: ns,
      keys: ["a:1", "missing", "a:2"],
    }),
    env,
  );
  const bulkGet = await bulkGetRes.json();
  assert.equal(bulkGet.entries.length, 3);
  assert.equal(
    Buffer.from(bulkGet.entries[0].value_base64, "base64").toString("utf8"),
    "one",
  );
  assert.deepEqual(bulkGet.entries[0].metadata, { n: 1 });
  assert.equal(bulkGet.entries[1], null);
  assert.equal(
    Buffer.from(bulkGet.entries[2].value_base64, "base64").toString("utf8"),
    "two",
  );

  // 5. export -> import into a fresh namespace (bypassing 60s min-TTL and skipping expired!)
  const exportedEntries = [];
  let cursor;
  for (;;) {
    const expRes = await handleKvAdmin(
      postJson("/internal/admin/kv/export", {
        namespace: ns,
        limit: 2,
        ...(cursor ? { cursor } : {}),
      }),
      env,
    );
    assert.equal(expRes.status, 200);
    const page = await expRes.json();
    exportedEntries.push(...page.entries);
    if (page.list_complete) break;
    cursor = page.cursor;
  }
  assert.equal(exportedEntries.length, 3);

  const restoredNs =
    "019c0000-0000-7000-8000-000000000001:019c0000-0000-7000-8000-000000000099";
  const shortTtlMs = Date.now() + 15_000; // < 60s, valid for restore!
  const expiredMs = Date.now() - 5_000;
  const impRes = await handleKvAdmin(
    postJson("/internal/admin/kv/import", {
      namespace: restoredNs,
      entries: [
        ...exportedEntries,
        {
          key: "short-ttl",
          value_base64: Buffer.from("still-alive").toString("base64"),
          expiration_ms: shortTtlMs,
        },
        {
          key: "already-expired",
          value_base64: Buffer.from("gone").toString("base64"),
          expiration_ms: expiredMs,
        },
      ],
    }),
    env,
  );
  assert.equal(impRes.status, 200);
  assert.deepEqual(await impRes.json(), { imported: 4, skipped_expired: 1 });

  const restoredShort = await handleKvAdmin(
    postJson("/internal/admin/kv/values/get", {
      namespace: restoredNs,
      key: "short-ttl",
    }),
    env,
  );
  assert.equal(restoredShort.status, 200);
  assert.equal(await restoredShort.text(), "still-alive");

  const restoredLarge = await handleKvAdmin(
    postJson("/internal/admin/kv/values/get", {
      namespace: restoredNs,
      key: trickyKey,
    }),
    env,
  );
  assert.deepEqual(new Uint8Array(await restoredLarge.arrayBuffer()), large);

  // 6. bulk/delete and namespace/delete clean entries & blobs
  const bulkDelRes = await handleKvAdmin(
    postJson("/internal/admin/kv/bulk/delete", {
      namespace: ns,
      keys: ["a:1", "a:2"],
    }),
    env,
  );
  assert.deepEqual(await bulkDelRes.json(), {
    successful_key_count: 2,
    unsuccessful_keys: [],
  });

  const delNsRes = await handleKvAdmin(
    postJson("/internal/admin/kv/namespace/delete", { namespace: ns }),
    env,
  );
  assert.deepEqual(await delNsRes.json(), { success: true, deleted_keys: 1 });
  const afterDel = await handleKvAdmin(
    postJson("/internal/admin/kv/values/get", {
      namespace: ns,
      key: trickyKey,
    }),
    env,
  );
  assert.equal(afterDel.status, 404);
});
