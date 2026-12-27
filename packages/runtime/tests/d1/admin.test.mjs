import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import {
  compileRuntime,
  importRuntime,
  moduleUrl,
} from "../compiled-runtime.mjs";

const d1SqlUrl = moduleUrl(await compileRuntime("d1/sql.ts"));
const { D1_ADMIN_PATHS, handleD1Admin } = await importRuntime("d1/admin.ts", {
  "./sql.js": d1SqlUrl,
});
const { BuiltinD1Entrypoint } = await importRuntime("d1/host.ts", {
  "../bindings/json-body.js": moduleUrl(
    await compileRuntime("bindings/json-body.ts"),
  ),
  "./sql.js": d1SqlUrl,
  "../builtin/d1.js": moduleUrl(`
    export default class FakeBuiltinD1Worker {
      constructor(ctx, env) { this.ctx = ctx; this.env = env; }
      async query(input) { return this.env.__onQuery(input, this.ctx.props); }
      async fetch(request) { return this.env.__onFetch(request, this.ctx.props); }
    }
  `),
});

function createSqliteD1Env() {
  const databases = new Map();
  const calls = [];
  let hooks = {};
  function getDb(name) {
    let db = databases.get(name);
    if (!db) {
      db = new DatabaseSync(":memory:");
      databases.set(name, db);
    }
    return db;
  }
  return {
    calls,
    getDb,
    setHooks(next) {
      hooks = next;
    },
    DATABASE: {
      idFromName(name) {
        return { _name: name };
      },
      get(id) {
        return {
          async run(queries) {
            calls.push({ op: "run", database: id._name, queries });
            if (hooks.beforeRun) await hooks.beforeRun(id._name, queries);
            const db = getDb(id._name);
            const results = [];
            for (const q of queries) {
              const stmt = db.prepare(q.sql);
              const params = (q.params ?? []).map((p) =>
                Array.isArray(p) ? new Uint8Array(p) : p,
              );
              const sqlUpper = q.sql.trim().toUpperCase();
              const isQuery =
                sqlUpper.startsWith("SELECT") ||
                sqlUpper.startsWith("PRAGMA TABLE_INFO");
              if (isQuery) {
                const cols = stmt.columns().map((c) => c.name);
                stmt.setReturnArrays(true);
                const rawRows = stmt.all(...params);
                const rows = rawRows.map((row) =>
                  row.map((cell) =>
                    cell instanceof Uint8Array ? [...cell] : cell,
                  ),
                );
                results.push({
                  columns: cols,
                  rows,
                  meta: {
                    served_by: "workerd",
                    duration: 0.1,
                    size_after: 4096,
                    rows_read: rows.length,
                    rows_written: 0,
                    last_row_id: 0,
                    changed_db: false,
                    changes: 0,
                  },
                });
              } else {
                stmt.setReadBigInts(true);
                const info = stmt.run(...params);
                results.push({
                  columns: [],
                  rows: [],
                  meta: {
                    served_by: "workerd",
                    duration: 0.1,
                    size_after: 4096,
                    rows_read: 0,
                    rows_written: Number(info.changes ?? 0),
                    last_row_id: Number(info.lastInsertRowid ?? 0),
                    changed_db: Number(info.changes ?? 0) > 0,
                    changes: Number(info.changes ?? 0),
                  },
                });
              }
            }
            return { results };
          },
          async dump() {
            throw new Error("db.dump must not be called by lossless exporter");
          },
        };
      },
    },
  };
}

function createFakeD1Env() {
  const calls = [];
  const schemaRows = [
    [
      "table",
      "items",
      "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)",
    ],
    [
      "table",
      "child",
      "CREATE TABLE child (id INTEGER PRIMARY KEY, p INTEGER REFERENCES items(id))",
    ],
    [
      "index",
      "idx_items_label",
      "CREATE INDEX idx_items_label ON items(label)",
    ],
    ["index", "sqlite_autoindex_x_1", null],
    [
      "trigger",
      "trg_child",
      "CREATE TRIGGER trg_child AFTER INSERT ON child BEGIN SELECT 1; END",
    ],
    ["view", "v_items", "CREATE VIEW v_items AS SELECT * FROM items"],
    ["table", "sqlite_sequence", "CREATE TABLE sqlite_sequence(name,seq)"],
  ];
  let failOnSql = null;
  let dumpStatements = [
    "PRAGMA defer_foreign_keys=TRUE;",
    "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);",
    'INSERT INTO "items" ("id","label") VALUES(1,\'alpha\');',
  ];

  const env = {
    calls,
    setFailOnSql(fn) {
      failOnSql = fn;
    },
    setDumpStatements(list) {
      dumpStatements = list;
    },
    DATABASE: {
      idFromName(name) {
        return { _name: name };
      },
      get(id) {
        return {
          async run(queries, bookmarked) {
            calls.push({ op: "run", database: id._name, queries, bookmarked });
            const results = queries.map((q) => {
              if (failOnSql) {
                const err = failOnSql(q.sql);
                if (err) throw err;
              }
              if (q.sql.includes("SELECT type, name, sql FROM sqlite_schema")) {
                return {
                  columns: ["type", "name", "sql"],
                  rows: schemaRows,
                  meta: {
                    served_by: "workerd",
                    duration: 0.1,
                    size_after: 12288,
                    rows_read: schemaRows.length,
                    rows_written: 0,
                    last_row_id: 0,
                    changed_db: false,
                    changes: 0,
                    served_by_primary: true,
                    timings: { sql_duration_ms: 0.1 },
                    total_attempts: 1,
                  },
                };
              }
              if (q.sql.includes("SELECT count(*) AS num_tables")) {
                return {
                  columns: ["num_tables"],
                  rows: [[2]],
                  meta: {
                    served_by: "workerd",
                    duration: 0.2,
                    size_after: 16384,
                    rows_read: 2,
                    rows_written: 0,
                    last_row_id: 0,
                    changed_db: false,
                    changes: 0,
                    served_by_primary: true,
                    timings: { sql_duration_ms: 0.2 },
                    total_attempts: 1,
                  },
                };
              }
              return {
                columns: ["val"],
                rows: [[q.params?.[0] ?? "ok"]],
                meta: {
                  served_by: "workerd",
                  duration: 0.5,
                  size_after: 8192,
                  rows_read: 1,
                  rows_written: 1,
                  last_row_id: 7,
                  changed_db: true,
                  changes: 1,
                  served_by_primary: true,
                  timings: { sql_duration_ms: 0.5 },
                  total_attempts: 1,
                },
              };
            });
            return { results };
          },
          async dump(noSchema, noData, ...tables) {
            calls.push({
              op: "dump",
              database: id._name,
              noSchema,
              noData,
              tables,
            });
            return dumpStatements;
          },
        };
      },
    },
  };
  return env;
}

