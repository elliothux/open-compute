import type { KvBuiltinEnv, KvShardRow, KvShardStub } from "../builtin/kv.js";

const INLINE_BYTES = 64 * 1024;
const MAX_KEY_BYTES = 512;
const MAX_VALUE_BYTES = 25 * 1024 * 1024;
const MAX_METADATA_BYTES = 1024;
const MAX_LIST_LIMIT = 1000;
const MAX_BULK_GET_KEYS = 100;
const MAX_BULK_WRITE_KEYS = 10_000;
const MIN_EXPIRATION_TTL_SECONDS = 60;
const EXPORT_DEFAULT_LIMIT = 256;
const EXPORT_PAGE_TARGET_BYTES = 16 * 1024 * 1024;
const BLOB_READ_RETRIES = 3;

export const KV_ADMIN_PATHS = new Set([
  "/internal/admin/kv/keys",
  "/internal/admin/kv/values/get",
  "/internal/admin/kv/metadata/get",
  "/internal/admin/kv/values/put",
  "/internal/admin/kv/values/delete",
  "/internal/admin/kv/bulk/put",
  "/internal/admin/kv/bulk/get",
  "/internal/admin/kv/bulk/delete",
  "/internal/admin/kv/namespace/delete",
  "/internal/admin/kv/export",
  "/internal/admin/kv/import",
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

interface Space {
  namespace: string;
  dir: string;
  shard: KvShardStub;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });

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

function hasUnpairedSurrogate(value: string): boolean {
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = value.charCodeAt(++i);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return true;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return true;
    }
  }
  return false;
}

function utf8Bytes(value: string): number {
  return encoder.encode(value).byteLength;
}

function assertNamespace(value: unknown): string {
  if (
    typeof value !== "string" ||
    value.length === 0 ||
    value.length > 128 ||
    /[\0\r\n\s]/.test(value)
  ) {
    throw new AdminError(400, "KV_INVALID_OPTIONS", "invalid KV namespace");
  }
  return value;
}

function assertKey(value: unknown): string {
  if (
    typeof value !== "string" ||
    value.length === 0 ||
    value === "." ||
    value === ".." ||
    hasUnpairedSurrogate(value)
  ) {
    throw new AdminError(400, "KV_KEY_INVALID", "invalid KV key");
  }
  if (utf8Bytes(value) > MAX_KEY_BYTES) {
    throw new AdminError(414, "KV_KEY_TOO_LARGE", "KV key exceeds 512 bytes");
  }
  return value;
}

function assertPrefix(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value !== "string" || hasUnpairedSurrogate(value)) {
    throw new AdminError(400, "KV_KEY_INVALID", "invalid KV prefix");
  }
  if (utf8Bytes(value) > MAX_KEY_BYTES) {
    throw new AdminError(
      414,
      "KV_KEY_TOO_LARGE",
      "KV prefix exceeds 512 bytes",
    );
  }
  return value;
}

function encodeBase64(bytes: Uint8Array): string {
  if (bytes.byteLength === 0) return "";
  // Chunk on a multiple of 3 bytes so intermediate chunks emit no '=' padding.
  const CHUNK = 30_720;
  const parts: string[] = [];
  for (let offset = 0; offset < bytes.byteLength; offset += CHUNK) {
    const end = Math.min(offset + CHUNK, bytes.byteLength);
    let binary = "";
    for (let i = offset; i < end; i++) {
      binary += String.fromCharCode(bytes[i]!);
    }
    parts.push(btoa(binary));
  }
  return parts.join("");
}

