import type {
  D1BuiltinEnv,
  D1DatabaseStub,
  D1Meta,
  D1RunQuery,
} from "../builtin/d1.js";
import {
  escapeIdentifier,
  isTransactionControlStatement,
  splitSqlStatements,
} from "./sql.js";

const MAX_ADMIN_JSON_BYTES = 16 * 1024 * 1024;
const MAX_ADMIN_SQL_BYTES = 64 * 1024 * 1024;
const MAX_ADMIN_STATEMENTS = 50_000;
const D1_DATABASE_HEADER = "x-open-compute-d1-database";
const D1_SIZE_AFTER_HEADER = "x-open-compute-d1-size-after";
const D1_NUM_STATEMENTS_HEADER = "x-open-compute-d1-num-statements";

export const D1_ADMIN_PATHS = new Set([
  "/internal/admin/d1/query",
  "/internal/admin/d1/raw",
  "/internal/admin/d1/export",
  "/internal/admin/d1/import",
  "/internal/admin/d1/restore",
  "/internal/admin/d1/stats",
  "/internal/admin/d1/delete",
]);

class AdminError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

const encoder = new TextEncoder();

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function adminErrorResponse(
  status: number,
  code: string,
  message: string,
): Response {
  return Response.json(
    { error: { code, message } },
    { status, headers: { "x-open-compute-error-code": code } },
  );
}

function assertDatabase(value: unknown): string {
  if (
    typeof value !== "string" ||
    value.length === 0 ||
    value.length > 128 ||
    /[\0\r\n\s]/.test(value)
  ) {
    throw new AdminError(400, "D1_SQL_INVALID", "invalid D1 database name");
  }
  return value;
}

function getDatabaseStub(env: D1BuiltinEnv, database: string): D1DatabaseStub {
  return env.DATABASE.get(env.DATABASE.idFromName(database));
}

function sanitizeMeta(meta: D1Meta): Omit<D1Meta, "served_by"> {
  const { served_by: _omitted, ...rest } = meta;
  return rest;
}

function mapSqliteError(error: unknown): AdminError {
  if (error instanceof AdminError) return error;
  const message =
    error instanceof Error ? error.message : String(error ?? "D1 query failed");
  const lower = message.toLowerCase();
  if (
    lower.includes("not authorized") ||
    lower.includes("authorization denied") ||
    lower.includes("use transactionsync")
  ) {
    return new AdminError(403, "D1_AUTHORIZER_DENIED", message);
  }
  if (
    lower.includes("too many sql variables") ||
    lower.includes("string or blob too big") ||
    lower.includes("exceeded size limit") ||
    lower.includes("too many terms in compound select") ||
    lower.includes("too many columns") ||
    lower.includes("expression tree is too large") ||
    lower.includes("too many levels of trigger") ||
    lower.includes("pattern too complex") ||
    lower.includes("too many vdbe")
  ) {
    return new AdminError(400, "D1_LIMIT_ERROR", message);
  }
  if (lower.includes("database or disk is full")) {
    return new AdminError(507, "D1_DATABASE_FULL", message);
  }
  if (lower.includes("no sql statements detected")) {
    return new AdminError(400, "D1_SQL_INVALID", message);
  }
  if (lower.includes("cannot export databases with virtual tables")) {
    return new AdminError(400, "D1_SQL_INVALID", message);
  }
  if (
    lower.includes("sqlite_") ||
    lower.includes("syntax error") ||
    lower.includes("no such ") ||
    lower.includes("constraint failed") ||
    lower.includes("already exists") ||
    lower.includes("misuse") ||
    lower.includes("datatype mismatch") ||
    lower.includes("near ") ||
    lower.includes("cannot ") ||
    lower.includes("foreign key") ||
    lower.includes("has no column named") ||
    lower.includes("values for ") ||
    lower.includes("column ") ||
    lower.includes("table ") ||
    lower.includes("incomplete input") ||
    lower.includes("unrecognized token") ||
    lower.includes("wrong number of arguments") ||
    lower.includes("binding") ||
    lower.includes("parameter")
  ) {
    return new AdminError(400, "D1_SQL_INVALID", message);
  }
  return new AdminError(503, "RESOURCE_UNAVAILABLE", message);
}