test("D1 admin query and raw split multi-statement SQL and strip served_by", async () => {
  const env = createFakeD1Env();
  assert.equal(D1_ADMIN_PATHS.size, 7);

  const res = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        statements: [
          {
            sql: "CREATE TABLE a(id INT); INSERT INTO a VALUES (1); DROP TABLE a",
          },
          { sql: "SELECT ?", params: [true] },
        ],
      }),
    }),
    env,
  );
  assert.equal(res.status, 200);
  const body = await res.json();
  assert.equal(body.results.length, 4);
  assert.equal("served_by" in body.results[0].meta, false);
  assert.deepEqual(body.results[3].rows, [[1]]);
  assert.equal(env.calls.length, 1);
  assert.equal(env.calls[0].queries.length, 4);

  const raw = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/raw", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        statements: [{ sql: "SELECT ?", params: [[1, 2, 3]] }],
      }),
    }),
    env,
  );
  assert.equal(raw.status, 200);
  const rawBody = await raw.json();
  assert.deepEqual(rawBody.results[0].columns, ["val"]);
  assert.deepEqual(rawBody.results[0].rows, [[[1, 2, 3]]]);
});

test("D1 admin export returns application/sql with size_after and statement headers", async () => {
  const env = createSqliteD1Env();
  const db = env.getDb("inst:db1");
  db.exec(
    "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);" +
      "INSERT INTO items VALUES (1, 'alpha');",
  );
  const res = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        no_schema: false,
        no_data: true,
        tables: ["items"],
      }),
    }),
    env,
  );
  assert.equal(res.status, 200);
  assert.equal(
    res.headers.get("content-type"),
    "application/sql; charset=utf-8",
  );
  assert.equal(res.headers.get("x-open-compute-d1-size-after"), "4096");
  assert.equal(res.headers.get("x-open-compute-d1-num-statements"), "2");
  const sql = await res.text();
  assert.match(sql, /^PRAGMA defer_foreign_keys=TRUE;\n/);
  assert.match(sql, /CREATE TABLE items/);
  assert.doesNotMatch(sql, /INSERT INTO/);
});