function decodeBase64(text: string): Uint8Array<ArrayBuffer> {
  if (text.length === 0) return new Uint8Array(0);
  let binary: string;
  try {
    binary = atob(text);
  } catch {
    throw new AdminError(400, "KV_INVALID_OPTIONS", "invalid base64 payload");
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function decodeBase64Utf8(text: string, code: string): string {
  const bytes = decodeBase64(text);
  try {
    return decoder.decode(bytes);
  } catch {
    throw new AdminError(400, code, "invalid UTF-8 base64 payload");
  }
}

function decodeCursor(cursor: unknown): string {
  if (cursor === undefined || cursor === null || cursor === "") return "";
  if (typeof cursor !== "string") {
    throw new AdminError(400, "KV_CURSOR_INVALID", "invalid cursor");
  }
  try {
    return decoder.decode(decodeBase64(cursor));
  } catch {
    throw new AdminError(400, "KV_CURSOR_INVALID", "invalid cursor");
  }
}

function encodeCursor(lastKey: string): string {
  return encodeBase64(encoder.encode(lastKey));
}

function randomHex32(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  let out = "";
  for (let i = 0; i < bytes.byteLength; i++) {
    out += bytes[i]!.toString(16).padStart(2, "0");
  }
  return out;
}

function openSpace(env: KvBuiltinEnv, namespace: string): Space {
  const id = env.SHARD.idFromName(namespace);
  return {
    namespace,
    dir: id.toString(),
    shard: env.SHARD.get(id),
  };
}

function parseJsonBody(request: Request): Promise<Record<string, unknown>> {
  return request.json().then(
    (value) => {
      if (!isRecord(value)) {
        throw new AdminError(
          400,
          "KV_INVALID_OPTIONS",
          "request body must be a JSON object",
        );
      }
      return value;
    },
    () => {
      throw new AdminError(400, "KV_INVALID_OPTIONS", "invalid JSON body");
    },
  );
}

function parseOptionalInt(value: unknown, field: string): number | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "number" || !Number.isSafeInteger(value)) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `invalid integer for ${field}`,
    );
  }
  return value;
}

function resolveExpirationMs(
  expiration?: number,
  expirationTtl?: number,
): number | null {
  const nowSec = Math.floor(Date.now() / 1000);
  if (expirationTtl !== undefined) {
    if (expirationTtl < MIN_EXPIRATION_TTL_SECONDS) {
      throw new AdminError(
        400,
        "KV_INVALID_OPTIONS",
        `expiration_ttl must be at least ${MIN_EXPIRATION_TTL_SECONDS}`,
      );
    }
    return (nowSec + expirationTtl) * 1000;
  }
  if (expiration !== undefined) {
    if (expiration < nowSec + MIN_EXPIRATION_TTL_SECONDS) {
      throw new AdminError(
        400,
        "KV_INVALID_OPTIONS",
        `expiration must be at least ${MIN_EXPIRATION_TTL_SECONDS} seconds in the future`,
      );
    }
    return expiration * 1000;
  }
  return null;
}

function normalizeMetadataJson(metadata: unknown): string | null {
  if (metadata === undefined || metadata === null) return null;
  let encoded: string;
  try {
    encoded = JSON.stringify(metadata);
  } catch {
    throw new AdminError(400, "KV_METADATA_INVALID", "invalid KV metadata");
  }
  if (typeof encoded !== "string") {
    throw new AdminError(400, "KV_METADATA_INVALID", "invalid KV metadata");
  }
  if (utf8Bytes(encoded) > MAX_METADATA_BYTES) {
    throw new AdminError(
      413,
      "KV_METADATA_TOO_LARGE",
      "KV metadata exceeds 1024 bytes",
    );
  }
  return encoded;
}

function parseMetadataJson(raw: string | null): unknown {
  if (raw === null) return null;
  try {
    return JSON.parse(raw);
  } catch {
    throw new AdminError(500, "KV_CORRUPT", "stored KV metadata is invalid");
  }
}

async function readBlobBytes(
  env: KvBuiltinEnv,
  path: string,
): Promise<Uint8Array<ArrayBuffer> | null> {
  const response = await env.BLOBS.fetch(`http://blobs/${path}`);
  if (response.status === 404) return null;
  if (!response.ok) {
    throw new AdminError(503, "KV_UNAVAILABLE", "failed to read KV blob");
  }
  return new Uint8Array(await response.arrayBuffer());
}

