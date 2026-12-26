import assert from "node:assert/strict";
import test from "node:test";
import {
  compileRuntime,
  importRuntime,
  moduleUrl,
} from "../compiled-runtime.mjs";

const shared = moduleUrl(`
  export const INTERNAL_HEADERS = ["x-internal-fixture"];
  export function bindingError(code) {
    const error = Object.assign(new Error(code), { stableCode: code });
    error.stack = "Error: " + code;
    return error;
  }
`);
const cloudflare = moduleUrl(
  `export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }`,
);
const privateTransport = moduleUrl(
  await compileRuntime("bindings/private-transport.ts", {
    "../loader/shared.js": shared,
  }),
);
const { ScopedCacheTransport, handleCacheAdminPurge, handleCacheAdminStats } =
  await importRuntime("cache/host.ts", {
    "cloudflare:workers": cloudflare,
    "../loader/shared.js": shared,
    "../bindings/private-transport.js": privateTransport,
  });

function makeProps(overrides = {}) {
  return {
    instanceId: "inst-1",
    workerId: "worker-1",
    versionId: "ver-1",
    entrypoint: "default",
    descriptorSha256: "ab".repeat(32),
    automaticEnabled: true,
    crossVersionCache: false,
    ...overrides,
  };
}

function makeFakeCacheDir() {
  const store = new Map();
  const requests = [];
  const fetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      const ns = decodeURIComponent(
        req.headers.get("cf-cache-namespace") ?? "",
      );
      const key = `${ns}\0${req.url}`;
      requests.push({
        method: req.method,
        url: req.url,
        ns,
        headers: Object.fromEntries(req.headers.entries()),
        encodeResponseBody: init?.encodeResponseBody,
      });
      if (req.method === "PUT") {
        const body = await req.arrayBuffer();
        store.set(key, {
          status: 200,
          body: new Uint8Array(body),
          contentEncoding: req.headers.get("content-encoding"),
        });
        return new Response(null, { status: 204 });
      }
      if (req.method === "GET") {
        const hit = store.get(key);
        if (!hit) {
          return new Response(null, {
            status: 504,
            headers: { "cf-cache-status": "MISS" },
          });
        }
        const headers = new Headers({
          "cf-cache-status": "HIT",
          "cache-tag": "internal-tag",
          "x-open-compute-secret": "must-strip",
        });
        if (hit.contentEncoding) {
          headers.set("content-encoding", hit.contentEncoding);
        }
        return new Response(hit.body, { status: hit.status, headers });
      }
      if (req.method === "PURGE") {
        const deleted = store.delete(key);
        return new Response(null, { status: deleted ? 200 : 404 });
      }
      return new Response(null, { status: 405 });
    },
  };
  return { store, requests, fetcher };
}

test("ScopedCacheTransport scopes default and named Cache API namespaces per worker and strips private headers", async () => {
  const dir = makeFakeCacheDir();
  const pending = [];
  const ctx = (props) => ({
    props,
    waitUntil(p) {
      pending.push(p);
    },
  });
  const t1 = new ScopedCacheTransport(
    ctx(makeProps({ instanceId: "i-scope", workerId: "w-a", versionId: "v1" })),
    { CACHE_DIR: dir.fetcher },
  );
  const t2 = new ScopedCacheTransport(
    ctx(makeProps({ instanceId: "i-scope", workerId: "w-b", versionId: "v1" })),
    { CACHE_DIR: dir.fetcher },
  );
  const t1v2 = new ScopedCacheTransport(
    ctx(makeProps({ instanceId: "i-scope", workerId: "w-a", versionId: "v2" })),
    { CACHE_DIR: dir.fetcher },
  );

  // PUT default cache on w-a
  const putRes = await t1.fetch(
    new Request("https://cache.test/item", {
      method: "PUT",
      headers: {
        "x-open-compute-leak": "bad",
        "x-internal-fixture": "bad",
      },
      body: "hello",
    }),
  );
  assert.equal(putRes.status, 204);
  const putReq = dir.requests.find(
    (r) => r.method === "PUT" && r.url === "https://cache.test/item",
  );
  assert.equal(putReq.ns, "default:i-scope:w-a");
  assert.equal(putReq.headers["x-open-compute-leak"], undefined);
  assert.equal(putReq.headers["x-internal-fixture"], undefined);

  // Isolated from w-b
  const missB = await t2.fetch(new Request("https://cache.test/item"));
  assert.equal(missB.status, 504);

  // Shared across versions of same worker w-a
  const hitV2 = await t1v2.fetch(new Request("https://cache.test/item"));
  assert.equal(hitV2.status, 200);
  assert.equal(await hitV2.text(), "hello");

  // Named cache with Unicode URI-encoded namespace
  const namedPut = new Request("https://cache.test/item", {
    method: "PUT",
    headers: { "cf-cache-namespace": encodeURIComponent("reports:中文 /") },
    body: "named-body",
  });
  assert.equal((await t1.fetch(namedPut)).status, 204);
  const namedReq = dir.requests.find((r) => r.ns.startsWith("named:"));
  assert.equal(namedReq.ns, "named:i-scope:w-a:reports:中文 /");

  // Invalid percent-encoding rejects with CACHE_KEY_INVALID
  const badNs = new Request("https://cache.test/item", {
    method: "GET",
    headers: { "cf-cache-namespace": "%E0%A4%A" },
  });
  await assert.rejects(t1.fetch(badNs), /CACHE_KEY_INVALID/);

  // PURGE deletes and returns 200 then 404
  assert.equal(
    (
      await t1.fetch(
        new Request("https://cache.test/item", { method: "PURGE" }),
      )
    ).status,
    200,
  );
  assert.equal(
    (
      await t1.fetch(
        new Request("https://cache.test/item", { method: "PURGE" }),
      )
    ).status,
    404,
  );
  await Promise.all(pending);
});

