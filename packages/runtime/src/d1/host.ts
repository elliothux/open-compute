import { bindingJson } from "../bindings/json-body.js";
import BuiltinD1Worker, {
  type BuiltinD1QueryRequest,
  type BuiltinD1QueryResponse,
  type D1BuiltinProps,
  type D1Meta,
  type D1RunQuery,
} from "../builtin/d1.js";
import { isReadOnlySql, withD1SharedLock } from "./sql.js";

const BOOKMARK_HEADER = "x-cf-d1-session-commit-token";
const MAX_REQUEST_BYTES = 16 * 1024 * 1024;
const MAX_QUERIES = 0xffff;
const MAX_TAG_CACHE = 4096;
const SCOPED_BOOKMARK_PATTERN =
  /^v1-([0-9a-f]{16})-([0-9a-f]{12}-[0-9a-f]{8})$/;
const INTERNAL_IMPORT_TABLE_PATTERN = /__open_compute_d1_import_sessions/i;

const encoder = new TextEncoder();
const databaseTagCache = new Map<string, string>();

export type BuiltinD1Props = D1BuiltinProps;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

class D1ProtocolError extends Error {
  constructor(
    message: string,
    readonly status = 400,
  ) {
    super(message);
  }
}

async function databaseBookmarkTag(database: string): Promise<string> {
  const cached = databaseTagCache.get(database);
  if (cached !== undefined) return cached;
  const digest = await crypto.subtle.digest(
    "SHA-256",
    encoder.encode(`open-compute-d1-session-v1:${database}`),
  );
  const bytes = new Uint8Array(digest).subarray(0, 8);
  let tag = "";
  for (const byte of bytes) {
    tag += byte.toString(16).padStart(2, "0");
  }
  if (databaseTagCache.size >= MAX_TAG_CACHE) {
    const oldest = databaseTagCache.keys().next().value;
    if (oldest !== undefined) databaseTagCache.delete(oldest);
  }
  databaseTagCache.set(database, tag);
  return tag;
}

function sanitizeMeta(meta: D1Meta | undefined): D1Meta | undefined {
  if (!meta || typeof meta !== "object") return meta;
  if (!Object.prototype.hasOwnProperty.call(meta, "served_by")) return meta;
  const { served_by: _omitted, ...rest } = meta;
  return rest;
}

function normalizeParam(value: unknown): unknown {
  if (value === null) return null;
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number") {
    return Number.isFinite(value) ? value : null;
  }
  if (value instanceof Uint8Array) {
    return Array.from(value);
  }
  if (value instanceof ArrayBuffer) {
    return Array.from(new Uint8Array(value));
  }
  if (
    Array.isArray(value) &&
    value.every(
      (byte: unknown) => typeof byte === "number" && byte >= 0 && byte < 256,
    )
  ) {
    return value;
  }
  throw new D1ProtocolError("D1_TYPE_ERROR", 400);
}

function validateQueries(queries: unknown): D1RunQuery[] {
  if (!Array.isArray(queries)) {
    throw new D1ProtocolError("D1_TYPE_ERROR", 400);
  }
  if (queries.length === 0) {
    throw new D1ProtocolError("No SQL statements detected.", 400);
  }
  if (queries.length > MAX_QUERIES) {
    throw new D1ProtocolError("D1_LIMIT_ERROR", 400);
  }
  return queries.map((entry: unknown) => {
    if (
      !isRecord(entry) ||
      typeof entry.sql !== "string" ||
      (entry.params !== undefined && !Array.isArray(entry.params))
    ) {
      throw new D1ProtocolError(
        `Malformed input: ${JSON.stringify(queries)}, should be {sql: string, params?: any[]} or an array of these query objects`,
        400,
      );
    }
    const params =
      entry.params === undefined
        ? undefined
        : entry.params.map((item) => normalizeParam(item));
    return params === undefined
      ? { sql: entry.sql }
      : { sql: entry.sql, params };
  });
}