async function loadRowValue(
  env: KvBuiltinEnv,
  space: Space,
  key: string,
  initialRow: KvShardRow | null,
  expectedVersion?: number,
): Promise<{
  value: Uint8Array<ArrayBuffer>;
  expiration: number | null;
  metadata: string | null;
} | null> {
  let row = initialRow;
  for (let attempt = 0; ; attempt++) {
    if (row === null) return null;
    if (row.blob === null) {
      const value =
        row.value instanceof Uint8Array
          ? new Uint8Array(row.value)
          : new Uint8Array(row.value ?? new ArrayBuffer(0));
      return {
        value,
        expiration: row.expiration,
        metadata: row.metadata,
      };
    }
    const blobBytes = await readBlobBytes(env, row.blob);
    if (blobBytes !== null) {
      return {
        value: blobBytes,
        expiration: row.expiration,
        metadata: row.metadata,
      };
    }
    if (attempt >= BLOB_READ_RETRIES) {
      throw new AdminError(
        503,
        "KV_UNAVAILABLE",
        "KV blob missing after retry",
      );
    }
    const reread = await space.shard.read([key]);
    if (expectedVersion !== undefined && reread.version !== expectedVersion) {
      throw new AdminError(
        409,
        "KV_EXPORT_CONFLICT",
        "KV namespace changed during export",
      );
    }
    row = reread.rows[0] ?? null;
  }
}

async function writeEntry(
  env: KvBuiltinEnv,
  space: Space,
  key: string,
  value: Uint8Array<ArrayBuffer>,
  expirationMs: number | null,
  metadataJson: string | null,
): Promise<void> {
  assertKey(key);
  if (value.byteLength > MAX_VALUE_BYTES) {
    throw new AdminError(
      413,
      "KV_VALUE_TOO_LARGE",
      "KV value exceeds 25 MiB limit",
    );
  }
  if (metadataJson !== null && utf8Bytes(metadataJson) > MAX_METADATA_BYTES) {
    throw new AdminError(
      413,
      "KV_METADATA_TOO_LARGE",
      "KV metadata exceeds 1024 bytes",
    );
  }
  let blob: string | null = null;
  if (value.byteLength > INLINE_BYTES) {
    blob = `${space.dir}/b/${randomHex32()}`;
    await space.shard.reserve(key, blob);
    const put = await env.BLOBS.fetch(`http://blobs/${blob}`, {
      method: "PUT",
      body: value,
    });
    if (!put.ok) {
      throw new AdminError(503, "KV_UNAVAILABLE", "failed to write KV blob");
    }
  }
  const inline = blob === null ? value : null;
  await space.shard.write(key, inline, blob, expirationMs, metadataJson);
}

async function handleListKeys(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  const prefix = assertPrefix(body.prefix);
  const limit = parseOptionalInt(body.limit, "limit") ?? MAX_LIST_LIMIT;
  if (limit < 1 || limit > MAX_LIST_LIMIT) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `limit must be between 1 and ${MAX_LIST_LIMIT}`,
    );
  }
  const after = decodeCursor(body.cursor);
  const rows = await space.shard.list(prefix, after, limit + 1);
  const slice = rows.slice(0, limit);
  const keys = slice.map((row) => ({
    name: row.key,
    ...(row.expiration !== null
      ? { expiration: Math.floor(row.expiration / 1000) }
      : {}),
    ...(row.metadata !== null
      ? { metadata: parseMetadataJson(row.metadata) }
      : {}),
  }));
  const listComplete = rows.length <= limit;
  return Response.json({
    keys,
    list_complete: listComplete,
    ...(!listComplete && keys.length > 0
      ? { cursor: encodeCursor(keys[keys.length - 1]!.name) }
      : {}),
  });
}

