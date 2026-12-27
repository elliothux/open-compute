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
  withD1ExclusiveLock,
  withD1SharedLock,
} from "./sql.js";

const MAX_ADMIN_JSON_BYTES = 16 * 1024 * 1024;
const MAX_ADMIN_SQL_BYTES = 64 * 1024 * 1024;
const MAX_ADMIN_STATEMENTS = 50_000;
const MAX_EXPORT_INSERT_BYTES = 64 * 1024;
const D1_DATABASE_HEADER = "x-open-compute-d1-database";
const D1_SIZE_AFTER_HEADER = "x-open-compute-d1-size-after";
const D1_NUM_STATEMENTS_HEADER = "x-open-compute-d1-num-statements";
const D1_MAX_DATABASE_BYTES_HEADER = "x-open-compute-d1-max-database-bytes";
const D1_IMPORT_SESSION_HEADER = "x-open-compute-d1-import-session";
const MAX_IMPORT_SESSION_CHARS = 128;
const IMPORT_SESSIONS_TABLE = "__open_compute_d1_import_sessions";
const IMPORT_SESSIONS_DDL =
  `CREATE TABLE IF NOT EXISTS ${IMPORT_SESSIONS_TABLE} (` +
  "session_id TEXT PRIMARY KEY, " +
  "num_queries INTEGER NOT NULL, " +
  "duration_ms REAL NOT NULL, " +
  "rows_read INTEGER NOT NULL, " +
  "rows_written INTEGER NOT NULL, " +
  "size_after INTEGER NOT NULL" +
  ")";
const IMPORT_SESSIONS_SQL_PATTERN = /__open_compute_d1_import_sessions/i;
const USER_TABLE_FILTER =
  "substr(name, 1, 7) != 'sqlite_' AND substr(name, 1, 4) != '_cf_' " +
  `AND name != 'refinery_schema_history' AND name != '${IMPORT_SESSIONS_TABLE}'`;
const USER_OBJECT_FILTER =
  `${USER_TABLE_FILTER} AND substr(tbl_name, 1, 7) != 'sqlite_' ` +
  "AND substr(tbl_name, 1, 4) != '_cf_' AND tbl_name != 'refinery_schema_history' " +
  `AND tbl_name != '${IMPORT_SESSIONS_TABLE}'`;
const ROWID_ALIASES = ["_rowid_", "rowid", "oid"] as const;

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
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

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

function parseOptionalLimit(value: unknown, name: string): number | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new AdminError(400, "D1_LIMIT_ERROR", `invalid ${name}`);
  }
  return value;
}

function parseOptionalHeaderLimit(
  headers: Headers,
  name: string,
): number | undefined {
  const raw = headers.get(name);
  if (raw === null || raw === "") return undefined;
  if (!/^\d+$/.test(raw)) {
    throw new AdminError(400, "D1_LIMIT_ERROR", `invalid ${name} header`);
  }
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed)) {
    throw new AdminError(400, "D1_LIMIT_ERROR", `${name} header overflow`);
  }
  return parsed;
}