function checkPermissions(
  props: BuiltinD1Props,
  queries: readonly D1RunQuery[],
  forceWrite: boolean,
): void {
  if (queries.some((entry) => INTERNAL_IMPORT_TABLE_PATTERN.test(entry.sql))) {
    throw new D1ProtocolError("D1_AUTHORIZER_DENIED", 403);
  }
  const permissions = props.permissions;
  if (!permissions) return;
  if (!permissions.read && !permissions.write) {
    throw new D1ProtocolError("BINDING_PERMISSION_DENIED", 403);
  }
  if (!permissions.write) {
    if (forceWrite || queries.some((entry) => !isReadOnlySql(entry.sql))) {
      throw new D1ProtocolError("BINDING_PERMISSION_DENIED", 403);
    }
  }
}

async function resolveSessionBookmark(
  database: string,
  bookmark: unknown,
): Promise<{ tag: string; inner?: string }> {
  const tag = await databaseBookmarkTag(database);
  if (bookmark === undefined || bookmark === null) {
    return { tag };
  }
  if (typeof bookmark !== "string" || bookmark.length > 4096) {
    throw new D1ProtocolError("D1_SESSION_ERROR", 400);
  }
  const trimmed = bookmark.trim();
  if (trimmed.length === 0) {
    return { tag };
  }
  if (trimmed === "first-primary" || trimmed === "first-unconstrained") {
    return { tag, inner: trimmed };
  }
  const match = SCOPED_BOOKMARK_PATTERN.exec(trimmed);
  if (!match || match[1] !== tag) {
    throw new D1ProtocolError("D1_SESSION_ERROR", 400);
  }
  return { tag, inner: match[2]! };
}

function scopeBookmark(
  tag: string,
  bookmark: string | undefined,
): string | undefined {
  if (!bookmark) return undefined;
  return `v1-${tag}-${bookmark}`;
}

function sanitizeHttpPayload(payload: unknown): unknown {
  if (Array.isArray(payload)) {
    return payload.map((item) => sanitizeHttpPayload(item));
  }
  if (isRecord(payload) && isRecord(payload.meta)) {
    return {
      ...payload,
      meta: sanitizeMeta(payload.meta as unknown as D1Meta),
    };
  }
  return payload;
}

function validateLimit(value: unknown, name: string): number | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new D1ProtocolError(`D1_LIMIT_ERROR: invalid ${name}`, 400);
  }
  return value;
}

function enforceResultLimits(
  props: BuiltinD1Props,
  rowsCount: number,
  serializedPayload: unknown,
  sizeAfter: number,
): void {
  const limits = props.limits;
  if (!limits) return;
  const maxRows = validateLimit(limits.maxResultRows, "maxResultRows");
  const maxBytes = validateLimit(limits.maxResultBytes, "maxResultBytes");
  const maxDbBytes = validateLimit(limits.maxDatabaseBytes, "maxDatabaseBytes");
  if (maxRows !== undefined && rowsCount > maxRows) {
    throw new D1ProtocolError("D1_LIMIT_ERROR", 400);
  }
  if (maxBytes !== undefined) {
    const byteLength = encoder.encode(
      JSON.stringify(serializedPayload),
    ).byteLength;
    if (byteLength > maxBytes) {
      throw new D1ProtocolError("D1_LIMIT_ERROR", 400);
    }
  }
  if (maxDbBytes !== undefined && sizeAfter > maxDbBytes) {
    throw new D1ProtocolError("D1_DATABASE_FULL", 507);
  }
}

/**
 * Dynamic per-binding entrypoint backed by workerd's built-in `/workerd/d1.js`
 * (`D1Database` SQLite Durable Object).
 */