async function readBoundedText(
  request: Request,
  maxBytes: number,
  tooLargeCode: string,
): Promise<string> {
  const declared = request.headers.get("content-length");
  if (declared !== null) {
    const parsed = Number(declared);
    if (!Number.isSafeInteger(parsed) || parsed < 0 || parsed > maxBytes) {
      throw new AdminError(
        413,
        tooLargeCode,
        "D1 admin request body too large",
      );
    }
  }
  const text = await request.text();
  if (encoder.encode(text).byteLength > maxBytes) {
    throw new AdminError(413, tooLargeCode, "D1 admin request body too large");
  }
  return text;
}

async function readJsonRecord(
  request: Request,
  maxBytes = MAX_ADMIN_JSON_BYTES,
): Promise<Record<string, unknown>> {
  const text = await readBoundedText(request, maxBytes, "D1_LIMIT_ERROR");
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new AdminError(400, "D1_SQL_INVALID", "malformed D1 admin JSON body");
  }
  if (!isRecord(parsed)) {
    throw new AdminError(
      400,
      "D1_SQL_INVALID",
      "D1 admin request body must be a JSON object",
    );
  }
  return parsed;
}

async function readSqlRequest(
  request: Request,
): Promise<{ database: string; sql: string }> {
  const contentType = (request.headers.get("content-type") ?? "").toLowerCase();
  if (contentType.startsWith("application/json")) {
    const body = await readJsonRecord(request, MAX_ADMIN_SQL_BYTES);
    const database = assertDatabase(body.database);
    if (typeof body.sql !== "string") {
      throw new AdminError(400, "D1_SQL_INVALID", "sql must be a string");
    }
    return { database, sql: body.sql };
  }
  const database = assertDatabase(request.headers.get(D1_DATABASE_HEADER));
  const sql = await readBoundedText(
    request,
    MAX_ADMIN_SQL_BYTES,
    "D1_LIMIT_ERROR",
  );
  return { database, sql };
}

function normalizeAdminParam(value: unknown): unknown {
  if (value === null) return null;
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number") {
    return Number.isFinite(value) ? value : null;
  }
  if (
    Array.isArray(value) &&
    value.every(
      (byte: unknown) => typeof byte === "number" && byte >= 0 && byte < 256,
    )
  ) {
    return value;
  }
  throw new AdminError(400, "D1_TYPE_ERROR", "unsupported D1 parameter type");
}

function expandAdminStatements(rawStatements: unknown): D1RunQuery[] {
  if (!Array.isArray(rawStatements) || rawStatements.length === 0) {
    throw new AdminError(
      400,
      "D1_INVALID_BATCH",
      "statements must be a non-empty array",
    );
  }
  const expanded: D1RunQuery[] = [];
  for (const entry of rawStatements) {
    if (
      !isRecord(entry) ||
      typeof entry.sql !== "string" ||
      (entry.params !== undefined && !Array.isArray(entry.params))
    ) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "each statement must have sql: string and optional params: array",
      );
    }
    const params =
      entry.params === undefined
        ? []
        : entry.params.map((item) => normalizeAdminParam(item));
    const parts = splitSqlStatements(entry.sql);
    if (parts.length === 0) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "No SQL statements detected.",
      );
    }
    if (parts.length > 1) {
      if (params.length > 0) {
        throw new AdminError(
          400,
          "D1_SQL_INVALID",
          "multiple SQL statements cannot use bound parameters",
        );
      }
      for (const part of parts) {
        expanded.push({ sql: part });
      }
    } else {
      expanded.push(
        params.length > 0 ? { sql: parts[0]!, params } : { sql: parts[0]! },
      );
    }
    if (expanded.length > MAX_ADMIN_STATEMENTS) {
      throw new AdminError(
        400,
        "D1_LIMIT_ERROR",
        "D1 admin statement batch exceeds limit",
      );
    }
  }
  return expanded;
}

async function handleQuery(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const queries = expandAdminStatements(body.statements);
  const db = getDatabaseStub(env, database);
  const { results } = await db.run(queries, false);
  return Response.json({
    results: results.map((entry) => ({
      columns: entry.columns,
      rows: entry.rows,
      meta: sanitizeMeta(entry.meta),
    })),
  });
}

