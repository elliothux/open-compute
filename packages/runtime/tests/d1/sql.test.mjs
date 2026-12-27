import assert from "node:assert/strict";
import test from "node:test";
import { importRuntime } from "../compiled-runtime.mjs";

const {
  escapeIdentifier,
  isReadOnlySql,
  isTransactionControlStatement,
  splitSqlStatements,
  withD1ExclusiveLock,
  withD1SharedLock,
} = await importRuntime("d1/sql.ts");

test("splitSqlStatements handles strings, comments, triggers, and CASE expressions", () => {
  const script = `
    -- leading comment with ; semicolon
    CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT);
    /* block comment ; still comment */
    INSERT INTO items(label) VALUES ('a;b''c'), ("d;e");
    CREATE TRIGGER trg_items AFTER INSERT ON items
    BEGIN
      UPDATE items SET label = CASE WHEN id > 0 THEN 'pos;1' ELSE 'zero;0' END WHERE id = new.id;
      INSERT INTO audit(msg) VALUES ('done');
    END;
    CREATE TEMPORARY TRIGGER trg_tmp AFTER DELETE ON items BEGIN SELECT 1; END;
    ;;; -- trailing comment
  `;
  const parts = splitSqlStatements(script);
  assert.equal(parts.length, 4);
  assert.match(parts[0], /^-- leading comment[\s\S]*CREATE TABLE items/);
  assert.match(parts[1], /INSERT INTO items/);
  assert.match(parts[2], /^CREATE TRIGGER trg_items[\s\S]*END$/);
  assert.match(parts[3], /^CREATE TEMPORARY TRIGGER trg_tmp[\s\S]*END$/);
});

test("splitSqlStatements drops empty and comment-only input", () => {
  assert.deepEqual(splitSqlStatements(""), []);
  assert.deepEqual(
    splitSqlStatements("  \n; ; -- only comment\n/* block */"),
    [],
  );
});

test("isReadOnlySql classifies read vs write SQL conservatively", () => {
  assert.equal(isReadOnlySql("SELECT 1"), true);
  assert.equal(
    isReadOnlySql("/* c */ WITH cte AS (SELECT 1) SELECT * FROM cte"),
    true,
  );
  assert.equal(
    isReadOnlySql("EXPLAIN QUERY PLAN INSERT INTO t VALUES (1)"),
    true,
  );
  assert.equal(isReadOnlySql("PRAGMA table_info(items)"), true);
  assert.equal(isReadOnlySql("PRAGMA data_version"), true);
  assert.equal(isReadOnlySql("INSERT INTO items VALUES (1)"), false);
  assert.equal(
    isReadOnlySql("WITH cte AS (SELECT 1) INSERT INTO items SELECT * FROM cte"),
    false,
  );
  assert.equal(isReadOnlySql("PRAGMA foreign_keys = ON"), false);
  assert.equal(isReadOnlySql("PRAGMA optimize"), false);
  assert.equal(isReadOnlySql("SELECT 1; DELETE FROM items"), false);
});

test("isTransactionControlStatement detects standalone BEGIN/COMMIT/END wrappers", () => {
  assert.equal(isTransactionControlStatement("BEGIN"), true);
  assert.equal(
    isTransactionControlStatement("BEGIN IMMEDIATE TRANSACTION"),
    true,
  );
  assert.equal(
    isTransactionControlStatement("-- dump\nCOMMIT;".slice(0, -1)),
    true,
  );
  assert.equal(isTransactionControlStatement("END TRANSACTION"), true);
  assert.equal(
    isTransactionControlStatement("CREATE TRIGGER t BEGIN SELECT 1; END"),
    false,
  );
});

test("escapeIdentifier doubles embedded double quotes", () => {
  assert.equal(escapeIdentifier('Quoted "T"'), '"Quoted ""T"""');
});

test("splitSqlStatements preserves semicolons inside line comments and splits newline-terminated comments", () => {
  assert.deepEqual(
    splitSqlStatements("SELECT 1 -- note; not a terminator\n+ 2;"),
    ["SELECT 1 -- note; not a terminator\n+ 2"],
  );
  assert.deepEqual(
    splitSqlStatements(
      "CREATE TABLE t (id INTEGER PRIMARY KEY) -- trailing comment\n;\nINSERT INTO m VALUES (1);",
    ),
    [
      "CREATE TABLE t (id INTEGER PRIMARY KEY) -- trailing comment",
      "INSERT INTO m VALUES (1)",
    ],
  );
  assert.deepEqual(
    splitSqlStatements(
      "CREATE TABLE t (id INTEGER PRIMARY KEY) -- eof comment",
    ),
    ["CREATE TABLE t (id INTEGER PRIMARY KEY) -- eof comment"],
  );
});

test("D1 barrier prevents a second exclusive caller from splitting woken shared readers", async () => {
  const events = [];
  const ex1Gate = Promise.withResolvers();
  const sharedGate = Promise.withResolvers();

  const ex1 = withD1ExclusiveLock("inst:barrier-race", async () => {
    events.push("ex1-start");
    await ex1Gate.promise;
    events.push("ex1-end");
  });

  const shared = withD1SharedLock("inst:barrier-race", async () => {
    events.push("shared-start");
    await sharedGate.promise;
    events.push("shared-end");
  });

  // Release ex1 and synchronously enqueue ex2 before shared's microtask runs.
  ex1Gate.resolve();
  await ex1;
  const ex2 = withD1ExclusiveLock("inst:barrier-race", async () => {
    events.push("ex2-start");
    events.push("ex2-end");
  });
  await Promise.resolve();
  sharedGate.resolve();
  await Promise.all([shared, ex2]);

  assert.deepEqual(events, [
    "ex1-start",
    "ex1-end",
    "shared-start",
    "shared-end",
    "ex2-start",
    "ex2-end",
  ]);
});