async function handleGetValue(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  const key = assertKey(body.key);
  const { rows } = await space.shard.read([key]);
  const entry = await loadRowValue(env, space, key, rows[0] ?? null);
  if (entry === null) {
    return adminErrorResponse(404, "KV_KEY_NOT_FOUND", "KV key not found");
  }
  const headers = new Headers({
    "content-type": "application/octet-stream",
  });
  if (entry.expiration !== null) {
    headers.set(
      "x-open-compute-kv-expiration",
      String(Math.floor(entry.expiration / 1000)),
    );
  }
  return new Response(entry.value, { status: 200, headers });
}

async function handleGetMetadata(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  const key = assertKey(body.key);
  const { rows } = await space.shard.read([key]);
  const row = rows[0] ?? null;
  if (row === null) {
    return adminErrorResponse(404, "KV_KEY_NOT_FOUND", "KV key not found");
  }
  return Response.json({ metadata: parseMetadataJson(row.metadata) });
}

function parseOptionalHeaderInt(
  headers: Headers,
  name: string,
): number | undefined {
  const raw = headers.get(name);
  if (raw === null || raw === "") return undefined;
  if (!/^\d+$/.test(raw)) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `invalid integer header ${name}`,
    );
  }
  const parsed = Number(raw);
  if (!Number.isSafeInteger(parsed)) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `integer overflow in header ${name}`,
    );
  }
  return parsed;
}

async function handlePutValue(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const namespace = assertNamespace(
    request.headers.get("x-open-compute-kv-namespace"),
  );
  const keyHeader = request.headers.get("x-open-compute-kv-key-base64");
  if (keyHeader === null) {
    throw new AdminError(
      400,
      "KV_KEY_INVALID",
      "missing x-open-compute-kv-key-base64 header",
    );
  }
  const key = assertKey(decodeBase64Utf8(keyHeader, "KV_KEY_INVALID"));
  const expiration = parseOptionalHeaderInt(
    request.headers,
    "x-open-compute-kv-expiration",
  );
  const expirationTtl = parseOptionalHeaderInt(
    request.headers,
    "x-open-compute-kv-expiration-ttl",
  );
  const expirationMs = resolveExpirationMs(expiration, expirationTtl);
  const metadataHeader = request.headers.get(
    "x-open-compute-kv-metadata-base64",
  );
  let metadataJson: string | null = null;
  if (metadataHeader !== null) {
    const raw = decodeBase64Utf8(metadataHeader, "KV_METADATA_INVALID");
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      throw new AdminError(400, "KV_METADATA_INVALID", "invalid KV metadata");
    }
    metadataJson = normalizeMetadataJson(parsed);
  }
  const value = new Uint8Array(await request.arrayBuffer());
  const space = openSpace(env, namespace);
  await writeEntry(env, space, key, value, expirationMs, metadataJson);
  return Response.json({ success: true });
}

async function handleDeleteValue(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  const key = assertKey(body.key);
  await space.shard.remove(key);
  return Response.json({ success: true });
}

async function handleBulkPut(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  if (!Array.isArray(body.items) || body.items.length > MAX_BULK_WRITE_KEYS) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `bulk put requires an items array of at most ${MAX_BULK_WRITE_KEYS} entries`,
    );
  }
  let successfulKeyCount = 0;
  const unsuccessfulKeys: string[] = [];
  for (const rawItem of body.items) {
    if (!isRecord(rawItem) || typeof rawItem.key !== "string") {
      throw new AdminError(400, "KV_INVALID_OPTIONS", "invalid bulk put item");
    }
    const itemKey = rawItem.key;
    try {
      const key = assertKey(itemKey);
      if (typeof rawItem.value_base64 !== "string") {
        throw new AdminError(400, "KV_INVALID_OPTIONS", "missing value_base64");
      }
      const value = decodeBase64(rawItem.value_base64);
      const expiration = parseOptionalInt(rawItem.expiration, "expiration");
      const expirationTtl = parseOptionalInt(
        rawItem.expiration_ttl,
        "expiration_ttl",
      );
      const expirationMs = resolveExpirationMs(expiration, expirationTtl);
      const metadataJson = normalizeMetadataJson(rawItem.metadata);
      await writeEntry(env, space, key, value, expirationMs, metadataJson);
      successfulKeyCount += 1;
    } catch (error) {
      if (error instanceof AdminError && error.status >= 500) throw error;
      if (!(error instanceof AdminError)) throw error;
      unsuccessfulKeys.push(itemKey);
    }
  }
  return Response.json({
    successful_key_count: successfulKeyCount,
    unsuccessful_keys: unsuccessfulKeys,
  });
}