test("automatic cache honors version vs cross-version scoping, strips private/cache-tag headers, and supports tag purge + admin routes", async () => {
  const dir = makeFakeCacheDir();
  const pending = [];
  const previousCaches = globalThis.caches;
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          const body = await res.arrayBuffer();
          const putReq = new Request(req.url, {
            method: "PUT",
            headers: {
              "cf-cache-namespace": encodeURIComponent(ns),
              ...(res.headers.get("content-encoding")
                ? { "content-encoding": res.headers.get("content-encoding") }
                : {}),
            },
            body,
          });
          await dir.fetcher.fetch(putReq);
        },
      };
    },
  };
  try {
    const propsV1 = makeProps({
      instanceId: "i-auto",
      workerId: "w-auto",
      versionId: "v1",
      crossVersionCache: false,
    });
    const propsV2 = makeProps({
      instanceId: "i-auto",
      workerId: "w-auto",
      versionId: "v2",
      crossVersionCache: false,
    });
    const ctxFor = (props) => ({
      props,
      waitUntil(p) {
        pending.push(p);
      },
    });
    const tV1 = new ScopedCacheTransport(ctxFor(propsV1), {
      CACHE_DIR: dir.fetcher,
    });
    const tV2 = new ScopedCacheTransport(ctxFor(propsV2), {
      CACHE_DIR: dir.fetcher,
    });

    const miss = await tV1.match(
      "automatic",
      undefined,
      new Request("https://auto.test/page"),
    );
    assert.equal(miss.status, "MISS");
    assert.equal(miss.response, undefined);

    await tV1.putAutomatic(
      new Request("https://auto.test/page"),
      new Response("cached-v1", {
        headers: {
          "cache-control": "max-age=60",
          "cache-tag": "gate, home",
          "content-encoding": "gzip",
          "content-length": "9",
        },
      }),
      { fenceGeneration: miss.fenceGeneration },
    );

    const hit = await tV1.match(
      "automatic",
      undefined,
      new Request("https://auto.test/page"),
    );
    assert.equal(hit.status, "HIT");
    assert.equal(hit.response.headers.get("content-encoding"), "gzip");
    assert.equal(hit.response.headers.get("cache-tag"), null);
    assert.equal(hit.response.headers.get("x-open-compute-secret"), null);
    assert.equal(await hit.response.text(), "cached-v1");

    // Different version misses when crossVersionCache is false
    const v2Miss = await tV2.match(
      "automatic",
      undefined,
      new Request("https://auto.test/page"),
    );
    assert.equal(v2Miss.status, "MISS");

    // Admin stats reflect the entry
    const statsRes = await handleCacheAdminStats(
      new Request("http://loader-host/internal/admin/cache/stats", {
        method: "POST",
        body: JSON.stringify({ instanceId: "i-auto", workerId: "w-auto" }),
      }),
      { CACHE_DIR: dir.fetcher },
    );
    assert.equal(statsRes.status, 200);
    assert.deepEqual(await statsRes.json(), {
      success: true,
      entries: 1,
      bodyBytes: 9,
    });

    // Tag purge removes the entry
    const purged = await tV1.purge({ tags: ["gate"] });
    assert.deepEqual(purged, { success: true, deleted: 1 });
    const afterPurge = await tV1.match(
      "automatic",
      undefined,
      new Request("https://auto.test/page"),
    );
    assert.equal(afterPurge.status, "MISS");

    // Admin purge by URL works directly on CacheDirectory
    await tV1.fetch(
      new Request("https://auto.test/direct", { method: "PUT", body: "x" }),
    );
    const adminPurgeRes = await handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-auto",
          workerId: "w-auto",
          targetUrl: "https://auto.test/direct",
        }),
      }),
      { CACHE_DIR: dir.fetcher },
    );
    assert.equal(adminPurgeRes.status, 200);
    assert.deepEqual(await adminPurgeRes.json(), {
      success: true,
      purged: true,
      deleted: 1,
      status: 200,
    });

    await Promise.all(pending);
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("ScopedCacheTransport validates props and rejects raw errors without leaking internals", async () => {
  const bad = new ScopedCacheTransport({ props: { invalid: true } }, {});
  await assert.rejects(
    bad.fetch(new Request("https://cache.test/key")),
    /CACHE_PROTOCOL_ERROR/,
  );
  const failing = new ScopedCacheTransport(
    { props: makeProps(), waitUntil() {} },
    {
      CACHE_DIR: {
        async fetch() {
          throw new Error("private-disk-path");
        },
      },
    },
  );
  await assert.rejects(
    failing.fetch(new Request("https://cache.test/key")),
    (error) => {
      assert.equal(error.stableCode, "CACHE_PROTOCOL_ERROR");
      assert.equal(error.message.includes("private"), false);
      return true;
    },
  );
});
