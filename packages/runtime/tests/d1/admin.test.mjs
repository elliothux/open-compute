import assert from "node:assert/strict";
import test from "node:test";
import {
  compileRuntime,
  importRuntime,
  moduleUrl,
} from "../compiled-runtime.mjs";

const { D1_ADMIN_PATHS, handleD1Admin } = await importRuntime("d1/admin.ts", {
  "./sql.js": moduleUrl(await compileRuntime("d1/sql.ts")),
});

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
  const env = createFakeD1Env();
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
  assert.equal(res.headers.get("x-open-compute-d1-size-after"), "8192");
  assert.equal(res.headers.get("x-open-compute-d1-num-statements"), "3");
  assert.match(await res.text(), /^PRAGMA defer_foreign_keys=TRUE;\n/);
  assert.deepEqual(env.calls[0], {
    op: "dump",
    database: "inst:db1",
    noSchema: 0,
    noData: 1,
    tables: ["items"],
  });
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