async function handleBulkGet(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  if (!Array.isArray(body.keys) || body.keys.length > MAX_BULK_GET_KEYS) {
    throw new AdminError(
      400,
      "KV_TOO_MANY_KEYS",
      `bulk get accepts at most ${MAX_BULK_GET_KEYS} keys`,
    );
  }
  const keys = body.keys.map((key) => assertKey(key));
  if (keys.length === 0) {
    return Response.json({ entries: [] });
  }
  const { rows } = await space.shard.read(keys);
  const entries: Array<null | {
    value_base64: string;
    expiration?: number;
    metadata?: unknown;
  }> = [];
  for (let i = 0; i < keys.length; i++) {
    const loaded = await loadRowValue(env, space, keys[i]!, rows[i] ?? null);
    if (loaded === null) {
      entries.push(null);
      continue;
    }
    entries.push({
      value_base64: encodeBase64(loaded.value),
      ...(loaded.expiration !== null
        ? { expiration: Math.floor(loaded.expiration / 1000) }
        : {}),
      ...(loaded.metadata !== null
        ? { metadata: parseMetadataJson(loaded.metadata) }
        : {}),
    });
  }
  return Response.json({ entries });
}

async function handleBulkDelete(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  if (!Array.isArray(body.keys) || body.keys.length > MAX_BULK_WRITE_KEYS) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `bulk delete accepts at most ${MAX_BULK_WRITE_KEYS} keys`,
    );
  }
  let successfulKeyCount = 0;
  const unsuccessfulKeys: string[] = [];
  for (const rawKey of body.keys) {
    if (typeof rawKey !== "string") {
      throw new AdminError(400, "KV_KEY_INVALID", "invalid key in bulk delete");
    }
    try {
      const key = assertKey(rawKey);
      await space.shard.remove(key);
      successfulKeyCount += 1;
    } catch (error) {
      if (error instanceof AdminError && error.status >= 500) throw error;
      if (!(error instanceof AdminError)) throw error;
      unsuccessfulKeys.push(rawKey);
    }
  }
  return Response.json({
    successful_key_count: successfulKeyCount,
    unsuccessful_keys: unsuccessfulKeys,
  });
}

async function handleDeleteNamespace(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  let deletedKeys = 0;
  for (;;) {
    const rows = await space.shard.list("", "", MAX_LIST_LIMIT);
    if (rows.length === 0) break;
    for (const row of rows) {
      await space.shard.remove(row.key);
      deletedKeys += 1;
    }
  }
  // Remove any large-value blobs belonging to this namespace directory immediately.
  const listed = await env.BLOBS.fetch(`http://blobs/${space.dir}/b`);
  if (listed.ok) {
    const items: unknown = await listed.json().catch(() => []);
    if (Array.isArray(items)) {
      for (const item of items) {
        if (isRecord(item) && typeof item.name === "string") {
          await env.BLOBS.fetch(`http://blobs/${space.dir}/b/${item.name}`, {
            method: "DELETE",
          });
        }
      }
    }
    await env.BLOBS.fetch(`http://blobs/${space.dir}/b`, { method: "DELETE" });
    await env.BLOBS.fetch(`http://blobs/${space.dir}`, { method: "DELETE" });
  }
  return Response.json({ success: true, deleted_keys: deletedKeys });
}