async function handleExport(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const noSchema = body.no_schema === true;
  const noData = body.no_data === true;
  if (body.no_schema !== undefined && typeof body.no_schema !== "boolean") {
    throw new AdminError(400, "D1_SQL_INVALID", "no_schema must be a boolean");
  }
  if (body.no_data !== undefined && typeof body.no_data !== "boolean") {
    throw new AdminError(400, "D1_SQL_INVALID", "no_data must be a boolean");
  }
  let tables: string[] = [];
  if (body.tables !== undefined) {
    if (
      !Array.isArray(body.tables) ||
      !body.tables.every(
        (item: unknown) => typeof item === "string" && item.length > 0,
      )
    ) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "tables must be an array of non-empty strings",
      );
    }
    tables = body.tables as string[];
  }
  const db = getDatabaseStub(env, database);
  const statements = await db.dump(noSchema ? 1 : 0, noData ? 1 : 0, ...tables);
  const probe = await db.run([{ sql: "SELECT 1" }], false);
  const sizeAfter = probe.results[0]?.meta.size_after ?? 0;
  const sql = `${statements.join("\n")}\n`;
  return new Response(sql, {
    status: 200,
    headers: {
      "content-type": "application/sql; charset=utf-8",
      [D1_SIZE_AFTER_HEADER]: String(sizeAfter),
      [D1_NUM_STATEMENTS_HEADER]: String(statements.length),
    },
  });
}

function parseImportStatements(sql: string, allowEmpty: boolean): D1RunQuery[] {
  const raw = splitSqlStatements(sql).filter(
    (statement) => !isTransactionControlStatement(statement),
  );
  if (raw.length === 0 && !allowEmpty) {
    throw new AdminError(400, "D1_SQL_INVALID", "No SQL statements detected.");
  }
  if (raw.length > MAX_ADMIN_STATEMENTS) {
    throw new AdminError(
      400,
      "D1_LIMIT_ERROR",
      "SQL import exceeds maximum statement count",
    );
  }
  return raw.map((statement) => ({ sql: statement }));
}

async function handleImport(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const { database, sql } = await readSqlRequest(request);
  const queries = parseImportStatements(sql, false);
  const db = getDatabaseStub(env, database);
  const started = Date.now();
  const { results } = await db.run(queries, false);
  let durationMs = 0;
  let rowsRead = 0;
  let rowsWritten = 0;
  let sizeAfter = 0;
  for (const entry of results) {
    durationMs += entry.meta.duration ?? 0;
    rowsRead += entry.meta.rows_read ?? 0;
    rowsWritten += entry.meta.rows_written ?? 0;
    sizeAfter = entry.meta.size_after ?? sizeAfter;
  }
  if (durationMs === 0) {
    durationMs = Math.max(0, Date.now() - started);
  }
  return Response.json({
    num_queries: results.length,
    duration_ms: durationMs,
    rows_read: rowsRead,
    rows_written: rowsWritten,
    size_after: sizeAfter,
  });
}

interface SchemaInventory {
  views: string[];
  triggers: string[];
  indexes: string[];
  tables: string[];
  hasSqliteSequence: boolean;
}

async function readUserSchemaInventory(
  db: D1DatabaseStub,
): Promise<SchemaInventory> {
  const { results } = await db.run(
    [
      {
        sql:
          "SELECT type, name, sql FROM sqlite_schema " +
          "WHERE (name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%') " +
          "   OR (type = 'table' AND name = 'sqlite_sequence')",
      },
    ],
    false,
  );
  const inventory: SchemaInventory = {
    views: [],
    triggers: [],
    indexes: [],
    tables: [],
    hasSqliteSequence: false,
  };
  const rows = results[0]?.rows ?? [];
  for (const row of rows) {
    const type = row[0];
    const name = row[1];
    const sql = row[2];
    if (typeof type !== "string" || typeof name !== "string") continue;
    if (type === "table" && name === "sqlite_sequence") {
      inventory.hasSqliteSequence = true;
      continue;
    }
    if (type === "view") {
      inventory.views.push(name);
    } else if (type === "trigger") {
      inventory.triggers.push(name);
    } else if (type === "index" && sql !== null) {
      inventory.indexes.push(name);
    } else if (type === "table") {
      inventory.tables.push(name);
    }
  }
  return inventory;
}