function needsHexTextEncoding(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

function encodedExportColumn(id: string): string {
  return `CASE WHEN typeof(${id})='text' THEN 'T'||hex(${id}) ELSE 'Q'||quote(${id}) END`;
}

function decodeHexBytes(hex: string): Uint8Array {
  if (hex.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(hex)) {
    throw new AdminError(
      500,
      "D1_EXPORT_ERROR",
      "D1 export received malformed hex text encoding",
    );
  }
  const bytes = new Uint8Array(hex.length / 2);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return bytes;
}

function decodePackedRowidAndFirstLiteral(value: unknown): [string, string] {
  if (typeof value !== "string") {
    throw new AdminError(
      500,
      "D1_EXPORT_ERROR",
      "D1 export received unexpected packed rowid value",
    );
  }
  const sep = value.indexOf(":");
  if (sep <= 0) {
    throw new AdminError(
      500,
      "D1_EXPORT_ERROR",
      "D1 export received malformed packed rowid column",
    );
  }
  const rowidStr = value.slice(0, sep);
  if (!/^-?\d+$/.test(rowidStr)) {
    throw new AdminError(
      500,
      "D1_EXPORT_ERROR",
      "D1 export received invalid packed rowid literal",
    );
  }
  const firstLiteral = formatEncodedExportLiteral(value.slice(sep + 1));
  return [rowidStr, firstLiteral];
}

function formatEncodedExportLiteral(value: unknown): string {
  if (typeof value !== "string" || value.length === 0) {
    throw new AdminError(
      500,
      "D1_EXPORT_ERROR",
      "D1 export received unexpected encoded column value",
    );
  }
  const prefix = value[0];
  const payload = value.slice(1);
  if (prefix === "Q") {
    if (payload.length === 0) {
      throw new AdminError(
        500,
        "D1_EXPORT_ERROR",
        "D1 export received empty quoted literal",
      );
    }
    return payload;
  }
  if (prefix === "T") {
    const bytes = decodeHexBytes(payload);
    for (let i = 0; i < bytes.length; i++) {
      const byte = bytes[i]!;
      if (byte < 0x20 || byte === 0x7f) {
        return `CAST(X'${payload.toLowerCase()}' AS TEXT)`;
      }
    }
    let decoded: string;
    try {
      decoded = decoder.decode(bytes);
    } catch {
      return `CAST(X'${payload.toLowerCase()}' AS TEXT)`;
    }
    return `'${decoded.replace(/'/g, "''")}'`;
  }
  throw new AdminError(
    500,
    "D1_EXPORT_ERROR",
    "D1 export received unknown encoded column prefix",
  );
}

interface ExportOptions {
  noSchema: boolean;
  noData: boolean;
  tables: string[];
}

interface ExportSnapshot {
  statements: string[];
  sql: string;
  sizeAfter: number;
}

function chooseRowidAlias(
  tableSql: string,
  columns: Array<{ name: string; type: string; pk: number }>,
): string | null {
  if (/\bWITHOUT\s+ROWID\b/i.test(tableSql)) return null;
  const pkColumns = columns.filter((col) => col.pk > 0);
  if (
    pkColumns.length === 1 &&
    pkColumns[0]!.type.trim().toUpperCase() === "INTEGER" &&
    !/\bPRIMARY\s+KEY\s+DESC\b/i.test(tableSql)
  ) {
    return null;
  }
  const declaredLower = new Set(columns.map((col) => col.name.toLowerCase()));
  for (const candidate of ROWID_ALIASES) {
    if (!declaredLower.has(candidate)) {
      return candidate;
    }
  }
  return null;
}

/**
 * Export a D1 database using lossless SQLite serialization:
 * - Excludes internal objects strictly by exact prefix/name (`sqlite_`, `_cf_`,
 *   `refinery_schema_history`) while preserving user tables (e.g. `acft`),
 *   user row contents, and `__open_compute_migrations`.
 * - Encodes text containing control characters (`\n`, `\r`, `\0`, etc.) as
 *   `CAST(X'<utf8-hex>' AS TEXT)` so mixed escaped and literal newlines
 *   round-trip bit-for-bit.
 * - Preserves implicit `_rowid_` on rowid tables without an `INTEGER PRIMARY KEY` alias.
 */
async function exportDatabaseSql(
  db: D1DatabaseStub,
  options: ExportOptions,
): Promise<ExportSnapshot> {
  const filter = new Set(options.tables);
  const schemaResult = await db.run(
    [
      {
        sql:
          "SELECT name, sql FROM sqlite_schema " +
          "WHERE type = 'table' AND sql IS NOT NULL " +
          `AND ((${USER_TABLE_FILTER}) OR name = 'sqlite_sequence') ` +
          "ORDER BY name = 'sqlite_sequence', rowid",
      },
      {
        sql:
          "SELECT type, name, tbl_name, sql FROM sqlite_schema " +
          "WHERE type IN ('index', 'trigger', 'view') AND sql IS NOT NULL " +
          `AND ${USER_OBJECT_FILTER} ` +
          "ORDER BY CASE type WHEN 'index' THEN 1 WHEN 'view' THEN 2 ELSE 3 END, rowid",
      },
    ],
    false,
  );
  let sizeAfter =
    schemaResult.results[schemaResult.results.length - 1]?.meta.size_after ?? 0;

  const tableEntries: Array<{ name: string; sql: string }> = [];
  let hasSqliteSequence = false;
  for (const row of schemaResult.results[0]?.rows ?? []) {
    const name = row[0];
    const tableSql = row[1];
    if (typeof name !== "string" || typeof tableSql !== "string") continue;
    if (name === "sqlite_sequence") {
      hasSqliteSequence = true;
      continue;
    }
    if (filter.size > 0 && !filter.has(name)) continue;
    if (/^\s*CREATE\s+VIRTUAL\s+TABLE\b/i.test(tableSql)) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "D1 Export error: cannot export databases with Virtual Tables",
      );
    }
    tableEntries.push({ name, sql: tableSql });
  }

  const secondaryObjects: Array<{ name: string; sql: string }> = [];
  for (const row of schemaResult.results[1]?.rows ?? []) {
    const name = row[1];
    const objectSql = row[3];
    if (typeof name !== "string" || typeof objectSql !== "string") continue;
    if (filter.size > 0 && !filter.has(name)) continue;
    secondaryObjects.push({ name, sql: objectSql });
  }

  const statements: string[] = ["PRAGMA defer_foreign_keys=TRUE;"];

  if (!options.noSchema) {
    for (const table of tableEntries) {
      statements.push(`${table.sql.replace(/;\s*$/, "")};`);
    }
  }

  if (!options.noData && tableEntries.length > 0) {
    const pragmaQueries: D1RunQuery[] = tableEntries.map((table) => ({
      sql: `PRAGMA table_info(${escapeIdentifier(table.name)})`,
    }));
    const pragmaRes = await db.run(pragmaQueries, false);
    const tablePlans: Array<{
      name: string;
      tableId: string;
      columnNames: string[];
      rowidAlias: string | null;
      packRowidWithFirstCol: boolean;
      selectSql: string;
    }> = [];
    for (let i = 0; i < tableEntries.length; i++) {
      const table = tableEntries[i]!;
      const infoRows = pragmaRes.results[i]?.rows ?? [];
      const columns = infoRows
        .map((row) => ({
          name: String(row[1] ?? ""),
          type: String(row[2] ?? ""),
          pk: typeof row[5] === "number" ? row[5] : Number(row[5] ?? 0),
        }))
        .filter((col) => col.name.length > 0);
      if (columns.length === 0) continue;
      const rowidAlias = chooseRowidAlias(table.sql, columns);
      const packRowidWithFirstCol =
        rowidAlias !== null && columns.length >= 100;
      const tableId = escapeIdentifier(table.name);
      const colNames = columns.map((col) => col.name);
      const selectCols = packRowidWithFirstCol
        ? [
            `CAST(${escapeIdentifier(rowidAlias)} AS TEXT) || ':' || (${encodedExportColumn(escapeIdentifier(colNames[0]!))})`,
            ...colNames
              .slice(1)
              .map((name) => encodedExportColumn(escapeIdentifier(name))),
          ].join(",")
        : (rowidAlias !== null ? [rowidAlias, ...colNames] : colNames)
            .map((name) => encodedExportColumn(escapeIdentifier(name)))
            .join(",");
      const selectSql =
        rowidAlias !== null
          ? `SELECT ${selectCols} FROM ${tableId} ORDER BY ${escapeIdentifier(rowidAlias)}`
          : `SELECT ${selectCols} FROM ${tableId}`;
      tablePlans.push({
        name: table.name,
        tableId,
        columnNames: colNames,
        rowidAlias,
        packRowidWithFirstCol,
        selectSql,
      });
    }

    const selectQueries: D1RunQuery[] = tablePlans.map((plan) => ({
      sql: plan.selectSql,
    }));
    if (hasSqliteSequence) {
      selectQueries.push({
        sql:
          `SELECT "name",${encodedExportColumn('"name"')},${encodedExportColumn('"seq"')} ` +
          'FROM "sqlite_sequence" ORDER BY rowid',
      });
    }
    if (selectQueries.length > 0) {
      const dataRes = await db.run(selectQueries, false);
      sizeAfter =
        dataRes.results[dataRes.results.length - 1]?.meta.size_after ??
        sizeAfter;
      for (let i = 0; i < tablePlans.length; i++) {
        const plan = tablePlans[i]!;
        const rows = dataRes.results[i]?.rows ?? [];
        if (rows.length === 0) continue;
        const insertCols =
          plan.rowidAlias !== null
            ? [plan.rowidAlias, ...plan.columnNames]
                .map(escapeIdentifier)
                .join(",")
            : plan.columnNames.map(escapeIdentifier).join(",");
        const prefix = `INSERT INTO ${plan.tableId} (${insertCols}) VALUES`;
        const prefixBytes = encoder.encode(prefix).byteLength;
        const colCount = plan.packRowidWithFirstCol
          ? plan.columnNames.length
          : plan.columnNames.length + (plan.rowidAlias !== null ? 1 : 0);
        let batchTuples: string[] = [];
        let batchBytes = prefixBytes + 1;
        for (const row of rows) {
          const literals: string[] = [];
          if (plan.packRowidWithFirstCol) {
            const [rowidLiteral, firstLiteral] =
              decodePackedRowidAndFirstLiteral(row[0]);
            literals.push(rowidLiteral, firstLiteral);
            for (let c = 1; c < colCount; c++) {
              literals.push(formatEncodedExportLiteral(row[c]));
            }
          } else {
            for (let c = 0; c < colCount; c++) {
              literals.push(formatEncodedExportLiteral(row[c]));
            }
          }
          const tuple = `(${literals.join(",")})`;
          if (plan.packRowidWithFirstCol) {
            statements.push(`${prefix}${tuple};`);
            continue;
          }
          const tupleBytes = encoder.encode(tuple).byteLength;
          const separatorBytes = batchTuples.length > 0 ? 1 : 0;
          if (
            batchTuples.length > 0 &&
            batchBytes + separatorBytes + tupleBytes > MAX_EXPORT_INSERT_BYTES
          ) {
            statements.push(`${prefix}${batchTuples.join(",")};`);
            batchTuples = [tuple];
            batchBytes = prefixBytes + 1 + tupleBytes;
          } else {
            batchTuples.push(tuple);
            batchBytes += separatorBytes + tupleBytes;
          }
        }
        if (batchTuples.length > 0) {
          statements.push(`${prefix}${batchTuples.join(",")};`);
        }
      }
      if (hasSqliteSequence) {
        if (!options.noSchema) {
          statements.push("DELETE FROM sqlite_sequence;");
        }
        const seqRows = dataRes.results[tablePlans.length]?.rows ?? [];
        for (const row of seqRows) {
          const seqName = row[0];
          if (typeof seqName !== "string") continue;
          if (filter.size > 0 && !filter.has(seqName)) continue;
          const nameLiteral = formatEncodedExportLiteral(row[1]);
          const seqLiteral = formatEncodedExportLiteral(row[2]);
          statements.push(
            `INSERT INTO "sqlite_sequence" ("name","seq") VALUES(${nameLiteral},${seqLiteral});`,
          );
        }
      }
    }
  } else if (hasSqliteSequence && !options.noSchema) {
    statements.push("DELETE FROM sqlite_sequence;");
  }

  if (!options.noSchema) {
    for (const obj of secondaryObjects) {
      statements.push(`${obj.sql.replace(/;\s*$/, "")};`);
    }
  }

  return {
    statements,
    sql: `${statements.join("\n")}\n`,
    sizeAfter,
  };
}

