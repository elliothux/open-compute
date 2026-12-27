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
        let body = new Uint8Array(await req.arrayBuffer());
        // Native workerd CacheDirectory strips HTTP/1.1 wire headers on PUT and serves raw body on GET.
        if (ns.startsWith("_oc_idx:")) {
          const text = new TextDecoder().decode(body);
          const split = text.indexOf("\r\n\r\n");
          if (split >= 0) {
            body = new TextEncoder().encode(text.slice(split + 4));
          }
        }
        store.set(key, {
          status: 200,
          body,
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

test("cache host loads persisted index before first post-restart write so purge deletes both entries", async () => {
  const dir = makeFakeCacheDir();
  const makeModule = async () =>
    importRuntime("cache/host.ts", {
      "cloudflare:workers": cloudflare,
      "../loader/shared.js": shared,
      "../bindings/private-transport.js": privateTransport,
    });
  const pending1 = [];
  const mod1 = await makeModule();
  const t1 = new mod1.ScopedCacheTransport(
    {
      props: makeProps({ instanceId: "i-rst", workerId: "w-rst" }),
      waitUntil: (p) => pending1.push(p),
    },
    { CACHE_DIR: dir.fetcher },
  );
  await t1.fetch(
    new Request("https://rst.test/a", {
      method: "PUT",
      headers: { "content-length": "1" },
      body: "a",
    }),
  );
  await Promise.all(pending1);

  // Simulate host restart with fresh module state (empty workerIndices), keeping CACHE_DIR storage.
  const pending2 = [];
  const mod2 = await makeModule();
  const t2 = new mod2.ScopedCacheTransport(
    {
      props: makeProps({ instanceId: "i-rst", workerId: "w-rst" }),
      waitUntil: (p) => pending2.push(p),
    },
    { CACHE_DIR: dir.fetcher },
  );
  await t2.fetch(
    new Request("https://rst.test/b", {
      method: "PUT",
      headers: { "content-length": "1" },
      body: "b",
    }),
  );
  await Promise.all(pending2);

  const purged = await t2.purge({ purgeEverything: true });
  assert.deepEqual(purged, { success: true, deleted: 2 });
  assert.equal((await t2.fetch(new Request("https://rst.test/a"))).status, 504);
  assert.equal((await t2.fetch(new Request("https://rst.test/b"))).status, 504);
});

test("putAutomatic fences stale fill against concurrent purge while preserving newer fill", async () => {
  const dir = makeFakeCacheDir();
  const pending = [];
  const previousCaches = globalThis.caches;
  let releaseFirstPut;
  const firstPutPaused = new Promise((resolve) => {
    releaseFirstPut = resolve;
  });
  let firstPutEntered;
  const entered = new Promise((resolve) => {
    firstPutEntered = resolve;
  });
  let putCount = 0;

  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          putCount += 1;
          const n = putCount;
          const body = await res.arrayBuffer();
          if (n === 1) {
            firstPutEntered();
            await firstPutPaused;
          }
          await dir.fetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers: { "cf-cache-namespace": encodeURIComponent(ns) },
              body,
            }),
          );
        },
      };
    },
  };
  try {
    const t = new ScopedCacheTransport(
      {
        props: makeProps({ instanceId: "i-race", workerId: "w-race" }),
        waitUntil: (p) => pending.push(p),
      },
      { CACHE_DIR: dir.fetcher },
    );

    // Case 1: stale fill finishes after purge with no newer fill -> deleted and not indexed.
    const miss1 = await t.match(
      "automatic",
      undefined,
      new Request("https://race.test/item"),
    );
    const fill1 = t.putAutomatic(
      new Request("https://race.test/item"),
      new Response("stale-1", {
        headers: { "cache-control": "max-age=60", "content-length": "7" },
      }),
      { fenceGeneration: miss1.fenceGeneration },
    );
    await entered;
    const purgePromise = t.purge({ purgeEverything: true });
    releaseFirstPut();
    const [purgeRes] = await Promise.all([purgePromise, fill1]);
    assert.deepEqual(purgeRes, { success: true, deleted: 0 });
    await Promise.all(pending);

    const afterRace = await t.match(
      "automatic",
      undefined,
      new Request("https://race.test/item"),
    );
    assert.equal(afterRace.status, "MISS");
    const stats1 = await (
      await handleCacheAdminStats(
        new Request("http://loader-host/internal/admin/cache/stats", {
          method: "POST",
          body: JSON.stringify({ instanceId: "i-race", workerId: "w-race" }),
        }),
        { CACHE_DIR: dir.fetcher },
      )
    ).json();
    assert.equal(stats1.entries, 0);

    // Case 2: stale fill + newer fill for same key after purge -> newer fill wins and stays intact.
    putCount = 0;
    const firstPutPaused2 = new Promise((resolve) => {
      releaseFirstPut = resolve;
    });
    const entered2 = new Promise((resolve) => {
      firstPutEntered = resolve;
    });
    globalThis.caches = {
      async open(ns) {
        return {
          async put(req, res) {
            putCount += 1;
            const n = putCount;
            const body = await res.arrayBuffer();
            if (n === 1) {
              firstPutEntered();
              await firstPutPaused2;
            }
            await dir.fetcher.fetch(
              new Request(req.url, {
                method: "PUT",
                headers: { "cf-cache-namespace": encodeURIComponent(ns) },
                body,
              }),
            );
          },
        };
      },
    };
    const missStale = await t.match(
      "automatic",
      undefined,
      new Request("https://race.test/both"),
    );
    const staleFill = t.putAutomatic(
      new Request("https://race.test/both"),
      new Response("old", {
        headers: { "cache-control": "max-age=60", "content-length": "3" },
      }),
      { fenceGeneration: missStale.fenceGeneration },
    );
    await entered2;
    const purgePromise2 = t.purge({ purgeEverything: true });
    const missFresh = await t.match(
      "automatic",
      undefined,
      new Request("https://race.test/both"),
    );
    const freshFill = t.putAutomatic(
      new Request("https://race.test/both"),
      new Response("fresh", {
        headers: { "cache-control": "max-age=60", "content-length": "5" },
      }),
      { fenceGeneration: missFresh.fenceGeneration },
    );
    releaseFirstPut();
    await Promise.all([purgePromise2, staleFill, freshFill]);
    const hitFresh = await t.match(
      "automatic",
      undefined,
      new Request("https://race.test/both"),
    );
    assert.equal(hitFresh.status, "HIT");
    assert.equal(await hitFresh.response.text(), "fresh");
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("cache host tracks expiresAtMs and prunes expired entries from stats and index", async () => {
  const dir = makeFakeCacheDir();
  const pending = [];
  const t = new ScopedCacheTransport(
    {
      props: makeProps({ instanceId: "i-exp", workerId: "w-exp" }),
      waitUntil: (p) => pending.push(p),
    },
    { CACHE_DIR: dir.fetcher },
  );
  await t.fetch(
    new Request("https://exp.test/short", {
      method: "PUT",
      headers: {
        "cache-control": "max-age=0",
        "content-length": "5",
      },
      body: "short",
    }),
  );
  await t.fetch(
    new Request("https://exp.test/live", {
      method: "PUT",
      headers: {
        "cache-control": "max-age=3600",
        "content-length": "4",
      },
      body: "live",
    }),
  );
  await Promise.all(pending);

  const statsRes = await handleCacheAdminStats(
    new Request("http://loader-host/internal/admin/cache/stats", {
      method: "POST",
      body: JSON.stringify({ instanceId: "i-exp", workerId: "w-exp" }),
    }),
    { CACHE_DIR: dir.fetcher },
  );
  assert.deepEqual(await statsRes.json(), {
    success: true,
    entries: 1,
    bodyBytes: 4,
  });
});

test("two independent ScopedCacheTransport hosts sharing CACHE_DIR do not clobber each other's index", async () => {
  const dir = makeFakeCacheDir();
  const { ScopedCacheTransport: ScopedCacheTransportB } = await importRuntime(
    "cache/host.ts",
    {
      "cloudflare:workers": cloudflare,
      "../loader/shared.js": shared,
      "../bindings/private-transport.js": privateTransport,
    },
  );
  const pending = [];
  const makeHost = (Ctor) =>
    new Ctor(
      {
        props: makeProps({ instanceId: "i-dual", workerId: "w-dual" }),
        waitUntil: (p) => pending.push(p),
      },
      { CACHE_DIR: dir.fetcher },
    );
  const hostA = makeHost(ScopedCacheTransport);
  const hostB = makeHost(ScopedCacheTransportB);

  const put = (host, path) =>
    host.fetch(
      new Request(`https://dual.test${path}`, {
        method: "PUT",
        headers: { "cache-control": "max-age=60", "content-length": "2" },
        body: "ok",
      }),
    );

  await put(hostA, "/a");
  await Promise.all(pending.splice(0));
  await put(hostB, "/b");
  await Promise.all(pending.splice(0));
  await put(hostA, "/c");
  await Promise.all(pending.splice(0));

  const purged = await hostA.purge({ purgeEverything: true });
  assert.equal(purged.deleted, 3);
  for (const path of ["/a", "/b", "/c"]) {
    const res = await hostB.match(
      "default",
      undefined,
      new Request(`https://dual.test${path}`),
    );
    assert.equal(res.status, "MISS", `expected ${path} to be purged`);
  }
});

test("two purges with a queued replacement fill still delete the earlier stale automatic fill", async () => {
  const dir = makeFakeCacheDir();
  const t = new ScopedCacheTransport(
    {
      props: makeProps({ instanceId: "i-two-purge", workerId: "w-two-purge" }),
      waitUntil: () => {},
    },
    { CACHE_DIR: dir.fetcher },
  );
  let putCalls = 0;
  const firstEntered = Promise.withResolvers();
  const releaseFirst = Promise.withResolvers();
  const previousCaches = globalThis.caches;
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          putCalls += 1;
          const bytes = new Uint8Array(await res.arrayBuffer());
          if (putCalls === 1) {
            firstEntered.resolve();
            await releaseFirst.promise;
          }
          await dir.fetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers: { "cf-cache-namespace": encodeURIComponent(ns) },
              body: bytes,
            }),
          );
        },
      };
    },
  };
  try {
    const url = "https://race.test/two-purges";
    const miss1 = await t.match("automatic", undefined, new Request(url));
    const fill1 = t.putAutomatic(
      new Request(url),
      new Response("stale-1", {
        headers: { "cache-control": "max-age=60", "content-length": "7" },
      }),
      { fenceGeneration: miss1.fenceGeneration },
    );
    await firstEntered.promise;

    const purge1 = t.purge({ purgeEverything: true });
    const miss2 = await t.match("automatic", undefined, new Request(url));
    const fill2 = t.putAutomatic(
      new Request(url),
      new Response("queued-2", {
        headers: { "cache-control": "max-age=60", "content-length": "8" },
      }),
      { fenceGeneration: miss2.fenceGeneration },
    );
    const purge2 = t.purge({ purgeEverything: true });

    releaseFirst.resolve();
    await Promise.all([purge1, purge2, fill1, fill2]);

    assert.equal(putCalls, 1);
    const after = await t.match("automatic", undefined, new Request(url));
    assert.equal(after.status, "MISS");
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("purge waits for in-flight putAutomatic to settle and surfaces failed compensating deletes", async () => {
  const dir = makeFakeCacheDir();
  const previousCaches = globalThis.caches;
  let failPurge = false;
  const wrappedFetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      if (req.method === "PURGE" && failPurge) {
        return new Response(null, { status: 500 });
      }
      return dir.fetcher.fetch(input, init);
    },
  };
  let entered = Promise.withResolvers();
  let releasePut = Promise.withResolvers();
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          const bytes = new Uint8Array(await res.arrayBuffer());
          entered.resolve();
          await releasePut.promise;
          await wrappedFetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers: { "cf-cache-namespace": encodeURIComponent(ns) },
              body: bytes,
            }),
          );
        },
      };
    },
  };
  try {
    const t = new ScopedCacheTransport(
      {
        props: makeProps({ instanceId: "i-wait", workerId: "w-wait" }),
        waitUntil: () => {},
      },
      { CACHE_DIR: wrappedFetcher },
    );
    const url = "https://wait.test/item";

    // Case 1: purge must wait until the in-flight put settles and deletes the stale entry.
    const miss1 = await t.match("automatic", undefined, new Request(url));
    const fill1 = t.putAutomatic(
      new Request(url),
      new Response("stale-1", {
        headers: { "cache-control": "max-age=60", "content-length": "7" },
      }),
      { fenceGeneration: miss1.fenceGeneration },
    );
    await entered.promise;

    let purgeResolved = false;
    const purgePromise = t.purge({ purgeEverything: true }).then((res) => {
      purgeResolved = true;
      return res;
    });
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(
      purgeResolved,
      false,
      "purge must not resolve before in-flight putAutomatic settles",
    );

    releasePut.resolve();
    await Promise.all([purgePromise, fill1]);
    assert.equal(purgeResolved, true);
    const afterOk = await t.match("automatic", undefined, new Request(url));
    assert.equal(afterOk.status, "MISS");

    // Case 2: failed compensating delete surfaces to both putAutomatic and purge callers.
    entered = Promise.withResolvers();
    releasePut = Promise.withResolvers();
    failPurge = true;
    const miss2 = await t.match("automatic", undefined, new Request(url));
    const fill2 = t.putAutomatic(
      new Request(url),
      new Response("stale-2", {
        headers: { "cache-control": "max-age=60", "content-length": "7" },
      }),
      { fenceGeneration: miss2.fenceGeneration },
    );
    await entered.promise;
    const failingPurge = t.purge({ purgeEverything: true });
    releasePut.resolve();
    await assert.rejects(() => fill2, /CACHE_UNAVAILABLE/);
    await assert.rejects(() => failingPurge, /CACHE_UNAVAILABLE/);

    // Case 3: admin purge HTTP route returns 503 instead of reporting success.
    entered = Promise.withResolvers();
    releasePut = Promise.withResolvers();
    const miss3 = await t.match("automatic", undefined, new Request(url));
    const fill3 = t.putAutomatic(
      new Request(url),
      new Response("stale-3", {
        headers: { "cache-control": "max-age=60", "content-length": "7" },
      }),
      { fenceGeneration: miss3.fenceGeneration },
    );
    await entered.promise;
    const adminPurgePromise = handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-wait",
          workerId: "w-wait",
          purgeEverything: true,
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    releasePut.resolve();
    await assert.rejects(() => fill3, /CACHE_UNAVAILABLE/);
    const adminRes = await adminPurgePromise;
    assert.equal(adminRes.status, 503);
    assert.deepEqual(await adminRes.json(), {
      success: false,
      error: "CACHE_UNAVAILABLE",
    });
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("cache purge retains failed compensating delete across retry even when index persist fails", async () => {
  const dir = makeFakeCacheDir();
  const previousCaches = globalThis.caches;
  let failPurge = false;
  let failIndexPut = false;
  const wrappedFetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      const ns = decodeURIComponent(
        req.headers.get("cf-cache-namespace") ?? "",
      );
      if (req.method === "PURGE" && failPurge) {
        return new Response(null, { status: 500 });
      }
      if (req.method === "PUT" && ns.startsWith("_oc_idx:") && failIndexPut) {
        return new Response(null, { status: 500 });
      }
      return dir.fetcher.fetch(input, init);
    },
  };
  const entered = Promise.withResolvers();
  const releasePut = Promise.withResolvers();
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          const bytes = new Uint8Array(await res.arrayBuffer());
          entered.resolve();
          await releasePut.promise;
          await wrappedFetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers: { "cf-cache-namespace": encodeURIComponent(ns) },
              body: bytes,
            }),
          );
        },
      };
    },
  };
  try {
    const t = new ScopedCacheTransport(
      {
        props: makeProps({ instanceId: "i-ret-comp", workerId: "w-ret-comp" }),
        waitUntil: () => {},
      },
      { CACHE_DIR: wrappedFetcher },
    );
    const url = "https://retry.test/compensating";
    const miss = await t.match("automatic", undefined, new Request(url));
    const fill = t.putAutomatic(
      new Request(url),
      new Response("stale", {
        headers: { "cache-control": "max-age=60", "content-length": "5" },
      }),
      { fenceGeneration: miss.fenceGeneration },
    );
    await entered.promise;

    failPurge = true;
    failIndexPut = true;
    const firstPurgePromise = handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-ret-comp",
          workerId: "w-ret-comp",
          purgeEverything: true,
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    releasePut.resolve();
    await assert.rejects(() => fill, /CACHE_UNAVAILABLE/);
    const firstPurgeRes = await firstPurgePromise;
    assert.equal(firstPurgeRes.status, 503);

    failPurge = false;
    failIndexPut = false;
    const retryRes = await handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-ret-comp",
          workerId: "w-ret-comp",
          purgeEverything: true,
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    assert.equal(retryRes.status, 200);
    assert.deepEqual(await retryRes.json(), { success: true, deleted: 1 });
    const after = await t.match("automatic", undefined, new Request(url));
    assert.equal(after.status, "MISS");
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("cache purge retains indexed entry when native PURGE returns 500 and deletes it on retry", async () => {
  const dir = makeFakeCacheDir();
  const pending = [];
  let failPurge = false;
  const wrappedFetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      if (req.method === "PURGE" && failPurge) {
        return new Response(null, { status: 500 });
      }
      return dir.fetcher.fetch(input, init);
    },
  };
  const t = new ScopedCacheTransport(
    {
      props: makeProps({ instanceId: "i-ret-idx", workerId: "w-ret-idx" }),
      waitUntil: (p) => pending.push(p),
    },
    { CACHE_DIR: wrappedFetcher },
  );
  const url = "https://retry.test/indexed";
  assert.equal(
    (
      await t.fetch(
        new Request(url, {
          method: "PUT",
          headers: { "cache-control": "max-age=60", "content-length": "4" },
          body: "data",
        }),
      )
    ).status,
    204,
  );
  await Promise.all(pending);

  failPurge = true;
  await assert.rejects(
    () => t.purge({ purgeEverything: true }),
    /CACHE_UNAVAILABLE/,
  );
  const firstHttpRes = await handleCacheAdminPurge(
    new Request("http://loader-host/internal/admin/cache/purge", {
      method: "POST",
      body: JSON.stringify({
        instanceId: "i-ret-idx",
        workerId: "w-ret-idx",
        purgeEverything: true,
      }),
    }),
    { CACHE_DIR: wrappedFetcher },
  );
  assert.equal(firstHttpRes.status, 503);

  failPurge = false;
  const retryRes = await handleCacheAdminPurge(
    new Request("http://loader-host/internal/admin/cache/purge", {
      method: "POST",
      body: JSON.stringify({
        instanceId: "i-ret-idx",
        workerId: "w-ret-idx",
        purgeEverything: true,
      }),
    }),
    { CACHE_DIR: wrappedFetcher },
  );
  assert.equal(retryRes.status, 200);
  assert.deepEqual(await retryRes.json(), { success: true, deleted: 1 });
  const after = await t.match("default", undefined, new Request(url));
  assert.equal(after.status, "MISS");
});