export class BuiltinD1Entrypoint extends BuiltinD1Worker {
  #requireProps(): BuiltinD1Props {
    const props = this.ctx.props;
    if (
      !props ||
      typeof props.database !== "string" ||
      props.database.length === 0
    ) {
      throw new D1ProtocolError("D1_INTERNAL_PROTOCOL_ERROR", 400);
    }
    return props;
  }

  override async query(
    input: BuiltinD1QueryRequest,
  ): Promise<BuiltinD1QueryResponse> {
    const props = this.#requireProps();
    if (!isRecord(input)) {
      throw new D1ProtocolError("D1_TYPE_ERROR", 400);
    }
    const queries = validateQueries(input.queries);
    checkPermissions(props, queries, false);
    const { tag, inner } = await resolveSessionBookmark(
      props.database,
      input.bookmark,
    );
    const response = await withD1SharedLock(props.database, () =>
      super.query(
        inner === undefined ? { queries } : { queries, bookmark: inner },
      ),
    );
    const results = response.results.map((entry) => ({
      ...entry,
      meta: sanitizeMeta(entry.meta) ?? entry.meta,
    }));
    let totalRows = 0;
    let sizeAfter = 0;
    for (const entry of results) {
      totalRows += entry.data.rows.length;
      if (typeof entry.meta?.size_after === "number") {
        sizeAfter = Math.max(sizeAfter, entry.meta.size_after);
      }
    }
    enforceResultLimits(props, totalRows, results, sizeAfter);
    const bookmark = scopeBookmark(tag, response.bookmark);
    return bookmark === undefined ? { results } : { results, bookmark };
  }

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (request.method === "POST" && url.pathname === "/dump") {
      return Response.json(
        { success: false, error: "D1_DUMP_ERROR" },
        { status: 400 },
      );
    }
    if (
      request.method !== "POST" ||
      (url.pathname !== "/query" && url.pathname !== "/execute")
    ) {
      return Response.json(
        { success: false, error: "D1_TYPE_ERROR" },
        { status: 400 },
      );
    }
    try {
      const props = this.#requireProps();
      const body = await bindingJson(
        request,
        MAX_REQUEST_BYTES,
        "D1_LIMIT_ERROR",
      );
      const isBatch = Array.isArray(body);
      const queries = validateQueries(isBatch ? body : [body]);
      checkPermissions(props, queries, url.pathname === "/execute" && isBatch);
      const { tag, inner } = await resolveSessionBookmark(
        props.database,
        request.headers.get(BOOKMARK_HEADER),
      );
      const headers = new Headers(request.headers);
      headers.set("content-type", "application/json");
      if (inner !== undefined) {
        headers.set(BOOKMARK_HEADER, inner);
      } else {
        headers.delete(BOOKMARK_HEADER);
      }
      const upstream = await withD1SharedLock(props.database, () =>
        super.fetch(
          new Request(request.url, {
            method: "POST",
            headers,
            body: JSON.stringify(isBatch ? queries : queries[0]),
          }),
        ),
      );
      const payload = sanitizeHttpPayload(await upstream.json());
      if (upstream.ok && props.limits) {
        const items = Array.isArray(payload) ? payload : [payload];
        let totalRows = 0;
        let sizeAfter = 0;
        for (const item of items) {
          if (isRecord(item)) {
            if (isRecord(item.results) && Array.isArray(item.results.rows)) {
              totalRows += item.results.rows.length;
            } else if (Array.isArray(item.results)) {
              totalRows += item.results.length;
            }
            if (
              isRecord(item.meta) &&
              typeof item.meta.size_after === "number"
            ) {
              sizeAfter = Math.max(sizeAfter, item.meta.size_after);
            }
          }
        }
        enforceResultLimits(props, totalRows, payload, sizeAfter);
      }
      const outHeaders = new Headers();
      const returnedBookmark = scopeBookmark(
        tag,
        upstream.headers.get(BOOKMARK_HEADER) ?? undefined,
      );
      if (returnedBookmark !== undefined) {
        outHeaders.set(BOOKMARK_HEADER, returnedBookmark);
      }
      return Response.json(payload, {
        status: upstream.status,
        headers: outHeaders,
      });
    } catch (error) {
      const status = error instanceof D1ProtocolError ? error.status : 400;
      const message =
        error instanceof Error ? error.message : String(error ?? "D1_ERROR");
      return Response.json({ success: false, error: message }, { status });
    }
  }
}