test("D1 lossless export preserves mixed escaped/real newlines, implicit rowids, acft, row values mentioning refinery_schema_history, and __open_compute_migrations", async () => {
  const env = createSqliteD1Env();
  const src = env.getDb("inst:lossless");
  const mixedText = "literal\\nnewline\nreal\\r\rcr\0nul\t'quote'🚀";
  const blobBytes = new Uint8Array([0, 1, 2, 254, 255]);
  src.exec(`
    CREATE TABLE _cf_internal (id INTEGER PRIMARY KEY);
    CREATE TABLE refinery_schema_history (version INTEGER PRIMARY KEY);
    CREATE TABLE __open_compute_migrations (id INTEGER PRIMARY KEY, name TEXT);
    INSERT INTO __open_compute_migrations VALUES (1, '0001_init.sql');
    CREATE TABLE acft (val TEXT);
    INSERT INTO acft VALUES ('refinery_schema_history and __open_compute_ user data');
    CREATE TABLE implicit_ids (payload TEXT, raw BLOB);
    CREATE TABLE kv_without_rowid (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
    INSERT INTO kv_without_rowid VALUES ('a', 'b');
    CREATE TABLE seq_items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);
    INSERT INTO seq_items (name) VALUES ('one'), ('two');
    DELETE FROM seq_items WHERE id = 1;
    CREATE INDEX idx_acft_val ON acft(val);
    CREATE VIEW v_acft AS SELECT val FROM acft;
    CREATE TRIGGER trg_acft AFTER INSERT ON acft BEGIN SELECT 1; END;
  `);
  const insertImplicit = src.prepare(
    "INSERT INTO implicit_ids (rowid, payload, raw) VALUES (?, ?, ?)",
  );
  insertImplicit.run(1, "first", blobBytes);
  insertImplicit.run(7, mixedText, new Uint8Array([9, 8]));

  const expRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:lossless" }),
    }),
    env,
  );
  assert.equal(expRes.status, 200);
  const dumpSql = await expRes.text();
  assert.match(dumpSql, /CAST\(X'[0-9a-f]+' AS TEXT\)/);
  assert.match(dumpSql, /"_rowid_"/);
  assert.match(dumpSql, /CREATE TABLE acft/);
  assert.match(dumpSql, /CREATE TABLE __open_compute_migrations/);
  assert.doesNotMatch(dumpSql, /CREATE TABLE _cf_internal/);
  assert.doesNotMatch(dumpSql, /CREATE TABLE refinery_schema_history/);
  assert.match(
    dumpSql,
    /refinery_schema_history and __open_compute_ user data/,
  );

  // Replay into a fresh database (with a pre-existing `acft` table to verify exact drop filter!)
  const target = env.getDb("inst:replayed");
  target.exec("CREATE TABLE acft (stale INT); CREATE TABLE extra (x INT);");
  const restoreRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:replayed",
      },
      body: dumpSql,
    }),
    env,
  );
  assert.equal(restoreRes.status, 200);

  // Verify bit-for-bit equality of mixed escaped/real newlines, null byte, blob, and implicit rowids!
  const replayedRows = target
    .prepare("SELECT rowid, payload, raw FROM implicit_ids ORDER BY rowid")
    .all();
  assert.equal(replayedRows.length, 2);
  assert.equal(replayedRows[0].rowid, 1);
  assert.equal(replayedRows[0].payload, "first");
  assert.deepEqual(new Uint8Array(replayedRows[0].raw), blobBytes);
  assert.equal(replayedRows[1].rowid, 7);
  assert.equal(replayedRows[1].payload, mixedText);
  assert.deepEqual(new Uint8Array(replayedRows[1].raw), new Uint8Array([9, 8]));

  assert.deepEqual(
    target
      .prepare("SELECT val FROM acft")
      .all()
      .map((r) => ({ ...r })),
    [{ val: "refinery_schema_history and __open_compute_ user data" }],
  );
  assert.deepEqual(
    target
      .prepare("SELECT id, name FROM __open_compute_migrations")
      .all()
      .map((r) => ({ ...r })),
    [{ id: 1, name: "0001_init.sql" }],
  );
  assert.deepEqual(
    target
      .prepare("SELECT k, v FROM kv_without_rowid")
      .all()
      .map((r) => ({ ...r })),
    [{ k: "a", v: "b" }],
  );
  assert.deepEqual(
    target
      .prepare("SELECT seq FROM sqlite_sequence WHERE name = 'seq_items'")
      .all()
      .map((r) => ({ ...r })),
    [{ seq: 2 }],
  );
  assert.equal(
    target
      .prepare("SELECT count(*) AS n FROM sqlite_schema WHERE name = 'extra'")
      .get().n,
    0,
  );
});

test("D1 admin caps /import at 50,000 statements while internal /restore replays >50,000 statements", async () => {
  const env = createFakeD1Env();
  const stmts = Array.from({ length: 50_005 }, () => "SELECT 1").join(";\n");
  const imp = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/import", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:big",
      },
      body: stmts,
    }),
    env,
  );
  assert.equal(imp.status, 400);
  assert.equal(imp.headers.get("x-open-compute-error-code"), "D1_LIMIT_ERROR");

  const restore = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:big",
      },
      body: stmts,
    }),
    env,
  );
  assert.equal(restore.status, 200);
  // Entire restore (PRAGMA + drops + 50,005 statements + stats) runs in ONE db.run call.
  const restoreRuns = env.calls.filter((call) =>
    call.queries.some((q) =>
      q.sql.includes("PRAGMA defer_foreign_keys = TRUE"),
    ),
  );
  assert.equal(restoreRuns.length, 1);
  assert.ok(restoreRuns[0].queries.length > 50_005);
});

