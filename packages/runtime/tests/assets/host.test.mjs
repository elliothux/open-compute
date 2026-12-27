import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { importRuntime, moduleUrl } from "../compiled-runtime.mjs";

const shared = moduleUrl(`
  export function bindingError(code) { return Object.assign(new Error(code), { stableCode: code }); }
  export function isRecord(v) { return v !== null && typeof v === "object" && !Array.isArray(v); }
  export async function resolveSnapshot(env, envelope) { return env.__resolveSnapshot(envelope); }
`);

const {
  AssetTransport,
  clearVersionAssetsCache,
  planAssetResponse,
  registerVersionAssets,
} = await importRuntime("assets/host.ts", {
  "cloudflare:workers": moduleUrl(
    "export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }",
  ),
  "../loader/shared.js": shared,
});

function sha256(content) {
  return createHash("sha256").update(content).digest("hex");
}

function makeFixture() {
  const files = {
    "/index.html": {
      body: "<h1>home</h1>",
      contentType: "text/html; charset=utf-8",
    },
    "/about.html": {
      body: "<h1>about</h1>",
      contentType: "text/html; charset=utf-8",
    },
    "/docs/index.html": {
      body: "<h1>docs</h1>",
      contentType: "text/html; charset=utf-8",
    },
    "/docs/404.html": {
      body: "docs-404",
      contentType: "text/html; charset=utf-8",
    },
    "/404.html": { body: "root-404", contentType: "text/html; charset=utf-8" },
    "/app.txt": { body: "hello", contentType: "text/plain; charset=utf-8" },
  };
  const disk = new Map();
  const entries = [];
  for (const [path, { body, contentType }] of Object.entries(files)) {
    const bytes = new TextEncoder().encode(body);
    const digest = sha256(bytes);
    disk.set(digest, bytes);
    entries.push({ path, sha256: digest, size: bytes.byteLength, contentType });
  }
  entries.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  const routing = {
    schemaVersion: 1,
    runWorkerFirst: false,
    htmlHandling: "auto-trailing-slash",
    notFoundHandling: "404-page",
    headers: [
      {
        pattern: "https://:site.example.test/*",
        operations: [
          { name: "x-site", value: ":site" },
          { name: "x-splat", value: ":splat" },
        ],
      },
      {
        pattern: "/app.txt",
        operations: [
          { name: "x-site", value: "second" },
          { name: "etag", value: null },
        ],
      },
    ],
    redirects: [
      { from: "/old/:slug", to: "/docs/:slug", status: 301 },
      { from: "/rewrite", to: "/app.txt", status: 200 },
    ],
  };
  const assets = { manifest: { schemaVersion: 1, entries }, routing };
  const fetchedUrls = [];
  const ASSETS_DISK = {
    async fetch(url, init = {}) {
      fetchedUrls.push({ url: String(url), method: init.method ?? "GET" });
      const key = new URL(url).pathname.slice(1);
      const bytes = disk.get(key);
      if (!bytes) return new Response(null, { status: 404 });
      return new Response(
        init.method === "HEAD" ? null : new Uint8Array(bytes),
        {
          status: 200,
          headers: { "content-length": String(bytes.byteLength) },
        },
      );
    },
  };
  return { assets, disk, fetchedUrls, ASSETS_DISK };
}

test("AssetTransport serves immutable content-addressed blobs directly from ASSETS_DISK", async () => {
  clearVersionAssetsCache();
  const { assets, fetchedUrls, ASSETS_DISK } = makeFixture();
  const descriptor = "a".repeat(64);
  registerVersionAssets("v1", descriptor, assets);
  const transport = new AssetTransport(
    { props: { versionId: "v1", descriptorSha256: descriptor } },
    { ASSETS_DISK },
  );

  // 1. Auto-trailing-slash HTML + ETag + 304 + HEAD + _headers placeholders
  const home = await transport.fetch(new Request("https://blog.example.test/"));
  assert.equal(home.status, 200);
  assert.equal(await home.text(), "<h1>home</h1>");
  assert.equal(home.headers.get("content-type"), "text/html; charset=utf-8");
  assert.equal(home.headers.get("x-site"), "blog");
  assert.equal(
    home.headers.get("cache-control"),
    "public, max-age=0, must-revalidate",
  );
  const etag = home.headers.get("etag");
  assert.match(etag, /^"oc-[0-9a-f]{64}"$/);

  const notModified = await transport.fetch(
    new Request("https://blog.example.test/", {
      headers: { "if-none-match": `W/${etag}` },
    }),
  );
  assert.equal(notModified.status, 304);
  assert.equal(await notModified.text(), "");
  assert.equal(fetchedUrls.length, 1);

  const head = await transport.fetch(
    new Request("https://blog.example.test/", { method: "HEAD" }),
  );
  assert.equal(head.status, 200);
  assert.equal(head.headers.get("content-length"), "13");
  assert.equal(
    head.headers.get("x-open-compute-asset-representation-length"),
    "13",
  );
  assert.equal(await head.text(), "");

  // 2. Redirects (301 with placeholder + query, 200 internal rewrite, 307 canonical HTML)
  const redir = await transport.fetch(
    new Request("https://blog.example.test/old/guide?v=2"),
  );
  assert.equal(redir.status, 301);
  assert.equal(redir.headers.get("location"), "/docs/guide?v=2");

  const rewrite = await transport.fetch(
    new Request("https://blog.example.test/rewrite", {
      headers: { range: "bytes=0-2" },
    }),
  );
  assert.equal(rewrite.status, 200);
  assert.equal(await rewrite.text(), "hello");
  assert.equal(rewrite.headers.get("x-site"), "blog, second");
  assert.equal(rewrite.headers.has("etag"), false);
  assert.equal(rewrite.headers.has("cache-control"), false);

  const htmlAlias = await transport.fetch(
    new Request("https://blog.example.test/about.html?x=1"),
  );
  assert.equal(htmlAlias.status, 307);
  assert.equal(htmlAlias.headers.get("location"), "/about?x=1");

  // 3. Nearest ancestor 404.html + method 405
  const nested404 = await transport.fetch(
    new Request("https://blog.example.test/docs/deep/missing"),
  );
  assert.equal(nested404.status, 404);
  assert.equal(await nested404.text(), "docs-404");

  const methodNotAllowed = await transport.fetch(
    new Request("https://blog.example.test/", { method: "POST" }),
  );
  assert.equal(methodNotAllowed.status, 405);
});

