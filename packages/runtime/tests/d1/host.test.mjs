import assert from "node:assert/strict";
import test from "node:test";
import {
  compileRuntime,
  importRuntime,
  moduleUrl,
} from "../compiled-runtime.mjs";

const recorded = [];
let nextBookmark = "00019b5a0001-00000001";

const { BuiltinD1Entrypoint } = await importRuntime("d1/host.ts", {
  "../bindings/json-body.js": moduleUrl(
    await compileRuntime("bindings/json-body.ts"),
  ),
  "./sql.js": moduleUrl(await compileRuntime("d1/sql.ts")),
  "../builtin/d1.js": moduleUrl(`
    export default class FakeBuiltinD1Worker {
      constructor(ctx, env) {
        this.ctx = ctx;
        this.env = env;
      }
      async query(input) {
        return this.env.__onQuery(input, this.ctx.props);
      }
      async fetch(request) {
        return this.env.__onFetch(request, this.ctx.props);
      }
    }
  `),
});

function sampleMeta(overrides = {}) {
  return {
    served_by: "workerd",
    served_by_primary: true,
    total_attempts: 1,
    timings: { sql_duration_ms: 0 },
    duration: 0,
    changes: 0,
    last_row_id: 0,
    changed_db: false,
    size_after: 4096,
    rows_read: 1,
    rows_written: 0,
    ...overrides,
  };
}

function makeEntrypoint(props) {
  const env = {
    async __onQuery(input, seenProps) {
      recorded.push({ kind: "query", input, database: seenProps?.database });
      return {
        results: input.queries.map((q) => ({
          meta: sampleMeta(),
          data: { kind: "raw", columns: ["v"], rows: [[q.params?.[0] ?? 1]] },
        })),
        ...(input.bookmark ? { bookmark: nextBookmark } : {}),
      };
    },
    async __onFetch(request, seenProps) {
      const body = await request.json();
      const bookmark = request.headers.get("x-cf-d1-session-commit-token");
      recorded.push({
        kind: "fetch",
        url: request.url,
        body,
        bookmark,
        database: seenProps?.database,
      });
      const list = Array.isArray(body) ? body : [body];
      const payload = list.map((q) => ({
        success: true,
        results: { columns: ["v"], rows: [[q.params?.[0] ?? 1]] },
        meta: sampleMeta(),
      }));
      return Response.json(payload, {
        headers: bookmark
          ? { "x-cf-d1-session-commit-token": nextBookmark }
          : {},
      });
    },
  };
  return new BuiltinD1Entrypoint({ props }, env);
}

test("BuiltinD1Entrypoint normalizes params, strips served_by, and scopes session bookmarks", async () => {
  recorded.length = 0;
  nextBookmark = "00019b5a0001-00000001";
  const dbA = makeEntrypoint({
    database: "inst-1:db-a",
    permissions: { read: true, write: true },
  });
  const dbB = makeEntrypoint({
    database: "inst-1:db-b",
    permissions: { read: true, write: true },
  });

  const rpc = await dbA.query({
    queries: [
      { sql: "SELECT ?", params: [Number.NaN] },
      { sql: "SELECT ?", params: [Number.POSITIVE_INFINITY] },
      { sql: "SELECT ?", params: [true] },
    ],
    bookmark: "first-primary",
  });
  assert.equal("served_by" in rpc.results[0].meta, false);
  assert.equal(rpc.results[0].meta.served_by_primary, true);
  assert.deepEqual(recorded.at(-1).input.queries, [
    { sql: "SELECT ?", params: [null] },
    { sql: "SELECT ?", params: [null] },
    { sql: "SELECT ?", params: [1] },
  ]);
  assert.match(rpc.bookmark, /^v1-[0-9a-f]{16}-00019b5a0001-00000001$/);

  // Resuming on the same database succeeds and unwraps the inner bookmark.
  nextBookmark = "00019b5a0001-00000002";
  const resumed = await dbA.query({
    queries: [{ sql: "SELECT 1" }],
    bookmark: rpc.bookmark,
  });
  assert.equal(recorded.at(-1).input.bookmark, "00019b5a0001-00000001");
  assert.ok(rpc.bookmark.localeCompare(resumed.bookmark) < 0);

  // Malformed and cross-database bookmarks reject with D1_SESSION_ERROR.
  await assert.rejects(
    () =>
      dbA.query({
        queries: [{ sql: "SELECT 1" }],
        bookmark: "%%%not-a-bookmark%%%",
      }),
    /D1_SESSION_ERROR/,
  );
  await assert.rejects(
    () =>
      dbB.query({
        queries: [{ sql: "SELECT 1" }],
        bookmark: rpc.bookmark,
      }),
    /D1_SESSION_ERROR/,
  );
});