test("D1 lossless export batches multi-row INSERTs under 80 KB, handles oversized rows, and preserves >2^53 integers and REAL 1.0", async () => {
  const env = createSqliteD1Env();
  const src = env.getDb("inst:batch");
  src.exec(`
    CREATE TABLE items (id INTEGER PRIMARY KEY, payload TEXT);
    CREATE TABLE typed_vals (v);
    CREATE TABLE big_row (id INTEGER PRIMARY KEY, body TEXT);
  `);
  const insertItem = src.prepare(
    "INSERT INTO items (id, payload) VALUES (?, ?)",
  );
  for (let i = 1; i <= 200; i++) {
    insertItem.run(i, "x".repeat(50));
  }
  const insertTyped = src.prepare("INSERT INTO typed_vals (v) VALUES (?)");
  insertTyped.run(9007199254740993n);
  insertTyped.run(-9223372036854775808n);
  insertTyped.run(1.0);
  insertTyped.run(new Uint8Array([0, 1, 255]));
  insertTyped.run("ctrl\n\r\0\x7f'end");
  const oversized = "z".repeat(82 * 1024);
  src.prepare("INSERT INTO big_row (id, body) VALUES (1, ?)").run(oversized);

  const expRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:batch" }),
    }),
    env,
  );
  assert.equal(expRes.status, 200);
  const dumpSql = await expRes.text();
  const itemInserts = dumpSql
    .split("\n")
    .filter((line) => line.startsWith('INSERT INTO "items" '));
  // 200 rows packed into far fewer than 200 multi-row INSERT statements, each < 80 KB.
  assert.ok(
    itemInserts.length < 10,
    `expected batched inserts, got ${itemInserts.length}`,
  );
  for (const stmt of itemInserts) {
    assert.ok(
      new TextEncoder().encode(stmt).byteLength < 80 * 1024,
      "batched INSERT statement must stay below 80 KB",
    );
  }
  // Oversized single row is still emitted intact.
  const bigRowInserts = dumpSql
    .split("\n")
    .filter((line) => line.startsWith('INSERT INTO "big_row" '));
  assert.equal(bigRowInserts.length, 1);

  const target = env.getDb("inst:batch-replayed");
  const restoreRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:batch-replayed",
      },
      body: dumpSql,
    }),
    env,
  );
  assert.equal(restoreRes.status, 200);
  assert.equal(target.prepare("SELECT count(*) AS n FROM items").get().n, 200);
  assert.equal(
    target.prepare("SELECT body FROM big_row WHERE id = 1").get().body,
    oversized,
  );
  const typedStmt = target.prepare(
    "SELECT typeof(v) AS tp, quote(v) AS q, CASE WHEN typeof(v)='text' THEN hex(v) ELSE NULL END AS hx FROM typed_vals ORDER BY rowid",
  );
  const typedRows = typedStmt.all().map((row) => ({ ...row }));
  assert.deepEqual(typedRows, [
    { tp: "integer", q: "9007199254740993", hx: null },
    { tp: "integer", q: "-9223372036854775808", hx: null },
    { tp: "real", q: "1.0", hx: null },
    { tp: "blob", q: "X'0001FF'", hx: null },
    {
      tp: "text",
      q: "'ctrl\n\r'",
      hx: Buffer.from("ctrl\n\r\0\x7f'end", "utf8")
        .toString("hex")
        .toUpperCase(),
    },
  ]);
});

test("D1 atomic JSON /restore captures previous/result SQL and blocks interleaved Worker queries", async () => {
  const env = createSqliteD1Env();
  const db = env.getDb("inst:atomic");
  db.exec(
    "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);" +
      "INSERT INTO notes VALUES (1, 'before');",
  );
  const events = [];
  let releaseRestore;
  const restoreBlocked = new Promise((resolve) => {
    releaseRestore = resolve;
  });
  let enteredRestore;
  const restoreStarted = new Promise((resolve) => {
    enteredRestore = resolve;
  });
  env.setHooks({
    async beforeRun(_name, queries) {
      if (queries.some((q) => q.sql.includes("'restored'"))) {
        events.push("restore-write-start");
        enteredRestore();
        await restoreBlocked;
        events.push("restore-write-end");
      }
    },
  });
  const entrypoint = new BuiltinD1Entrypoint(
    { props: { database: "inst:atomic" } },
    {
      async __onQuery(input) {
        events.push("worker-query");
        return {
          results: input.queries.map(() => ({
            meta: {
              duration: 0,
              changes: 0,
              last_row_id: 0,
              changed_db: false,
              size_after: 4096,
              rows_read: 0,
              rows_written: 0,
            },
            data: { kind: "raw", columns: ["v"], rows: [[1]] },
          })),
        };
      },
    },
  );

  const restorePromise = handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:atomic",
        sql: "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'restored');",
        capture_previous: true,
        capture_result: true,
      }),
    }),
    env,
  );
  await restoreStarted;
  const workerPromise = entrypoint.query({ queries: [{ sql: "SELECT 1" }] });
  await new Promise((resolve) => setTimeout(resolve, 10));
  assert.deepEqual(events, ["restore-write-start"]);
  releaseRestore();

  const [restoreRes] = await Promise.all([restorePromise, workerPromise]);
  assert.equal(restoreRes.status, 200);
  const body = await restoreRes.json();
  assert.equal(body.success, true);
  assert.match(body.previous_sql, /'before'/);
  assert.match(body.result_sql, /'restored'/);
  assert.ok(body.previous_num_statements >= 3);
  assert.ok(body.result_num_statements >= 3);
  assert.deepEqual(events, [
    "restore-write-start",
    "restore-write-end",
    "worker-query",
  ]);
});