function buildDropQueries(inventory: SchemaInventory): D1RunQuery[] {
  const queries: D1RunQuery[] = [];
  for (const view of inventory.views) {
    queries.push({ sql: `DROP VIEW IF EXISTS ${escapeIdentifier(view)}` });
  }
  for (const trigger of inventory.triggers) {
    queries.push({
      sql: `DROP TRIGGER IF EXISTS ${escapeIdentifier(trigger)}`,
    });
  }
  for (const index of inventory.indexes) {
    queries.push({ sql: `DROP INDEX IF EXISTS ${escapeIdentifier(index)}` });
  }
  for (let i = inventory.tables.length - 1; i >= 0; i--) {
    queries.push({
      sql: `DROP TABLE IF EXISTS ${escapeIdentifier(inventory.tables[i]!)}`,
    });
  }
  if (inventory.hasSqliteSequence) {
    queries.push({ sql: "DELETE FROM sqlite_sequence" });
  }
  return queries;
}

async function handleRestore(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const { database, sql } = await readSqlRequest(request);
  const replayQueries = parseImportStatements(sql, true);
  const db = getDatabaseStub(env, database);
  const inventory = await readUserSchemaInventory(db);
  const dropQueries = buildDropQueries(inventory);
  const batch: D1RunQuery[] = [
    { sql: "PRAGMA defer_foreign_keys = TRUE" },
    ...dropQueries,
    ...replayQueries,
    {
      sql:
        "SELECT count(*) AS num_tables FROM sqlite_schema " +
        "WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%'",
    },
  ];
  const { results } = await db.run(batch, false);
  const last = results[results.length - 1];
  const numTables =
    typeof last?.rows[0]?.[0] === "number" ? last.rows[0][0] : 0;
  const sizeAfter = last?.meta.size_after ?? 0;
  return Response.json({
    success: true,
    size_after: sizeAfter,
    num_tables: numTables,
  });
}

async function handleStats(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const db = getDatabaseStub(env, database);
  const { results } = await db.run(
    [
      {
        sql:
          "SELECT count(*) AS num_tables FROM sqlite_schema " +
          "WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%'",
      },
    ],
    false,
  );
  const entry = results[0];
  const numTables =
    typeof entry?.rows[0]?.[0] === "number" ? entry.rows[0][0] : 0;
  const fileSize = entry?.meta.size_after ?? 0;
  return Response.json({
    num_tables: numTables,
    file_size: fileSize,
  });
}

async function handleDelete(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const db = getDatabaseStub(env, database);
  const inventory = await readUserSchemaInventory(db);
  const dropQueries = buildDropQueries(inventory);
  const deletedObjects =
    inventory.views.length +
    inventory.triggers.length +
    inventory.indexes.length +
    inventory.tables.length;
  if (dropQueries.length > 0) {
    await db.run(
      [{ sql: "PRAGMA defer_foreign_keys = TRUE" }, ...dropQueries],
      false,
    );
  }
  return Response.json({
    success: true,
    deleted_objects: deletedObjects,
  });
}

/** Handle authenticated internal `POST /internal/admin/d1/*` management routes. */
export async function handleD1Admin(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const path = new URL(request.url).pathname;
  try {
    switch (path) {
      case "/internal/admin/d1/query":
      case "/internal/admin/d1/raw":
        return await handleQuery(request, env);
      case "/internal/admin/d1/export":
        return await handleExport(request, env);
      case "/internal/admin/d1/import":
        return await handleImport(request, env);
      case "/internal/admin/d1/restore":
        return await handleRestore(request, env);
      case "/internal/admin/d1/stats":
        return await handleStats(request, env);
      case "/internal/admin/d1/delete":
        return await handleDelete(request, env);
      default:
        return new Response(null, { status: 404 });
    }
  } catch (error) {
    const mapped = mapSqliteError(error);
    return adminErrorResponse(mapped.status, mapped.code, mapped.message);
  }
}