async function handleExport(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  const limit = parseOptionalInt(body.limit, "limit") ?? EXPORT_DEFAULT_LIMIT;
  if (limit < 1 || limit > MAX_LIST_LIMIT) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `export limit must be between 1 and ${MAX_LIST_LIMIT}`,
    );
  }
  const expectedMutationVersion = parseOptionalInt(
    body.expected_mutation_version,
    "expected_mutation_version",
  );
  if (expectedMutationVersion !== undefined && expectedMutationVersion < 0) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      "expected_mutation_version must be non-negative",
    );
  }
  const requestedAsOfMs = parseOptionalInt(body.as_of_ms, "as_of_ms");
  if (requestedAsOfMs !== undefined && requestedAsOfMs < 0) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      "as_of_ms must be non-negative",
    );
  }
  const asOfMs = requestedAsOfMs ?? Date.now();
  const after = decodeCursor(body.cursor);
  // Capture the shard's persistent monotonic clock.v before listing so we
  // detect both cross-page drift and mid-page writes.
  const before = await space.shard.read([]);
  const mutationVersion = before.version;
  if (
    expectedMutationVersion !== undefined &&
    mutationVersion !== expectedMutationVersion
  ) {
    throw new AdminError(
      409,
      "KV_EXPORT_CONFLICT",
      "KV namespace changed during export",
    );
  }
  const listed = await space.shard.list("", after, limit + 1);
  const hasMoreAfterPage = listed.length > limit;
  const candidates = listed.slice(0, limit);
  const entries: Array<{
    key: string;
    value_base64: string;
    expiration_ms?: number;
    metadata_json?: string;
  }> = [];
  let accumulatedBytes = 0;
  let lastProcessedKey: string | undefined;
  let truncatedBySize = false;

  const candidateKeys = candidates.map((row) => row.key);
  const { version: afterVersion, rows } = await space.shard.read(candidateKeys);
  if (afterVersion !== mutationVersion) {
    throw new AdminError(
      409,
      "KV_EXPORT_CONFLICT",
      "KV namespace changed during export",
    );
  }
  for (let i = 0; i < candidates.length; i++) {
    const candidate = candidates[i]!;
    const key = candidate.key;
    if (candidate.expiration !== null && candidate.expiration <= asOfMs) {
      lastProcessedKey = key;
      continue;
    }
    const loaded = await loadRowValue(
      env,
      space,
      key,
      rows[i] ?? null,
      mutationVersion,
    );
    if (loaded === null) {
      if (candidate.expiration !== null && candidate.expiration > asOfMs) {
        throw new AdminError(
          409,
          "KV_EXPORT_CONFLICT",
          "KV key expired during export snapshot",
        );
      }
      lastProcessedKey = key;
      continue;
    }
    if (loaded.expiration !== null && loaded.expiration <= asOfMs) {
      lastProcessedKey = key;
      continue;
    }
    if (
      entries.length > 0 &&
      accumulatedBytes + loaded.value.byteLength > EXPORT_PAGE_TARGET_BYTES
    ) {
      truncatedBySize = true;
      break;
    }
    accumulatedBytes += loaded.value.byteLength;
    lastProcessedKey = key;
    entries.push({
      key,
      value_base64: encodeBase64(loaded.value),
      ...(loaded.expiration !== null
        ? { expiration_ms: loaded.expiration }
        : {}),
      ...(loaded.metadata !== null ? { metadata_json: loaded.metadata } : {}),
    });
  }
  const listComplete = !truncatedBySize && !hasMoreAfterPage;
  return Response.json({
    entries,
    list_complete: listComplete,
    mutation_version: mutationVersion,
    as_of_ms: asOfMs,
    ...(!listComplete && lastProcessedKey !== undefined
      ? { cursor: encodeCursor(lastProcessedKey) }
      : {}),
  });
}