test("D1 admin enforces optional max_result_rows, max_result_bytes, and max_database_bytes limits", async () => {
  const env = createSqliteD1Env();
  env
    .getDb("inst:lim")
    .exec(
      "CREATE TABLE rows (id INTEGER PRIMARY KEY, val TEXT);" +
        "INSERT INTO rows VALUES (1, 'aaaa'), (2, 'bbbb');",
    );

  const tooManyRows = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:lim",
        statements: [{ sql: "SELECT * FROM rows" }],
        max_result_rows: 1,
      }),
    }),
    env,
  );
  assert.equal(tooManyRows.status, 400);
  assert.equal(
    tooManyRows.headers.get("x-open-compute-error-code"),
    "D1_LIMIT_ERROR",
  );

  const tooManyBytes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:lim",
        statements: [{ sql: "SELECT * FROM rows" }],
        max_result_bytes: 16,
      }),
    }),
    env,
  );
  assert.equal(tooManyBytes.status, 400);
  assert.equal(
    tooManyBytes.headers.get("x-open-compute-error-code"),
    "D1_LIMIT_ERROR",
  );

  const dbFull = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:lim",
        statements: [{ sql: "SELECT * FROM rows" }],
        max_database_bytes: 1024,
      }),
    }),
    env,
  );
  assert.equal(dbFull.status, 507);
  assert.equal(
    dbFull.headers.get("x-open-compute-error-code"),
    "D1_DATABASE_FULL",
  );
});

test("D1 admin import accepts raw application/sql and strips BEGIN/COMMIT wrappers", async () => {
  const env = createFakeD1Env();
  const res = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/import", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:db1",
      },
      body: "BEGIN TRANSACTION;\nCREATE TABLE t(id INT);\nINSERT INTO t VALUES (1);\nCOMMIT;\n",
    }),
    env,
  );
  assert.equal(res.status, 200);
  const json = await res.json();
  assert.equal(json.num_queries, 2);
  assert.equal(json.rows_written, 2);
  assert.equal(json.size_after, 8192);
  assert.deepEqual(
    env.calls[0].queries.map((q) => q.sql),
    ["CREATE TABLE t(id INT)", "INSERT INTO t VALUES (1)"],
  );
});

test("D1 admin import executes non-idempotent SQL once per import session header", async () => {
  const env = createSqliteD1Env();
  const db = env.getDb("inst:idem");
  db.exec("CREATE TABLE t (v INTEGER NOT NULL)");
  const request = () =>
    new Request("http://loader-host/internal/admin/d1/import", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:idem",
        "x-open-compute-d1-import-session": "sess-0001",
      },
      body: "INSERT INTO t VALUES (1);\n",
    });

  const first = await handleD1Admin(request(), env);
  assert.equal(first.status, 200);
  const firstStats = await first.json();
  assert.equal(firstStats.num_queries, 1);
  assert.equal(firstStats.rows_written, 1);
  assert.equal(firstStats.size_after, 4096);

  const retry = await handleD1Admin(request(), env);
  assert.equal(retry.status, 200);
  const retryStats = await retry.json();
  assert.deepEqual(retryStats, firstStats);

  assert.equal(db.prepare("SELECT count(*) AS n FROM t").get().n, 1);

  const statsRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/stats", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:idem" }),
    }),
    env,
  );
  assert.equal(statsRes.status, 200);
  assert.equal((await statsRes.json()).num_tables, 1);

  const exportRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:idem" }),
    }),
    env,
  );
  assert.equal(exportRes.status, 200);
  assert.doesNotMatch(
    await exportRes.text(),
    /__open_compute_d1_import_sessions/,
  );

  const badSession = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/import", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:idem",
        "x-open-compute-d1-import-session": "",
      },
      body: "INSERT INTO t VALUES (2);\n",
    }),
    env,
  );
  assert.equal(badSession.status, 400);
  assert.equal(
    badSession.headers.get("x-open-compute-error-code"),
    "D1_SQL_INVALID",
  );
  assert.equal(db.prepare("SELECT count(*) AS n FROM t").get().n, 1);

  const tooLongSession = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/import", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:idem",
        "x-open-compute-d1-import-session": "a".repeat(129),
      },
      body: "INSERT INTO t VALUES (2);\n",
    }),
    env,
  );
  assert.equal(tooLongSession.status, 400);
  assert.equal(db.prepare("SELECT count(*) AS n FROM t").get().n, 1);
});

test("D1 admin restore drops all user schema objects and replays SQL in one atomic run", async () => {
  const env = createFakeD1Env();
  const res = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:db1",
      },
      body: "PRAGMA defer_foreign_keys=TRUE;\nCREATE TABLE restored(id INT);\nINSERT INTO restored VALUES (42);\n",
    }),
    env,
  );
  assert.equal(res.status, 200);
  assert.deepEqual(await res.json(), {
    success: true,
    size_after: 16384,
    num_tables: 2,
  });
  assert.equal(env.calls.length, 2);
  const atomicSql = env.calls[1].queries.map((q) => q.sql);
  assert.deepEqual(atomicSql.slice(0, 8), [
    "PRAGMA defer_foreign_keys = TRUE",
    'DROP VIEW IF EXISTS "v_items"',
    'DROP TRIGGER IF EXISTS "trg_child"',
    'DROP INDEX IF EXISTS "idx_items_label"',
    'DROP TABLE IF EXISTS "child"',
    'DROP TABLE IF EXISTS "items"',
    "DELETE FROM sqlite_sequence",
    "PRAGMA defer_foreign_keys=TRUE",
  ]);
  assert.equal(atomicSql[8], "CREATE TABLE restored(id INT)");
  assert.equal(atomicSql[9], "INSERT INTO restored VALUES (42)");
});