test("BuiltinD1Entrypoint HTTP path matches Cloudflare dump, malformed input, and served_by stripping", async () => {
  recorded.length = 0;
  const ep = makeEntrypoint({
    database: "inst-1:db-a",
    permissions: { read: true, write: true },
  });

  const dump = await ep.fetch(
    new Request("http://d1/dump", { method: "POST" }),
  );
  assert.equal(dump.status, 400);

  const malformed = await ep.fetch(
    new Request("http://d1/query?resultsFormat=ROWS_AND_COLUMNS", {
      method: "POST",
      body: JSON.stringify([{}]),
    }),
  );
  assert.deepEqual(await malformed.json(), {
    success: false,
    error:
      "Malformed input: [{}], should be {sql: string, params?: any[]} or an array of these query objects",
  });

  const empty = await ep.fetch(
    new Request("http://d1/query", {
      method: "POST",
      body: JSON.stringify([]),
    }),
  );
  assert.deepEqual(await empty.json(), {
    success: false,
    error: "No SQL statements detected.",
  });

  const ok = await ep.fetch(
    new Request("http://d1/query?resultsFormat=ROWS_AND_COLUMNS", {
      method: "POST",
      headers: { "x-cf-d1-session-commit-token": "first-unconstrained" },
      body: JSON.stringify({ sql: "SELECT 1", params: [] }),
    }),
  );
  assert.equal(ok.status, 200);
  const json = await ok.json();
  assert.equal("served_by" in json[0].meta, false);
  assert.match(
    ok.headers.get("x-cf-d1-session-commit-token"),
    /^v1-[0-9a-f]{16}-/,
  );
});

test("BuiltinD1Entrypoint enforces read/write permissions", async () => {
  recorded.length = 0;
  const readonly = makeEntrypoint({
    database: "inst-1:db-ro",
    permissions: { read: true, write: false },
  });
  const ok = await readonly.query({ queries: [{ sql: "SELECT 1" }] });
  assert.equal(ok.results.length, 1);

  await assert.rejects(
    () =>
      readonly.query({
        queries: [{ sql: "INSERT INTO items VALUES (1)" }],
      }),
    /BINDING_PERMISSION_DENIED/,
  );

  const deniedExec = await readonly.fetch(
    new Request("http://d1/execute?resultsFormat=NONE", {
      method: "POST",
      body: JSON.stringify([{ sql: "SELECT 1" }]),
    }),
  );
  assert.equal(deniedExec.status, 403);
  assert.deepEqual(await deniedExec.json(), {
    success: false,
    error: "BINDING_PERMISSION_DENIED",
  });

  const noPerm = makeEntrypoint({
    database: "inst-1:db-none",
    permissions: { read: false, write: false },
  });
  await assert.rejects(
    () => noPerm.query({ queries: [{ sql: "SELECT 1" }] }),
    /BINDING_PERMISSION_DENIED/,
  );
});

test("BuiltinD1Entrypoint enforces optional maxResultRows, maxResultBytes, and maxDatabaseBytes limits", async () => {
  const rowLimited = makeEntrypoint({
    database: "inst-1:db-lim",
    permissions: { read: true, write: true },
    limits: { maxResultRows: 1 },
  });
  await assert.rejects(
    () =>
      rowLimited.query({
        queries: [{ sql: "SELECT 1" }, { sql: "SELECT 2" }],
      }),
    /D1_LIMIT_ERROR/,
  );

  const byteLimited = makeEntrypoint({
    database: "inst-1:db-lim",
    permissions: { read: true, write: true },
    limits: { maxResultBytes: 10 },
  });
  const byteRes = await byteLimited.fetch(
    new Request("http://d1/query", {
      method: "POST",
      body: JSON.stringify({ sql: "SELECT 1" }),
    }),
  );
  assert.equal(byteRes.status, 400);
  assert.deepEqual(await byteRes.json(), {
    success: false,
    error: "D1_LIMIT_ERROR",
  });

  const sizeLimited = makeEntrypoint({
    database: "inst-1:db-lim",
    permissions: { read: true, write: true },
    limits: { maxDatabaseBytes: 1024 },
  });
  await assert.rejects(
    () => sizeLimited.query({ queries: [{ sql: "SELECT 1" }] }),
    /D1_DATABASE_FULL/,
  );
});