async function handleImport(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const body = await parseJsonBody(request);
  const space = openSpace(env, assertNamespace(body.namespace));
  if (
    !Array.isArray(body.entries) ||
    body.entries.length > MAX_BULK_WRITE_KEYS
  ) {
    throw new AdminError(
      400,
      "KV_INVALID_OPTIONS",
      `import requires an entries array of at most ${MAX_BULK_WRITE_KEYS} items`,
    );
  }
  const nowMs = Date.now();
  let imported = 0;
  let skippedExpired = 0;
  for (const rawEntry of body.entries) {
    if (!isRecord(rawEntry)) {
      throw new AdminError(400, "KV_INVALID_OPTIONS", "invalid import entry");
    }
    const key = assertKey(rawEntry.key);
    if (typeof rawEntry.value_base64 !== "string") {
      throw new AdminError(
        400,
        "KV_INVALID_OPTIONS",
        "import entry missing value_base64",
      );
    }
    const expirationMs =
      parseOptionalInt(rawEntry.expiration_ms, "expiration_ms") ?? null;
    if (expirationMs !== null && expirationMs <= nowMs) {
      skippedExpired += 1;
      continue;
    }
    let metadataJson: string | null = null;
    if (
      rawEntry.metadata_json !== undefined &&
      rawEntry.metadata_json !== null
    ) {
      if (typeof rawEntry.metadata_json !== "string") {
        throw new AdminError(
          400,
          "KV_METADATA_INVALID",
          "metadata_json must be a JSON string",
        );
      }
      try {
        JSON.parse(rawEntry.metadata_json);
      } catch {
        throw new AdminError(
          400,
          "KV_METADATA_INVALID",
          "metadata_json is not valid JSON",
        );
      }
      if (utf8Bytes(rawEntry.metadata_json) > MAX_METADATA_BYTES) {
        throw new AdminError(
          413,
          "KV_METADATA_TOO_LARGE",
          "KV metadata exceeds 1024 bytes",
        );
      }
      metadataJson = rawEntry.metadata_json;
    }
    const value = decodeBase64(rawEntry.value_base64);
    await writeEntry(env, space, key, value, expirationMs, metadataJson);
    imported += 1;
  }
  return Response.json({ imported, skipped_expired: skippedExpired });
}

/** Handle private management & backup routes on `loader-host`. */
export async function handleKvAdmin(
  request: Request,
  env: KvBuiltinEnv,
): Promise<Response> {
  const path = new URL(request.url).pathname;
  try {
    switch (path) {
      case "/internal/admin/kv/keys":
        return await handleListKeys(request, env);
      case "/internal/admin/kv/values/get":
        return await handleGetValue(request, env);
      case "/internal/admin/kv/metadata/get":
        return await handleGetMetadata(request, env);
      case "/internal/admin/kv/values/put":
        return await handlePutValue(request, env);
      case "/internal/admin/kv/values/delete":
        return await handleDeleteValue(request, env);
      case "/internal/admin/kv/bulk/put":
        return await handleBulkPut(request, env);
      case "/internal/admin/kv/bulk/get":
        return await handleBulkGet(request, env);
      case "/internal/admin/kv/bulk/delete":
        return await handleBulkDelete(request, env);
      case "/internal/admin/kv/namespace/delete":
        return await handleDeleteNamespace(request, env);
      case "/internal/admin/kv/export":
        return await handleExport(request, env);
      case "/internal/admin/kv/import":
        return await handleImport(request, env);
      default:
        return adminErrorResponse(
          404,
          "KV_INTERNAL_PROTOCOL_ERROR",
          "unknown KV admin route",
        );
    }
  } catch (error) {
    if (error instanceof AdminError) {
      return adminErrorResponse(error.status, error.code, error.message);
    }
    return adminErrorResponse(
      503,
      "KV_UNAVAILABLE",
      error instanceof Error ? error.message : "KV operation failed",
    );
  }
}