test("D1 admin stats and delete report table/size counts and wipe user objects", async () => {
  const env = createFakeD1Env();
  const stats = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/stats", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:db1" }),
    }),
    env,
  );
  assert.equal(stats.status, 200);
  assert.deepEqual(await stats.json(), { num_tables: 2, file_size: 16384 });

  const del = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/delete", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:db1" }),
    }),
    env,
  );
  assert.equal(del.status, 200);
  assert.deepEqual(await del.json(), { success: true, deleted_objects: 5 });
});

test("D1 admin /delete drops __open_compute_d1_import_sessions alongside user objects", async () => {
  const env = createSqliteD1Env();
  const db = env.getDb("inst:del-marker");
  db.exec(
    "CREATE TABLE notes (id INTEGER PRIMARY KEY);" +
      "CREATE TABLE __open_compute_d1_import_sessions (session_id TEXT PRIMARY KEY);",
  );
  const del = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/delete", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:del-marker" }),
    }),
    env,
  );
  assert.equal(del.status, 200);
  assert.deepEqual(await del.json(), { success: true, deleted_objects: 1 });
  assert.equal(
    db
      .prepare(
        "SELECT count(*) AS n FROM sqlite_schema WHERE name = '__open_compute_d1_import_sessions'",
      )
      .get().n,
    0,
  );
});

test("D1 admin maps authorizer, limit, and SQLite syntax errors cleanly", async () => {
  const env = createFakeD1Env();
  env.setFailOnSql(() => new Error("not authorized"));
  const auth = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        statements: [{ sql: "ATTACH DATABASE ':memory:' AS x" }],
      }),
    }),
    env,
  );
  assert.equal(auth.status, 403);
  assert.equal(
    auth.headers.get("x-open-compute-error-code"),
    "D1_AUTHORIZER_DENIED",
  );

  env.setFailOnSql(() => new Error("too many terms in compound SELECT"));
  const limit = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        statements: [{ sql: "SELECT 1" }],
      }),
    }),
    env,
  );
  assert.equal(limit.status, 400);
  assert.equal(
    limit.headers.get("x-open-compute-error-code"),
    "D1_LIMIT_ERROR",
  );

  env.setFailOnSql(() => new Error('near "PUT": syntax error'));
  const syntax = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/query", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        database: "inst:db1",
        statements: [{ sql: "PUT IN x" }],
      }),
    }),
    env,
  );
  assert.equal(syntax.status, 400);
  assert.equal(
    syntax.headers.get("x-open-compute-error-code"),
    "D1_SQL_INVALID",
  );
});

test("D1 lossless export stays under workerd 100-column limit on a 40-column table and round-trips exact types", async () => {
  const env = createSqliteD1Env();
  const src = env.getDb("inst:wide");
  const colDefs = Array.from({ length: 40 }, (_, i) => `"c${i}"`).join(", ");
  src.exec(`CREATE TABLE wide_tbl (${colDefs});`);

  const values = Array.from({ length: 40 }, (_, i) => `val-${i}`);
  values[0] = 9007199254740993n;
  values[1] = 1.0;
  values[2] = new Uint8Array([0x00, 0x01, 0xfe, 0xff]);
  values[3] = "ctrl\n\r\0\x7f'quote";
  values[4] = "plain 'quoted' text";
  values[5] = null;

  const placeholders = values.map(() => "?").join(", ");
  src
    .prepare(`INSERT INTO wide_tbl (${colDefs}) VALUES (${placeholders})`)
    .run(...values);

  const expRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:wide" }),
    }),
    env,
  );
  assert.equal(expRes.status, 200);
  const dumpSql = await expRes.text();

  // Verify the single-expression-per-column SELECT emits 41 columns (40 + _rowid_), not 123.
  const selectQueries = env.calls
    .flatMap((call) => call.queries)
    .filter((q) => q.sql.includes('FROM "wide_tbl"'));
  assert.equal(selectQueries.length, 1);
  const selectMatches = selectQueries[0].sql.match(/CASE WHEN typeof\(/g) ?? [];
  assert.equal(selectMatches.length, 41);

  const target = env.getDb("inst:wide-replayed");
  const restoreRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/restore", {
      method: "POST",
      headers: {
        "content-type": "application/sql; charset=utf-8",
        "x-open-compute-d1-database": "inst:wide-replayed",
      },
      body: dumpSql,
    }),
    env,
  );
  assert.equal(restoreRes.status, 200);

  const checkRow = (col) => ({
    ...target
      .prepare(
        `SELECT typeof("${col}") AS tp, quote("${col}") AS q, CASE WHEN typeof("${col}")='text' THEN hex("${col}") ELSE NULL END AS hx FROM wide_tbl`,
      )
      .get(),
  });
  assert.deepEqual(checkRow("c0"), {
    tp: "integer",
    q: "9007199254740993",
    hx: null,
  });
  assert.deepEqual(checkRow("c1"), { tp: "real", q: "1.0", hx: null });
  assert.deepEqual(checkRow("c2"), { tp: "blob", q: "X'0001FEFF'", hx: null });
  assert.deepEqual(checkRow("c3"), {
    tp: "text",
    q: "'ctrl\n\r'",
    hx: Buffer.from("ctrl\n\r\0\x7f'quote", "utf8")
      .toString("hex")
      .toUpperCase(),
  });
  assert.deepEqual(checkRow("c4"), {
    tp: "text",
    q: "'plain ''quoted'' text'",
    hx: Buffer.from("plain 'quoted' text", "utf8")
      .toString("hex")
      .toUpperCase(),
  });
  assert.deepEqual(checkRow("c5"), { tp: "null", q: "NULL", hx: null });
  assert.deepEqual(checkRow("c39"), {
    tp: "text",
    q: "'val-39'",
    hx: Buffer.from("val-39", "utf8").toString("hex").toUpperCase(),
  });
});