test("AssetTransport fails closed on missing blob or size integrity mismatch and reloads on cache miss", async () => {
  clearVersionAssetsCache();
  const { assets, disk, ASSETS_DISK } = makeFixture();
  const descriptor = "b".repeat(64);
  let snapshotReads = 0;

  const transport = new AssetTransport(
    {
      props: {
        versionId: "v2",
        descriptorSha256: descriptor,
        loaderKey: "inst/worker/v2",
        routeGeneration: 3,
      },
    },
    {
      ASSETS_DISK,
      __resolveSnapshot() {
        snapshotReads += 1;
        return { assets };
      },
    },
  );
  const ok = await transport.fetchAsset({
    url: "https://blog.example.test/app.txt",
    method: "GET",
    headers: [],
  });
  assert.equal(ok.status, 200);
  assert.equal(await ok.text(), "hello");
  assert.equal(snapshotReads, 1);

  // Tamper size on disk -> ASSET_INTEGRITY_ERROR
  const appEntry = assets.manifest.entries.find((e) => e.path === "/app.txt");
  disk.set(appEntry.sha256, new TextEncoder().encode("corrupted-longer"));
  await assert.rejects(
    () => transport.fetch(new Request("https://blog.example.test/app.txt")),
    (error) => error.stableCode === "ASSET_INTEGRITY_ERROR",
  );

  // Missing blob -> ASSET_STORAGE_UNAVAILABLE
  disk.delete(appEntry.sha256);
  await assert.rejects(
    () => transport.fetch(new Request("https://blog.example.test/app.txt")),
    (error) => error.stableCode === "ASSET_STORAGE_UNAVAILABLE",
  );
});

test("planAssetResponse handles SPA fallback and force/drop trailing slash", () => {
  const { assets } = makeFixture();
  const spa = planAssetResponse(
    assets.manifest,
    { ...assets.routing, notFoundHandling: "single-page-application" },
    new Request("https://blog.example.test/client/route"),
  );
  assert.equal(spa.status, 200);
  assert.equal(spa.entry?.path, "/index.html");

  const forced = planAssetResponse(
    assets.manifest,
    { ...assets.routing, htmlHandling: "force-trailing-slash" },
    new Request("https://blog.example.test/about"),
  );
  assert.equal(forced.status, 307);
  assert.equal(forced.headers.get("location"), "/about/");

  const dropped = planAssetResponse(
    assets.manifest,
    { ...assets.routing, htmlHandling: "drop-trailing-slash" },
    new Request("https://blog.example.test/docs/"),
  );
  assert.equal(dropped.status, 307);
  assert.equal(dropped.headers.get("location"), "/docs");
});

test("planAssetResponse performs single-pass literal placeholder substitution", () => {
  const { assets } = makeFixture();
  const routing = {
    ...assets.routing,
    redirects: [
      { from: "/users/:id/:id2", to: "/new/:id2/:id", status: 301 },
      { from: "/old/*", to: "/new/:splat", status: 301 },
      { from: "/lit/*", to: "/dest/:splat/:id", status: 301 },
    ],
  };

  const prefixCollision = planAssetResponse(
    assets.manifest,
    routing,
    new Request("https://blog.example.test/users/a/b"),
  );
  assert.equal(prefixCollision.status, 301);
  assert.equal(prefixCollision.headers.get("location"), "/new/b/a");

  const dollarSign = planAssetResponse(
    assets.manifest,
    routing,
    new Request("https://blog.example.test/old/price$$"),
  );
  assert.equal(dollarSign.status, 301);
  assert.equal(dollarSign.headers.get("location"), "/new/price$$");

  const noRescan = planAssetResponse(
    assets.manifest,
    routing,
    new Request("https://blog.example.test/lit/:id"),
  );
  assert.equal(noRescan.status, 301);
  assert.equal(noRescan.headers.get("location"), "/dest/:id/:id");
});