test("tag purge overrides stale persisted tags with pending cleanup tags across failed compensating delete and index PUT", async () => {
  const dir = makeFakeCacheDir();
  const previousCaches = globalThis.caches;
  let failPurge = false;
  let failIndexPut = false;
  let pauseSecondPut = false;
  const wrappedFetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      const ns = decodeURIComponent(
        req.headers.get("cf-cache-namespace") ?? "",
      );
      if (req.method === "PURGE" && failPurge) {
        return new Response(null, { status: 500 });
      }
      if (req.method === "PUT" && ns.startsWith("_oc_idx:") && failIndexPut) {
        return new Response(null, { status: 500 });
      }
      return dir.fetcher.fetch(input, init);
    },
  };
  const entered = Promise.withResolvers();
  const releasePut = Promise.withResolvers();
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          const bytes = new Uint8Array(await res.arrayBuffer());
          if (pauseSecondPut) {
            entered.resolve();
            await releasePut.promise;
          }
          await wrappedFetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers: { "cf-cache-namespace": encodeURIComponent(ns) },
              body: bytes,
            }),
          );
        },
      };
    },
  };
  try {
    const t = new ScopedCacheTransport(
      {
        props: makeProps({ instanceId: "i-tag-ovr", workerId: "w-tag-ovr" }),
        waitUntil: () => {},
      },
      { CACHE_DIR: wrappedFetcher },
    );
    const url = "https://tags.test/item";

    const miss1 = await t.match("automatic", undefined, new Request(url));
    const miss2 = await t.match("automatic", undefined, new Request(url));
    assert.equal(miss1.status, "MISS");
    assert.equal(miss2.status, "MISS");

    // First fill tagged "old" is persisted to the index.
    await t.putAutomatic(
      new Request(url),
      new Response("old-body", {
        headers: {
          "cache-control": "max-age=60",
          "cache-tag": "old",
          "content-length": "8",
        },
      }),
      { fenceGeneration: miss1.fenceGeneration },
    );

    // Second fill tagged "new" overlaps tag purge "new" while compensating delete and index PUT fail 500.
    pauseSecondPut = true;
    const fill2 = t.putAutomatic(
      new Request(url),
      new Response("new-body", {
        headers: {
          "cache-control": "max-age=60",
          "cache-tag": "new",
          "content-length": "8",
        },
      }),
      { fenceGeneration: miss2.fenceGeneration },
    );
    await entered.promise;

    failPurge = true;
    failIndexPut = true;
    const firstPurgePromise = handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-tag-ovr",
          workerId: "w-tag-ovr",
          tags: ["new"],
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    releasePut.resolve();
    await assert.rejects(() => fill2, /CACHE_UNAVAILABLE/);
    const firstPurgeRes = await firstPurgePromise;
    assert.equal(firstPurgeRes.status, 503);

    // Clear failures and retry tag purge "new" -> must delete the entry and miss immediately.
    failPurge = false;
    failIndexPut = false;
    const retryRes = await handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId: "i-tag-ovr",
          workerId: "w-tag-ovr",
          tags: ["new"],
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    assert.equal(retryRes.status, 200);
    assert.deepEqual(await retryRes.json(), { success: true, deleted: 1 });
    const after = await t.match("automatic", undefined, new Request(url));
    assert.equal(after.status, "MISS");
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("ordinary automatic fill retains entry for overlapping purgeEverything when index PUT returns 500 or throws", async () => {
  const previousCaches = globalThis.caches;
  try {
    for (const mode of ["http-500", "throw"]) {
      const dir = makeFakeCacheDir();
      const indexPutEntered = Promise.withResolvers();
      const releaseIndexPut = Promise.withResolvers();
      let intercepted = false;
      const wrappedFetcher = {
        async fetch(input, init) {
          const req =
            input instanceof Request ? input : new Request(input, init);
          const ns = decodeURIComponent(
            req.headers.get("cf-cache-namespace") ?? "",
          );
          if (
            req.method === "PUT" &&
            ns.startsWith("_oc_idx:") &&
            !intercepted
          ) {
            intercepted = true;
            indexPutEntered.resolve();
            await releaseIndexPut.promise;
            if (mode === "http-500") {
              return new Response(null, { status: 500 });
            }
            throw new Error("simulated index PUT failure");
          }
          return dir.fetcher.fetch(input, init);
        },
      };
      globalThis.caches = {
        async open(ns) {
          return {
            async put(req, res) {
              const bytes = new Uint8Array(await res.arrayBuffer());
              await wrappedFetcher.fetch(
                new Request(req.url, {
                  method: "PUT",
                  headers: { "cf-cache-namespace": encodeURIComponent(ns) },
                  body: bytes,
                }),
              );
            },
          };
        },
      };
      const instanceId = `i-ord-${mode}`;
      const workerId = `w-ord-${mode}`;
      const t = new ScopedCacheTransport(
        {
          props: makeProps({ instanceId, workerId }),
          waitUntil: () => {},
        },
        { CACHE_DIR: wrappedFetcher },
      );
      const url = `https://ord.test/${mode}`;
      const miss = await t.match("automatic", undefined, new Request(url));
      const fill = t.putAutomatic(
        new Request(url),
        new Response("ordinary-body", {
          headers: { "cache-control": "max-age=60", "content-length": "13" },
        }),
        { fenceGeneration: miss.fenceGeneration },
      );
      await indexPutEntered.promise;

      const purgePromise = handleCacheAdminPurge(
        new Request("http://loader-host/internal/admin/cache/purge", {
          method: "POST",
          body: JSON.stringify({
            instanceId,
            workerId,
            purgeEverything: true,
          }),
        }),
        { CACHE_DIR: wrappedFetcher },
      );
      releaseIndexPut.resolve();
      await fill;
      const purgeRes = await purgePromise;
      assert.equal(purgeRes.status, 200, `mode=${mode}`);
      assert.deepEqual(
        await purgeRes.json(),
        { success: true, deleted: 1 },
        `mode=${mode}`,
      );
      const after = await t.match("automatic", undefined, new Request(url));
      assert.equal(after.status, "MISS", `mode=${mode}`);
    }
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});

test("queued short-TTL automatic replacement computes inventory expiry after native put and stays purgeable", async () => {
  const previousCaches = globalThis.caches;
  const nativeStore = new Map();
  const firstPutEntered = Promise.withResolvers();
  const inventoryEntered = Promise.withResolvers();
  const releaseInventory = Promise.withResolvers();
  let putCount = 0;
  let interceptSecondInventory = false;
  const wrappedFetcher = {
    async fetch(input, init) {
      const req = input instanceof Request ? input : new Request(input, init);
      const ns = decodeURIComponent(
        req.headers.get("cf-cache-namespace") ?? "",
      );
      const key = `${ns}\0${req.url}`;
      if (
        (req.method === "PUT" || req.method === "PURGE") &&
        ns.startsWith("_oc_idx:") &&
        interceptSecondInventory
      ) {
        interceptSecondInventory = false;
        inventoryEntered.resolve();
        await releaseInventory.promise;
      }
      if (req.method === "PUT") {
        let body = new Uint8Array(await req.arrayBuffer());
        let expiresAtMs;
        if (ns.startsWith("_oc_idx:")) {
          const text = new TextDecoder().decode(body);
          const split = text.indexOf("\r\n\r\n");
          if (split >= 0) {
            body = new TextEncoder().encode(text.slice(split + 4));
          }
        } else {
          // Match workerd semantics: compute relative TTL expiry at native PUT time.
          const cc = req.headers.get("cache-control") ?? "";
          const maxAge = /(?:^|,)\s*max-age\s*=\s*"?([0-9]+)"?/i.exec(cc);
          if (maxAge) {
            expiresAtMs = Date.now() + Number(maxAge[1]) * 1000;
          }
        }
        nativeStore.set(key, { status: 200, body, expiresAtMs });
        return new Response(null, { status: 204 });
      }
      if (req.method === "GET") {
        const hit = nativeStore.get(key);
        if (
          !hit ||
          (hit.expiresAtMs !== undefined && hit.expiresAtMs <= Date.now())
        ) {
          if (hit) nativeStore.delete(key);
          return new Response(null, {
            status: 504,
            headers: { "cf-cache-status": "MISS" },
          });
        }
        return new Response(hit.body, {
          status: hit.status,
          headers: { "cf-cache-status": "HIT" },
        });
      }
      if (req.method === "PURGE") {
        const deleted = nativeStore.delete(key);
        return new Response(null, { status: deleted ? 200 : 404 });
      }
      return new Response(null, { status: 405 });
    },
  };
  globalThis.caches = {
    async open(ns) {
      return {
        async put(req, res) {
          putCount += 1;
          const current = putCount;
          const bytes = new Uint8Array(await res.arrayBuffer());
          const headers = new Headers({
            "cf-cache-namespace": encodeURIComponent(ns),
          });
          const cacheControl = res.headers.get("cache-control");
          if (cacheControl) headers.set("cache-control", cacheControl);
          if (current === 1) {
            firstPutEntered.resolve();
            await new Promise((resolve) => setTimeout(resolve, 1200));
          } else if (current === 2) {
            interceptSecondInventory = true;
          }
          await wrappedFetcher.fetch(
            new Request(req.url, {
              method: "PUT",
              headers,
              body: bytes,
            }),
          );
        },
      };
    },
  };
  try {
    const instanceId = "i-queued-ttl";
    const workerId = "w-queued-ttl";
    const t = new ScopedCacheTransport(
      {
        props: makeProps({ instanceId, workerId }),
        waitUntil: () => {},
      },
      { CACHE_DIR: wrappedFetcher },
    );
    const url = "https://queued-ttl.test/item";
    const miss1 = await t.match("automatic", undefined, new Request(url));
    const miss2 = await t.match("automatic", undefined, new Request(url));
    assert.equal(miss1.status, "MISS");
    assert.equal(miss2.status, "MISS");

    const fill1 = t.putAutomatic(
      new Request(url),
      new Response("slow-body", {
        headers: { "cache-control": "max-age=60", "content-length": "9" },
      }),
      { fenceGeneration: miss1.fenceGeneration },
    );
    await firstPutEntered.promise;

    // Queue short-TTL replacement while fill1 is still in flight (~1.2s).
    const fill2 = t.putAutomatic(
      new Request(url),
      new Response("fast-body", {
        headers: { "cache-control": "max-age=1", "content-length": "9" },
      }),
      { fenceGeneration: miss2.fenceGeneration },
    );

    await inventoryEntered.promise;
    const purgePromise = handleCacheAdminPurge(
      new Request("http://loader-host/internal/admin/cache/purge", {
        method: "POST",
        body: JSON.stringify({
          instanceId,
          workerId,
          purgeEverything: true,
        }),
      }),
      { CACHE_DIR: wrappedFetcher },
    );
    releaseInventory.resolve();
    await Promise.all([fill1, fill2]);
    const purgeRes = await purgePromise;
    assert.equal(purgeRes.status, 200);
    assert.deepEqual(await purgeRes.json(), { success: true, deleted: 1 });
    const after = await t.match("automatic", undefined, new Request(url));
    assert.equal(after.status, "MISS");
  } finally {
    if (previousCaches === undefined) delete globalThis.caches;
    else globalThis.caches = previousCaches;
  }
});