test("D1 lossless export rejects malformed or unexpected encoded column prefixes", async () => {
  const env = {
    DATABASE: {
      idFromName(name) {
        return { _name: name };
      },
      get() {
        return {
          async run(queries) {
            return {
              results: queries.map((q) => {
                if (q.sql.includes("type = 'table'")) {
                  return {
                    columns: ["name", "sql"],
                    rows: [["bad_tbl", "CREATE TABLE bad_tbl (v TEXT)"]],
                    meta: { size_after: 4096 },
                  };
                }
                if (q.sql.includes("type IN ('index'")) {
                  return {
                    columns: ["type", "name", "tbl_name", "sql"],
                    rows: [],
                    meta: { size_after: 4096 },
                  };
                }
                if (q.sql.startsWith("PRAGMA table_info")) {
                  return {
                    columns: ["cid", "name", "type", "notnull", "dflt", "pk"],
                    rows: [[0, "v", "TEXT", 0, null, 0]],
                    meta: { size_after: 4096 },
                  };
                }
                return {
                  columns: ["_rowid_", "v"],
                  rows: [["Q1", "Zunexpected"]],
                  meta: { size_after: 4096 },
                };
              }),
            };
          },
        };
      },
    },
  };
  const expRes = await handleD1Admin(
    new Request("http://loader-host/internal/admin/d1/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ database: "inst:bad" }),
    }),
    env,
  );
  assert.equal(expRes.status, 500);
  assert.equal(
    expRes.headers.get("x-open-compute-error-code"),
    "D1_EXPORT_ERROR",
  );
});