function assertNoInternalImportTableSql(queries: readonly D1RunQuery[]): void {
  for (const query of queries) {
    if (IMPORT_SESSIONS_SQL_PATTERN.test(query.sql)) {
      throw new AdminError(
        403,
        "D1_AUTHORIZER_DENIED",
        "not authorized to access internal D1 import session table",
      );
    }
  }
}

async function handleQuery(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const maxResultRows = parseOptionalLimit(
    body.max_result_rows,
    "max_result_rows",
  );
  const maxResultBytes = parseOptionalLimit(
    body.max_result_bytes,
    "max_result_bytes",
  );
  const maxDatabaseBytes = parseOptionalLimit(
    body.max_database_bytes,
    "max_database_bytes",
  );
  const queries = expandAdminStatements(body.statements);
  assertNoInternalImportTableSql(queries);
  const db = getDatabaseStub(env, database);
  const { results } = await withD1SharedLock(database, () =>
    db.run(queries, false),
  );
  let totalRows = 0;
  let sizeAfter = 0;
  const sanitized = results.map((entry) => {
    totalRows += entry.rows.length;
    sizeAfter = Math.max(sizeAfter, entry.meta.size_after ?? 0);
    return {
      columns: entry.columns,
      rows: entry.rows,
      meta: sanitizeMeta(entry.meta),
    };
  });
  if (maxResultRows !== undefined && totalRows > maxResultRows) {
    throw new AdminError(
      400,
      "D1_LIMIT_ERROR",
      "query result exceeds max_result_rows limit",
    );
  }
  if (maxDatabaseBytes !== undefined && sizeAfter > maxDatabaseBytes) {
    throw new AdminError(
      507,
      "D1_DATABASE_FULL",
      "database exceeds max_database_bytes limit",
    );
  }
  const responseBody = JSON.stringify({ results: sanitized });
  if (
    maxResultBytes !== undefined &&
    encoder.encode(responseBody).byteLength > maxResultBytes
  ) {
    throw new AdminError(
      400,
      "D1_LIMIT_ERROR",
      "query result exceeds max_result_bytes limit",
    );
  }
  return new Response(responseBody, {
    status: 200,
    headers: { "content-type": "application/json" },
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
  const snapshot = await withD1ExclusiveLock(database, () =>
    exportDatabaseSql(db, { noSchema, noData, tables }),
  );
  return new Response(snapshot.sql, {
    status: 200,
    headers: {
      "content-type": "application/sql; charset=utf-8",
      [D1_SIZE_AFTER_HEADER]: String(snapshot.sizeAfter),
      [D1_NUM_STATEMENTS_HEADER]: String(snapshot.statements.length),
    },
  });
}

function parseImportStatements(
  sql: string,
  allowEmpty: boolean,
  maxStatements: number | null = MAX_ADMIN_STATEMENTS,
): D1RunQuery[] {
  const raw = splitSqlStatements(sql).filter(
    (statement) => !isTransactionControlStatement(statement),
  );
  if (raw.length === 0 && !allowEmpty) {
    throw new AdminError(400, "D1_SQL_INVALID", "No SQL statements detected.");
  }
  if (maxStatements !== null && raw.length > maxStatements) {
    throw new AdminError(
      400,
      "D1_LIMIT_ERROR",
      "SQL import exceeds maximum statement count",
    );
  }
  return raw.map((statement) => ({ sql: statement }));
}

function parseOptionalImportSession(headers: Headers): string | undefined {
  const raw = headers.get(D1_IMPORT_SESSION_HEADER);
  if (raw === null) return undefined;
  if (
    raw.length === 0 ||
    raw.length > MAX_IMPORT_SESSION_CHARS ||
    needsHexTextEncoding(raw)
  ) {
    throw new AdminError(400, "D1_SQL_INVALID", "invalid D1 import session id");
  }
  return raw;
}

async function handleImport(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const contentType = (request.headers.get("content-type") ?? "").toLowerCase();
  const importSessionId = parseOptionalImportSession(request.headers);
  let database: string;
  let sql: string;
  let maxDatabaseBytes: number | undefined;
  if (contentType.startsWith("application/json")) {
    const body = await readJsonRecord(request, MAX_ADMIN_SQL_BYTES);
    database = assertDatabase(body.database);
    if (typeof body.sql !== "string") {
      throw new AdminError(400, "D1_SQL_INVALID", "sql must be a string");
    }
    sql = body.sql;
    maxDatabaseBytes = parseOptionalLimit(
      body.max_database_bytes,
      "max_database_bytes",
    );
  } else {
    database = assertDatabase(request.headers.get(D1_DATABASE_HEADER));
    sql = await readBoundedText(request, MAX_ADMIN_SQL_BYTES, "D1_LIMIT_ERROR");
    maxDatabaseBytes = parseOptionalHeaderLimit(
      request.headers,
      D1_MAX_DATABASE_BYTES_HEADER,
    );
  }
  const queries = parseImportStatements(sql, false, MAX_ADMIN_STATEMENTS);
  assertNoInternalImportTableSql(queries);
  const db = getDatabaseStub(env, database);
  const started = Date.now();
  if (importSessionId === undefined) {
    const { results } = await withD1SharedLock(database, () =>
      db.run(queries, false),
    );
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
    if (maxDatabaseBytes !== undefined && sizeAfter > maxDatabaseBytes) {
      throw new AdminError(
        507,
        "D1_DATABASE_FULL",
        "database exceeds max_database_bytes limit",
      );
    }
    if (durationMs === 0) {
      durationMs = Math.max(0, Date.now() - started);
    }
    return Response.json({
      num_queries: queries.length,
      duration_ms: durationMs,
      rows_read: rowsRead,
      rows_written: rowsWritten,
      size_after: sizeAfter,
    });
  }

  return withD1ExclusiveLock(database, async () => {
    const check = await db.run(
      [
        { sql: IMPORT_SESSIONS_DDL },
        {
          sql:
            "SELECT num_queries, duration_ms, rows_read, rows_written, size_after " +
            `FROM ${IMPORT_SESSIONS_TABLE} WHERE session_id = ?1`,
          params: [importSessionId],
        },
      ],
      false,
    );
    const existingRow = check.results[1]?.rows[0];
    if (existingRow !== undefined) {
      return Response.json({
        num_queries: Number(existingRow[0] ?? 0),
        duration_ms: Number(existingRow[1] ?? 0),
        rows_read: Number(existingRow[2] ?? 0),
        rows_written: Number(existingRow[3] ?? 0),
        size_after: Number(existingRow[4] ?? 0),
      });
    }

    const batch: D1RunQuery[] = [
      ...queries,
      {
        sql:
          `INSERT INTO ${IMPORT_SESSIONS_TABLE} ` +
          "(session_id, num_queries, duration_ms, rows_read, rows_written, size_after) " +
          "VALUES (?1, ?2, 0, 0, 0, 0)",
        params: [importSessionId, queries.length],
      },
    ];
    const { results } = await db.run(batch, false);
    const userResults = results.slice(0, queries.length);
    let durationMs = 0;
    let rowsRead = 0;
    let rowsWritten = 0;
    let sizeAfter = 0;
    for (const entry of userResults) {
      durationMs += entry.meta.duration ?? 0;
      rowsRead += entry.meta.rows_read ?? 0;
      rowsWritten += entry.meta.rows_written ?? 0;
      sizeAfter = entry.meta.size_after ?? sizeAfter;
    }
    if (durationMs === 0) {
      durationMs = Math.max(0, Date.now() - started);
    }
    try {
      await db.run(
        [
          {
            sql:
              `UPDATE ${IMPORT_SESSIONS_TABLE} ` +
              "SET duration_ms = ?1, rows_read = ?2, rows_written = ?3, size_after = ?4 " +
              "WHERE session_id = ?5",
            params: [
              durationMs,
              rowsRead,
              rowsWritten,
              sizeAfter,
              importSessionId,
            ],
          },
        ],
        false,
      );
    } catch {
      // Best-effort stats update; the marker row already committed atomically with user SQL.
    }
    if (maxDatabaseBytes !== undefined && sizeAfter > maxDatabaseBytes) {
      throw new AdminError(
        507,
        "D1_DATABASE_FULL",
        "database exceeds max_database_bytes limit",
      );
    }
    return Response.json({
      num_queries: queries.length,
      duration_ms: durationMs,
      rows_read: rowsRead,
      rows_written: rowsWritten,
      size_after: sizeAfter,
    });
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
          `WHERE (${USER_OBJECT_FILTER}) ` +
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

async function executeRestoreAtomic(
  db: D1DatabaseStub,
  dropQueries: D1RunQuery[],
  replayQueries: D1RunQuery[],
): Promise<{ numTables: number; sizeAfter: number }> {
  const statsQuery: D1RunQuery = {
    sql:
      "SELECT count(*) AS num_tables FROM sqlite_schema " +
      `WHERE type = 'table' AND ${USER_TABLE_FILTER}`,
  };
  const fullBatch: D1RunQuery[] = [
    { sql: "PRAGMA defer_foreign_keys = TRUE" },
    ...dropQueries,
    ...replayQueries,
    statsQuery,
  ];
  const { results } = await db.run(fullBatch, false);
  const last = results[results.length - 1];
  return {
    numTables: typeof last?.rows[0]?.[0] === "number" ? last.rows[0][0] : 0,
    sizeAfter: last?.meta.size_after ?? 0,
  };
}

async function handleRestore(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const contentType = (request.headers.get("content-type") ?? "").toLowerCase();
  let database: string;
  let sql: string;
  let capturePrevious = false;
  let captureResult = false;
  let maxDatabaseBytes: number | undefined;

  if (contentType.startsWith("application/json")) {
    const body = await readJsonRecord(request, MAX_ADMIN_SQL_BYTES);
    database = assertDatabase(body.database);
    if (typeof body.sql !== "string") {
      throw new AdminError(400, "D1_SQL_INVALID", "sql must be a string");
    }
    sql = body.sql;
    if (
      body.capture_previous !== undefined &&
      typeof body.capture_previous !== "boolean"
    ) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "capture_previous must be a boolean",
      );
    }
    if (
      body.capture_result !== undefined &&
      typeof body.capture_result !== "boolean"
    ) {
      throw new AdminError(
        400,
        "D1_SQL_INVALID",
        "capture_result must be a boolean",
      );
    }
    capturePrevious = body.capture_previous === true;
    captureResult = body.capture_result === true;
    maxDatabaseBytes = parseOptionalLimit(
      body.max_database_bytes,
      "max_database_bytes",
    );
  } else {
    database = assertDatabase(request.headers.get(D1_DATABASE_HEADER));
    sql = await readBoundedText(request, MAX_ADMIN_SQL_BYTES, "D1_LIMIT_ERROR");
    maxDatabaseBytes = parseOptionalHeaderLimit(
      request.headers,
      D1_MAX_DATABASE_BYTES_HEADER,
    );
  }

  // Trusted internal restore allows >50,000 statements so valid checkpoints
  // can always be replayed.
  const replayQueries = parseImportStatements(sql, true, null);
  const db = getDatabaseStub(env, database);

  return withD1ExclusiveLock(database, async () => {
    const previous = capturePrevious
      ? await exportDatabaseSql(db, {
          noSchema: false,
          noData: false,
          tables: [],
        })
      : undefined;
    const inventory = await readUserSchemaInventory(db);
    const dropQueries = buildDropQueries(inventory);
    const outcome = await executeRestoreAtomic(db, dropQueries, replayQueries);
    if (
      maxDatabaseBytes !== undefined &&
      outcome.sizeAfter > maxDatabaseBytes
    ) {
      throw new AdminError(
        507,
        "D1_DATABASE_FULL",
        "database exceeds max_database_bytes limit",
      );
    }
    const result = captureResult
      ? await exportDatabaseSql(db, {
          noSchema: false,
          noData: false,
          tables: [],
        })
      : undefined;
    return Response.json({
      success: true,
      size_after: outcome.sizeAfter,
      num_tables: outcome.numTables,
      ...(capturePrevious && previous !== undefined
        ? {
            previous_sql: previous.sql,
            previous_size_after: previous.sizeAfter,
            previous_num_statements: previous.statements.length,
          }
        : {}),
      ...(captureResult && result !== undefined
        ? {
            result_sql: result.sql,
            result_num_statements: result.statements.length,
          }
        : {}),
    });
  });
}

async function handleStats(
  request: Request,
  env: D1BuiltinEnv,
): Promise<Response> {
  const body = await readJsonRecord(request);
  const database = assertDatabase(body.database);
  const db = getDatabaseStub(env, database);
  const { results } = await withD1SharedLock(database, () =>
    db.run(
      [
        {
          sql:
            "SELECT count(*) AS num_tables FROM sqlite_schema " +
            `WHERE type = 'table' AND ${USER_TABLE_FILTER}`,
        },
      ],
      false,
    ),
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
  return withD1ExclusiveLock(database, async () => {
    const inventory = await readUserSchemaInventory(db);
    const dropQueries = buildDropQueries(inventory);
    dropQueries.push({
      sql: `DROP TABLE IF EXISTS ${escapeIdentifier(IMPORT_SESSIONS_TABLE)}`,
    });
    const deletedObjects =
      inventory.views.length +
      inventory.triggers.length +
      inventory.indexes.length +
      inventory.tables.length;
    await db.run(
      [{ sql: "PRAGMA defer_foreign_keys = TRUE" }, ...dropQueries],
      false,
    );
    return Response.json({
      success: true,
      deleted_objects: deletedObjects,
    });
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