test("D1 lossless export stays <= 100 SELECT projections for 99- and 100-column tables with implicit rowids", async () => {
  for (const colCount of [99, 100]) {
    const env = createSqliteD1Env();
    const dbName = `inst:wide-${colCount}`;
    const src = env.getDb(dbName);
    const colNames = Array.from({ length: colCount }, (_, i) => `"c${i}"`);
    src.exec(`CREATE TABLE wide_tbl (${colNames.join(", ")});`);

    const blob = new Uint8Array([0x00, 0x01, 0xfe, 0xff]);
    const ctrlText = "a:b\n\r\0\x7f'c";
    const rowsToInsert = [
      {
        rowid: -5,
        c0: ctrlText,
        c1: null,
        c2: blob,
        c3: 1.0,
      },
      {
        rowid: 77,
        c0: null,
        c1: "x:y:z",
        c2: 1.0,
        c3: blob,
      },
      {
        rowid: 9007199254740993n,
        c0: "k:v:end",
        c1: ctrlText,
        c2: null,
        c3: "plain",
      },
    ];
    const placeholders = ["?", ...colNames.map(() => "?")].join(", ");
    const insertStmt = src.prepare(
      `INSERT INTO wide_tbl ("_rowid_", ${colNames.join(", ")}) VALUES (${placeholders})`,
    );
    insertStmt.setReadBigInts(true);
    for (const r of rowsToInsert) {
      const vals = Array.from({ length: colCount }, (_, i) => `val-${i}`);
      vals[0] = r.c0;
      vals[1] = r.c1;
      vals[2] = r.c2;
      vals[3] = r.c3;
      insertStmt.run(r.rowid, ...vals);
    }

    const expRes = await handleD1Admin(
      new Request("http://loader-host/internal/admin/d1/export", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ database: dbName }),
      }),
      env,
    );
    assert.equal(expRes.status, 200);
    const dumpSql = await expRes.text();

    const selectQueries = env.calls
      .flatMap((call) => call.queries)
      .filter((q) => q.sql.includes('FROM "wide_tbl"'));
    assert.equal(selectQueries.length, 1);
    const selectSql = selectQueries[0].sql;
    const projectedCount = (selectSql.match(/CASE WHEN typeof\(/g) ?? [])
      .length;
    assert.equal(projectedCount, 100);
    const wideInserts = dumpSql
      .split("\n")
      .filter((line) => line.startsWith('INSERT INTO "wide_tbl" '));
    if (colCount === 100) {
      assert.match(
        selectSql,
        /^SELECT CAST\("_rowid_" AS TEXT\) \|\| ':' \|\| \(/,
      );
      assert.equal(wideInserts.length, 3);
      for (const stmt of wideInserts) {
        const match = /^INSERT INTO "wide_tbl" \([^)]+\) VALUES\((.+)\);$/.exec(
          stmt,
        );
        assert.ok(match, `expected single-row INSERT: ${stmt}`);
        assert.equal(stmt.includes("),("), false);
        assert.equal(match[1].split(",").length, 101);
      }
    } else {
      assert.doesNotMatch(selectSql, /\|\| ':' \|\|/);
      assert.equal(wideInserts.length, 1);
    }

    const targetName = `inst:wide-${colCount}-replayed`;
    const target = env.getDb(targetName);
    const restoreRes = await handleD1Admin(
      new Request("http://loader-host/internal/admin/d1/restore", {
        method: "POST",
        headers: {
          "content-type": "application/sql; charset=utf-8",
          "x-open-compute-d1-database": targetName,
        },
        body: dumpSql,
      }),
      env,
    );
    assert.equal(restoreRes.status, 200);

    const lastCol = `c${colCount - 1}`;
    const roundTripped = target
      .prepare(
        `SELECT quote(rowid) AS rid, ` +
          `typeof("c0") AS t0, hex("c0") AS h0, quote("c0") AS q0, ` +
          `typeof("c1") AS t1, hex("c1") AS h1, quote("c1") AS q1, ` +
          `typeof("c2") AS t2, quote("c2") AS q2, ` +
          `typeof("c3") AS t3, quote("c3") AS q3, ` +
          `typeof("${lastCol}") AS tlast, quote("${lastCol}") AS qlast ` +
          `FROM wide_tbl ORDER BY rowid`,
      )
      .all()
      .map((row) => ({ ...row }));
    assert.deepEqual(roundTripped, [
      {
        rid: "-5",
        t0: "text",
        h0: Buffer.from(ctrlText, "utf8").toString("hex").toUpperCase(),
        q0: "'a:b\n\r'",
        t1: "null",
        h1: "",
        q1: "NULL",
        t2: "blob",
        q2: "X'0001FEFF'",
        t3: "real",
        q3: "1.0",
        tlast: "text",
        qlast: `'val-${colCount - 1}'`,
      },
      {
        rid: "77",
        t0: "null",
        h0: "",
        q0: "NULL",
        t1: "text",
        h1: Buffer.from("x:y:z", "utf8").toString("hex").toUpperCase(),
        q1: "'x:y:z'",
        t2: "real",
        q2: "1.0",
        t3: "blob",
        q3: "X'0001FEFF'",
        tlast: "text",
        qlast: `'val-${colCount - 1}'`,
      },
      {
        rid: "9007199254740993",
        t0: "text",
        h0: Buffer.from("k:v:end", "utf8").toString("hex").toUpperCase(),
        q0: "'k:v:end'",
        t1: "text",
        h1: Buffer.from(ctrlText, "utf8").toString("hex").toUpperCase(),
        q1: "'a:b\n\r'",
        t2: "null",
        q2: "NULL",
        t3: "text",
        q3: "'plain'",
        tlast: "text",
        qlast: `'val-${colCount - 1}'`,
      },
    ]);
  }
});

test("D1 lossless export rejects malformed packed rowid column on 100-column table", async () => {
  const pragmaRows = Array.from({ length: 100 }, (_, i) => [
    i,
    `c${i}`,
    "TEXT",
    0,
    null,
    0,
  ]);
  const baseTail = Array.from({ length: 99 }, () => "Q'ok'");
  for (const badPacked of [123, "no-colon", ":Q1", "abc:Q1", "1:Zbad"]) {
    const env = {
      DATABASE: {
        idFromName(name) {
          return { _name: name };
        },
        get() {
          return {
            async run(queries) {
              return {
                results: queries.map((q) => {
                  if (q.sql.includes("type = 'table'")) {
                    return {
                      columns: ["name", "sql"],
                      rows: [
                        [
                          "wide100",
                          `CREATE TABLE wide100 (${Array.from({ length: 100 }, (_, i) => `c${i}`).join(",")})`,
                        ],
                      ],
                      meta: { size_after: 4096 },
                    };
                  }
                  if (q.sql.includes("type IN ('index'")) {
                    return {
                      columns: ["type", "name", "tbl_name", "sql"],
                      rows: [],
                      meta: { size_after: 4096 },
                    };
                  }
                  if (q.sql.startsWith("PRAGMA table_info")) {
                    return {
                      columns: ["cid", "name", "type", "notnull", "dflt", "pk"],
                      rows: pragmaRows,
                      meta: { size_after: 4096 },
                    };
                  }
                  return {
                    columns: [
                      "packed",
                      ...Array.from({ length: 99 }, (_, i) => `c${i + 1}`),
                    ],
                    rows: [[badPacked, ...baseTail]],
                    meta: { size_after: 4096 },
                  };
                }),
              };
            },
          };
        },
      },
    };
    const expRes = await handleD1Admin(
      new Request("http://loader-host/internal/admin/d1/export", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ database: "inst:bad100" }),
      }),
      env,
    );
    assert.equal(expRes.status, 500);
    assert.equal(
      expRes.headers.get("x-open-compute-error-code"),
      "D1_EXPORT_ERROR",
    );
  }
});
