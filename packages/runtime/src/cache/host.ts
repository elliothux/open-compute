import { WorkerEntrypoint } from "cloudflare:workers";
import { isRecord } from "../bindings/private-transport.js";
import type { CacheTransportProps } from "../bindings/protocol.js";
import { bindingError, INTERNAL_HEADERS } from "../loader/shared.js";

const HOP_BY_HOP_HEADERS = new Set([
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
]);

const INDEX_NAMESPACE_PREFIX = "_oc_idx:";
const INDEX_ORIGIN = "https://open-compute-cache-index.invalid";
const INDEX_MAX_AGE_SECONDS = 31_536_000;

interface CacheEnv {
  CACHE_DIR: Fetcher;
}

interface CacheFence {
  fenceGeneration: string;
  refreshToken?: string;
}

interface CacheIndexEntry {
  scopedNs: string;
  url: string;
  cacheKey?: string;
  tags: string[];
  path: string;
  bytes: number;
  expiresAtMs?: number;
}

interface PurgeRequestOptions {
  tags?: string[];
  pathPrefixes?: string[];
  purgeEverything?: boolean;
}

interface AdminPurgeBody {
  instanceId: string;
  workerId: string;
  versionId?: string;
  entrypoint?: string;
  crossVersionCache?: boolean;
  cacheName?: string;
  targetUrl?: string;
  url?: string;
  cacheKey?: string;
  tags?: string[];
  pathPrefixes?: string[];
  purgeEverything?: boolean;
}

const workerIndices = new Map<string, Map<string, CacheIndexEntry>>();
const workerPendingCleanupEntries = new Map<
  string,
  Map<string, CacheIndexEntry>
>();
const indexMutationChains = new Map<string, Promise<void>>();
const workerFences = new Map<string, number>();
const persistChains = new Map<string, Promise<boolean>>();
const keyPutChains = new Map<string, Promise<void>>();
const workerInFlightPuts = new Map<string, Set<Promise<void>>>();

function addPendingCleanupEntry(
  workerKey: string,
  ek: string,
  entry: CacheIndexEntry,
): void {
  let pending = workerPendingCleanupEntries.get(workerKey);
  if (!pending) {
    pending = new Map();
    workerPendingCleanupEntries.set(workerKey, pending);
  }
  pending.set(ek, entry);
}

function removePendingCleanupEntry(workerKey: string, ek: string): void {
  const pending = workerPendingCleanupEntries.get(workerKey);
  if (!pending) return;
  pending.delete(ek);
  if (pending.size === 0) {
    workerPendingCleanupEntries.delete(workerKey);
  }
}

function trackInFlightPut(workerKey: string, promise: Promise<void>): void {
  let active = workerInFlightPuts.get(workerKey);
  if (!active) {
    active = new Set();
    workerInFlightPuts.set(workerKey, active);
  }
  active.add(promise);
  const cleanup = () => {
    active.delete(promise);
    if (active.size === 0 && workerInFlightPuts.get(workerKey) === active) {
      workerInFlightPuts.delete(workerKey);
    }
  };
  promise.then(cleanup, cleanup);
}

function withWorkerIndexLock<T>(
  workerKey: string,
  fn: () => Promise<T>,
): Promise<T> {
  const prior = indexMutationChains.get(workerKey) ?? Promise.resolve();
  const run = prior.catch(() => undefined).then(fn);
  const settled = run.then(
    () => undefined,
    () => undefined,
  );
  indexMutationChains.set(workerKey, settled);
  void settled.finally(() => {
    if (indexMutationChains.get(workerKey) === settled) {
      indexMutationChains.delete(workerKey);
    }
  });
  return run;
}

function parseExpiresAtMs(
  headers: Headers,
  nowMs = Date.now(),
): number | undefined {
  const control =
    headers.get("cloudflare-cdn-cache-control") ??
    headers.get("cdn-cache-control") ??
    headers.get("cache-control");
  if (control) {
    const sMaxAge = /(?:^|,)\s*s-maxage\s*=\s*"?([0-9]+)"?/i.exec(control);
    if (sMaxAge) {
      const seconds = Number(sMaxAge[1]);
      if (Number.isSafeInteger(seconds) && seconds >= 0) {
        return nowMs + seconds * 1000;
      }
    }
    const maxAge = /(?:^|,)\s*max-age\s*=\s*"?([0-9]+)"?/i.exec(control);
    if (maxAge) {
      const seconds = Number(maxAge[1]);
      if (Number.isSafeInteger(seconds) && seconds >= 0) {
        return nowMs + seconds * 1000;
      }
    }
  }
  const expires = headers.get("expires");
  if (expires) {
    const parsed = Date.parse(expires);
    if (Number.isFinite(parsed)) return parsed;
  }
  return undefined;
}

function pruneExpiredEntries(
  map: Map<string, CacheIndexEntry>,
  nowMs = Date.now(),
): boolean {
  let pruned = false;
  for (const [k, entry] of map.entries()) {
    if (entry.expiresAtMs !== undefined && entry.expiresAtMs <= nowMs) {
      map.delete(k);
      pruned = true;
    }
  }
  return pruned;
}

function workerScopeKey(instanceId: string, workerId: string): string {
  return `${instanceId}\0${workerId}`;
}

function entryKey(
  scopedNs: string,
  url: string,
  cacheKey: string | undefined,
): string {
  return `${scopedNs}\0${cacheKey ?? url}`;
}

function currentFence(workerKey: string): string {
  return String(workerFences.get(workerKey) ?? 1);
}

function bumpFence(workerKey: string): void {
  workerFences.set(workerKey, (workerFences.get(workerKey) ?? 1) + 1);
}

function cacheProps(value: unknown): CacheTransportProps {
  if (
    !isRecord(value) ||
    Object.keys(value).length !== 7 ||
    typeof value.instanceId !== "string" ||
    typeof value.workerId !== "string" ||
    typeof value.versionId !== "string" ||
    typeof value.entrypoint !== "string" ||
    typeof value.descriptorSha256 !== "string" ||
    !/^[0-9a-f]{64}$/.test(value.descriptorSha256) ||
    typeof value.automaticEnabled !== "boolean" ||
    typeof value.crossVersionCache !== "boolean"
  ) {
    throw bindingError("CACHE_PROTOCOL_ERROR");
  }
  return {
    instanceId: value.instanceId,
    workerId: value.workerId,
    versionId: value.versionId,
    entrypoint: value.entrypoint,
    descriptorSha256: value.descriptorSha256,
    automaticEnabled: value.automaticEnabled,
    crossVersionCache: value.crossVersionCache,
  };
}

function cacheError(error: unknown): Error {
  const code: unknown =
    error instanceof Error
      ? Object.getOwnPropertyDescriptor(error, "stableCode")?.value
      : undefined;
  return bindingError(
    typeof code === "string" &&
      /^(?:CACHE|BINDING)_[A-Z0-9_]{1,127}$/.test(code)
      ? code
      : "CACHE_PROTOCOL_ERROR",
  );
}

function cacheApiNamespace(
  instanceId: string,
  workerId: string,
  decodedName: string | undefined,
): string {
  return decodedName === undefined
    ? `default:${instanceId}:${workerId}`
    : `named:${instanceId}:${workerId}:${decodedName}`;
}

function automaticNamespace(props: {
  instanceId: string;
  workerId: string;
  versionId: string;
  entrypoint: string;
  crossVersionCache: boolean;
}): string {
  const scope = props.crossVersionCache ? "shared" : props.versionId;
  return `auto:${props.instanceId}:${props.workerId}:${scope}:${props.entrypoint}`;
}

function safePathname(url: string): string {
  try {
    return new URL(url).pathname;
  } catch {
    return "/";
  }
}

function extractCfCacheKey(request: Request): string | undefined {
  const cf = (request as Request & { cf?: unknown }).cf;
  if (!isRecord(cf)) return undefined;
  return typeof cf.cacheKey === "string" && cf.cacheKey.length > 0
    ? cf.cacheKey
    : undefined;
}

function requestCf(request: Request): Record<string, unknown> | undefined {
  const cf = (request as Request & { cf?: unknown }).cf;
  return isRecord(cf) ? cf : undefined;
}

function publicHeaders(input: Headers): Headers {
  const headers = new Headers();
  const connectionFields = new Set(
    (input.get("connection") ?? "")
      .split(",")
      .map((name) => name.trim().toLowerCase()),
  );
  for (const [name, value] of input) {
    const lower = name.toLowerCase();
    if (
      !lower.startsWith("x-open-compute-") &&
      !INTERNAL_HEADERS.includes(lower) &&
      !HOP_BY_HOP_HEADERS.has(lower) &&
      !connectionFields.has(lower)
    ) {
      headers.append(name, value);
    }
  }
  return headers;
}

function parseCacheTags(headerValue: string | null): string[] {
  if (!headerValue) return [];
  const tags: string[] = [];
  for (const raw of headerValue.split(",")) {
    const trimmed = raw.trim();
    if (trimmed.length > 0) tags.push(trimmed);
  }
  return tags;
}

function parseContentLength(headers: Headers): number {
  const raw = headers.get("content-length");
  if (!raw || !/^[0-9]{1,16}$/.test(raw)) return 0;
  const parsed = Number(raw);
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : 0;
}

function indexLocation(
  instanceId: string,
  workerId: string,
): { url: string; namespaceHeader: string } {
  return {
    url: `${INDEX_ORIGIN}/${encodeURIComponent(instanceId)}/${encodeURIComponent(workerId)}`,
    namespaceHeader: encodeURIComponent(
      `${INDEX_NAMESPACE_PREFIX}${instanceId}:${workerId}`,
    ),
  };
}

async function loadPersistedIndex(
  cacheDir: Fetcher,
  instanceId: string,
  workerId: string,
): Promise<Map<string, CacheIndexEntry>> {
  // Always refresh from the shared persisted index while holding the worker
  // index lock so separate ScopedCacheTransport hosts never clobber updates.
  const key = workerScopeKey(instanceId, workerId);
  const map = new Map<string, CacheIndexEntry>();
  try {
    const loc = indexLocation(instanceId, workerId);
    const res = await cacheDir.fetch(
      new Request(loc.url, {
        method: "GET",
        headers: {
          "cache-control": "only-if-cached",
          "cf-cache-namespace": loc.namespaceHeader,
        },
      }),
    );
    if (res.status === 200) {
      const parsed: unknown = await res.json();
      const nowMs = Date.now();
      if (Array.isArray(parsed)) {
        for (const item of parsed) {
          if (
            isRecord(item) &&
            typeof item.scopedNs === "string" &&
            typeof item.url === "string" &&
            typeof item.path === "string" &&
            Array.isArray(item.tags)
          ) {
            const cacheKey =
              typeof item.cacheKey === "string" ? item.cacheKey : undefined;
            const bytes =
              typeof item.bytes === "number" &&
              Number.isSafeInteger(item.bytes) &&
              item.bytes >= 0
                ? item.bytes
                : 0;
            const expiresAtMs =
              typeof item.expiresAtMs === "number" &&
              Number.isFinite(item.expiresAtMs) &&
              item.expiresAtMs > 0
                ? item.expiresAtMs
                : undefined;
            if (expiresAtMs !== undefined && expiresAtMs <= nowMs) {
              continue;
            }
            map.set(entryKey(item.scopedNs, item.url, cacheKey), {
              scopedNs: item.scopedNs,
              url: item.url,
              ...(cacheKey === undefined ? {} : { cacheKey }),
              tags: item.tags.filter((t): t is string => typeof t === "string"),
              path: item.path,
              bytes,
              ...(expiresAtMs === undefined ? {} : { expiresAtMs }),
            });
          }
        }
      }
      workerIndices.set(key, map);
      return map;
    }
    await res.body?.cancel();
    if (res.status === 504 || res.status === 404) {
      workerIndices.set(key, map);
      return map;
    }
  } catch {
    /* index recovery is best effort */
  }
  const existing = workerIndices.get(key);
  if (existing) {
    pruneExpiredEntries(existing);
    return existing;
  }
  workerIndices.set(key, map);
  return map;
}

function scheduleIndexPersist(
  cacheDir: Fetcher,
  instanceId: string,
  workerId: string,
): Promise<boolean> {
  const key = workerScopeKey(instanceId, workerId);
  const prior = persistChains.get(key) ?? Promise.resolve(false);
  const next = prior
    .catch(() => false)
    .then(async (): Promise<boolean> => {
      const map = workerIndices.get(key);
      if (map) pruneExpiredEntries(map);
      const loc = indexLocation(instanceId, workerId);
      if (!map || map.size === 0) {
        const res = await cacheDir.fetch(
          new Request(loc.url, {
            method: "PURGE",
            headers: { "cf-cache-namespace": loc.namespaceHeader },
          }),
        );
        await res.body?.cancel().catch(() => undefined);
        return res.status === 200 || res.status === 404;
      }
      const payload = new TextEncoder().encode(
        JSON.stringify(Array.from(map.values())),
      );
      const head = new TextEncoder().encode(
        `HTTP/1.1 200 OK\r\nCache-Control: max-age=${INDEX_MAX_AGE_SECONDS}\r\nContent-Type: application/json\r\nContent-Length: ${payload.byteLength}\r\n\r\n`,
      );
      const body = new Uint8Array(head.byteLength + payload.byteLength);
      body.set(head, 0);
      body.set(payload, head.byteLength);
      const res = await cacheDir.fetch(
        new Request(loc.url, {
          method: "PUT",
          headers: { "cf-cache-namespace": loc.namespaceHeader },
          body,
        }),
      );
      await res.body?.cancel().catch(() => undefined);
      return res.ok;
    })
    .catch(() => false);
  persistChains.set(key, next);
  return next;
}

function recordEntry(
  cacheDir: Fetcher,
  instanceId: string,
  workerId: string,
  entry: CacheIndexEntry,
  ctx?: ExecutionContext,
  clearPendingCleanup = true,
): Promise<void> {
  const key = workerScopeKey(instanceId, workerId);
  const ek = entryKey(entry.scopedNs, entry.url, entry.cacheKey);
  const op = withWorkerIndexLock(key, async () => {
    const map = await loadPersistedIndex(cacheDir, instanceId, workerId);
    pruneExpiredEntries(map);
    map.set(ek, entry);
    const persisted = await scheduleIndexPersist(
      cacheDir,
      instanceId,
      workerId,
    );
    if (persisted) {
      if (clearPendingCleanup) {
        removePendingCleanupEntry(key, ek);
      }
    } else {
      addPendingCleanupEntry(key, ek, entry);
    }
  });
  ctx?.waitUntil(op);
  return op;
}

function forgetEntry(
  cacheDir: Fetcher,
  instanceId: string,
  workerId: string,
  scopedNs: string,
  url: string,
  cacheKey: string | undefined,
  ctx?: ExecutionContext,
): Promise<void> {
  const key = workerScopeKey(instanceId, workerId);
  const op = withWorkerIndexLock(key, async () => {
    const map = await loadPersistedIndex(cacheDir, instanceId, workerId);
    const pruned = pruneExpiredEntries(map);
    const deleted = map.delete(entryKey(scopedNs, url, cacheKey));
    if (deleted || pruned) {
      await scheduleIndexPersist(cacheDir, instanceId, workerId);
    }
  });
  ctx?.waitUntil(op);
  return op;
}

function parsePurgeOptions(value: unknown): PurgeRequestOptions {
  if (!isRecord(value)) throw bindingError("CACHE_PROTOCOL_ERROR");
  const allowed = new Set(["tags", "pathPrefixes", "purgeEverything"]);
  for (const key of Object.keys(value)) {
    if (!allowed.has(key)) throw bindingError("CACHE_PROTOCOL_ERROR");
  }
  const tags =
    value.tags === undefined
      ? undefined
      : Array.isArray(value.tags) &&
          value.tags.every((t) => typeof t === "string" && t.length > 0)
        ? value.tags
        : null;
  const pathPrefixes =
    value.pathPrefixes === undefined
      ? undefined
      : Array.isArray(value.pathPrefixes) &&
          value.pathPrefixes.every((p) => typeof p === "string" && p.length > 0)
        ? value.pathPrefixes
        : null;
  const purgeEverything =
    value.purgeEverything === undefined
      ? undefined
      : typeof value.purgeEverything === "boolean"
        ? value.purgeEverything
        : null;
  if (tags === null || pathPrefixes === null || purgeEverything === null) {
    throw bindingError("CACHE_PROTOCOL_ERROR");
  }
  return {
    ...(tags === undefined ? {} : { tags }),
    ...(pathPrefixes === undefined ? {} : { pathPrefixes }),
    ...(purgeEverything === undefined ? {} : { purgeEverything }),
  };
}

function matchesPurge(
  entry: CacheIndexEntry,
  options: PurgeRequestOptions,
): boolean {
  if (options.purgeEverything) return true;
  if (
    options.tags &&
    options.tags.length > 0 &&
    options.tags.some((tag) => entry.tags.includes(tag))
  ) {
    return true;
  }
  if (
    options.pathPrefixes &&
    options.pathPrefixes.length > 0 &&
    options.pathPrefixes.some((prefix) => entry.path.startsWith(prefix))
  ) {
    return true;
  }
  return false;
}

async function purgeEntryInCacheDir(
  cacheDir: Fetcher,
  scopedNs: string,
  url: string,
  cacheKey: string | undefined,
): Promise<number> {
  const init: RequestInit & { cf?: Record<string, unknown> } = {
    method: "PURGE",
    headers: { "cf-cache-namespace": encodeURIComponent(scopedNs) },
  };
  if (cacheKey) init.cf = { cacheKey };
  const res = await cacheDir.fetch(new Request(url, init));
  try {
    await res.body?.cancel();
  } catch {
    /* best effort */
  }
  return res.status;
}

async function purgeWorkerEntries(
  cacheDir: Fetcher,
  instanceId: string,
  workerId: string,
  options: PurgeRequestOptions,
): Promise<number> {
  const workerKey = workerScopeKey(instanceId, workerId);
  bumpFence(workerKey);
  const inFlight = workerInFlightPuts.get(workerKey);
  const snapshot = inFlight ? [...inFlight] : [];
  let cleanupError: unknown;
  if (snapshot.length > 0) {
    const settled = await Promise.allSettled(snapshot);
    for (const outcome of settled) {
      if (outcome.status === "rejected" && cleanupError === undefined) {
        cleanupError = outcome.reason;
      }
    }
  }
  let purgeFailed = false;
  const deleted = await withWorkerIndexLock(workerKey, async () => {
    const map = await loadPersistedIndex(cacheDir, instanceId, workerId);
    const pruned = pruneExpiredEntries(map);
    let dirty = false;
    const pending = workerPendingCleanupEntries.get(workerKey);
    if (pending) {
      for (const [k, entry] of pending.entries()) {
        map.set(k, entry);
        dirty = true;
      }
    }
    const targets: Array<[string, CacheIndexEntry]> = [];
    for (const pair of map.entries()) {
      if (matchesPurge(pair[1], options)) targets.push(pair);
    }
    let count = 0;
    for (const [k, entry] of targets) {
      let status: number;
      try {
        status = await purgeEntryInCacheDir(
          cacheDir,
          entry.scopedNs,
          entry.url,
          entry.cacheKey,
        );
      } catch {
        purgeFailed = true;
        addPendingCleanupEntry(workerKey, k, entry);
        continue;
      }
      if (status === 200 || status === 404) {
        map.delete(k);
        removePendingCleanupEntry(workerKey, k);
        dirty = true;
        if (status === 200) count += 1;
      } else {
        purgeFailed = true;
        addPendingCleanupEntry(workerKey, k, entry);
      }
    }
    if (dirty || pruned) {
      await scheduleIndexPersist(cacheDir, instanceId, workerId);
    }
    return count;
  });
  if (purgeFailed || cleanupError !== undefined) {
    throw bindingError("CACHE_UNAVAILABLE");
  }
  return deleted;
}

/** Private per-entrypoint Cache transport backed directly by workerd's in-process CacheDirectory. */
export class ScopedCacheTransport extends WorkerEntrypoint<
  CacheEnv,
  CacheTransportProps
> {
  #props(): CacheTransportProps {
    return cacheProps(this.ctx.props);
  }

  /** Native Cache API (`caches.default`, `caches.open`) HTTP transport passed via `openComputeCache`. */
  async fetch(request: Request): Promise<Response> {
    try {
      const props = this.#props();
      if (!["GET", "PUT", "PURGE"].includes(request.method)) {
        throw bindingError("CACHE_PROTOCOL_ERROR");
      }
      const rawNs = request.headers.get("cf-cache-namespace");
      let decodedName: string | undefined;
      if (rawNs !== null && rawNs !== "") {
        try {
          decodedName = decodeURIComponent(rawNs);
        } catch {
          throw bindingError("CACHE_KEY_INVALID");
        }
      }
      const scopedNs = cacheApiNamespace(
        props.instanceId,
        props.workerId,
        decodedName,
      );
      const headers = publicHeaders(request.headers);
      headers.set("cf-cache-namespace", encodeURIComponent(scopedNs));
      const cf = requestCf(request);
      const hasBody = request.method === "PUT";
      const init: RequestInit & {
        cf?: Record<string, unknown>;
        duplex?: "half";
      } = {
        method: request.method,
        headers,
        ...(hasBody ? { body: request.body, duplex: "half" } : {}),
        ...(cf ? { cf } : {}),
      };
      const forwarded = new Request(request.url, init);
      const response = await this.env.CACHE_DIR.fetch(forwarded);
      const cacheKey = extractCfCacheKey(request);
      if (request.method === "PUT" && response.status === 204) {
        const expiresAtMs = parseExpiresAtMs(request.headers);
        recordEntry(
          this.env.CACHE_DIR,
          props.instanceId,
          props.workerId,
          {
            scopedNs,
            url: request.url,
            ...(cacheKey === undefined ? {} : { cacheKey }),
            tags: [],
            path: safePathname(request.url),
            bytes: parseContentLength(request.headers),
            ...(expiresAtMs === undefined ? {} : { expiresAtMs }),
          },
          this.ctx,
        );
      } else if (
        (request.method === "PURGE" && response.status === 200) ||
        (request.method === "GET" && response.status === 504)
      ) {
        forgetEntry(
          this.env.CACHE_DIR,
          props.instanceId,
          props.workerId,
          scopedNs,
          request.url,
          cacheKey,
          this.ctx,
        );
      }
      return response;
    } catch (error) {
      try {
        await request.body?.cancel();
      } catch {
        /* best effort */
      }
      throw cacheError(error);
    }
  }

  /** Automatic response-cache lookup against in-process CacheDirectory. */
  async match(
    namespace: "automatic" | "default" | "named",
    name: string | undefined,
    request: Request,
  ): Promise<{
    status: "HIT" | "MISS";
    fenceGeneration: string;
    response?: Response;
  }> {
    try {
      const props = this.#props();
      const workerKey = workerScopeKey(props.instanceId, props.workerId);
      const fenceGeneration = currentFence(workerKey);
      const scopedNs =
        namespace === "automatic"
          ? automaticNamespace(props)
          : cacheApiNamespace(
              props.instanceId,
              props.workerId,
              namespace === "named" ? name : undefined,
            );
      const headers = publicHeaders(request.headers);
      headers.set("cache-control", "only-if-cached");
      headers.set("cf-cache-namespace", encodeURIComponent(scopedNs));
      const cf = requestCf(request);
      const response = await this.env.CACHE_DIR.fetch(
        new Request(request.url, {
          method: "GET",
          headers,
          ...(cf ? { cf } : {}),
        }),
        { encodeResponseBody: "manual" } as RequestInit,
      );
      if (response.status === 504) {
        try {
          await response.body?.cancel();
        } catch {
          /* best effort */
        }
        const cacheKey = extractCfCacheKey(request);
        forgetEntry(
          this.env.CACHE_DIR,
          props.instanceId,
          props.workerId,
          scopedNs,
          request.url,
          cacheKey,
          this.ctx,
        );
        return { status: "MISS", fenceGeneration };
      }
      if (response.headers.get("cf-cache-status") !== "HIT") {
        try {
          await response.body?.cancel();
        } catch {
          /* best effort */
        }
        throw bindingError("CACHE_PROTOCOL_ERROR");
      }
      const outHeaders = new Headers(response.headers);
      outHeaders.delete("cache-tag");
      for (const key of Array.from(outHeaders.keys())) {
        if (key.startsWith("x-open-compute-")) outHeaders.delete(key);
      }
      if (request.method === "HEAD") {
        try {
          await response.body?.cancel();
        } catch {
          /* best effort */
        }
        return {
          status: "HIT",
          fenceGeneration,
          response: new Response(null, {
            status: response.status,
            statusText: response.statusText,
            headers: outHeaders,
          }),
        };
      }
      return {
        status: "HIT",
        fenceGeneration,
        response: new Response(response.body, {
          status: response.status,
          statusText: response.statusText,
          headers: outHeaders,
          encodeBody: "manual",
        }),
      };
    } catch (error) {
      throw cacheError(error);
    }
  }

  /** Store an automatic-cache response via workerd's native Cache serializer straight to CacheDirectory. */
  async putAutomatic(
    request: Request,
    response: Response,
    fence: CacheFence,
  ): Promise<void> {
    try {
      const props = this.#props();
      const workerKey = workerScopeKey(props.instanceId, props.workerId);
      if (
        !isRecord(fence) ||
        typeof fence.fenceGeneration !== "string" ||
        !/^[1-9][0-9]{0,19}$/.test(fence.fenceGeneration)
      ) {
        throw bindingError("CACHE_PROTOCOL_ERROR");
      }
      if (fence.fenceGeneration !== currentFence(workerKey)) {
        try {
          await response.body?.cancel();
        } catch {
          /* best effort */
        }
        return;
      }
      const tags = parseCacheTags(response.headers.get("cache-tag"));
      const bytes = parseContentLength(response.headers);
      const scopedNs = automaticNamespace(props);
      const reqHeaders = publicHeaders(request.headers);
      const cf = requestCf(request);
      const cleanRequest = new Request(request.url, {
        method: "GET",
        headers: reqHeaders,
        ...(cf ? { cf } : {}),
      });
      const resHeaders = publicHeaders(response.headers);
      resHeaders.delete("cache-tag");
      const cdnControl =
        resHeaders.get("cloudflare-cdn-cache-control") ??
        resHeaders.get("cdn-cache-control");
      if (cdnControl) resHeaders.set("cache-control", cdnControl);
      const cleanResponse = new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers: resHeaders,
      });
      const cacheKey = extractCfCacheKey(request);
      const ek = entryKey(scopedNs, request.url, cacheKey);
      const fillFence = BigInt(fence.fenceGeneration);

      const priorPut = keyPutChains.get(ek) ?? Promise.resolve();
      let cleanupFailed = false;
      const currentPut = priorPut
        .catch(() => undefined)
        .then(async () => {
          if (fillFence < BigInt(currentFence(workerKey))) {
            await cleanResponse.body?.cancel().catch(() => undefined);
            return;
          }
          const cache = await caches.open(scopedNs);
          await cache.put(cleanRequest, cleanResponse);
          const expiresAtMs = parseExpiresAtMs(resHeaders);
          const entry: CacheIndexEntry = {
            scopedNs,
            url: request.url,
            ...(cacheKey === undefined ? {} : { cacheKey }),
            tags,
            path: safePathname(request.url),
            bytes,
            ...(expiresAtMs === undefined ? {} : { expiresAtMs }),
          };
          if (fillFence < BigInt(currentFence(workerKey))) {
            // A purge occurred while put() was in flight. Because puts for the
            // same key are serialized via keyPutChains, unconditionally delete
            // the stale fill so no queued replacement can suppress cleanup.
            let status: number | undefined;
            try {
              status = await purgeEntryInCacheDir(
                this.env.CACHE_DIR,
                scopedNs,
                request.url,
                cacheKey,
              );
            } catch {
              /* retain pending cleanup entry below */
            }
            if (status !== 200 && status !== 404) {
              addPendingCleanupEntry(workerKey, ek, entry);
              await recordEntry(
                this.env.CACHE_DIR,
                props.instanceId,
                props.workerId,
                entry,
                undefined,
                false,
              ).catch(() => undefined);
              cleanupFailed = true;
              throw bindingError("CACHE_UNAVAILABLE");
            }
            return;
          }
          await recordEntry(
            this.env.CACHE_DIR,
            props.instanceId,
            props.workerId,
            entry,
          );
        });
      const trackedPut = currentPut.then(
        () => undefined,
        (error: unknown) => {
          if (cleanupFailed) throw error;
        },
      );
      trackInFlightPut(workerKey, trackedPut);
      const settledPut = currentPut.then(
        () => undefined,
        () => undefined,
      );
      keyPutChains.set(ek, settledPut);
      try {
        await currentPut;
      } finally {
        if (keyPutChains.get(ek) === settledPut) {
          keyPutChains.delete(ek);
        }
      }
    } catch (error) {
      try {
        await response.body?.cancel();
      } catch {
        /* best effort */
      }
      throw cacheError(error);
    }
  }

  /** Purge tracked Worker cache entries directly in CacheDirectory. */
  async purge(options: unknown): Promise<{ success: true; deleted: number }> {
    try {
      const props = this.#props();
      const parsed = parsePurgeOptions(options);
      const deleted = await purgeWorkerEntries(
        this.env.CACHE_DIR,
        props.instanceId,
        props.workerId,
        parsed,
      );
      return { success: true, deleted };
    } catch (error) {
      throw cacheError(error);
    }
  }
}

/** Internal authenticated admin purge route (`POST /internal/admin/cache/purge`). */
export async function handleCacheAdminPurge(
  request: Request,
  env: CacheEnv,
): Promise<Response> {
  let body: unknown;
  try {
    body = await request.json();
  } catch {
    return Response.json(
      { success: false, error: "CACHE_PROTOCOL_ERROR" },
      { status: 400 },
    );
  }
  if (
    !isRecord(body) ||
    typeof body.instanceId !== "string" ||
    body.instanceId.length === 0 ||
    typeof body.workerId !== "string" ||
    body.workerId.length === 0
  ) {
    return Response.json(
      { success: false, error: "CACHE_PROTOCOL_ERROR" },
      { status: 400 },
    );
  }
  const input = body as unknown as AdminPurgeBody;
  const targetUrl =
    typeof input.targetUrl === "string"
      ? input.targetUrl
      : typeof input.url === "string"
        ? input.url
        : undefined;
  if (targetUrl !== undefined) {
    const cacheName =
      typeof input.cacheName === "string" && input.cacheName.length > 0
        ? input.cacheName
        : undefined;
    const scopedNs =
      cacheName !== undefined
        ? cacheApiNamespace(input.instanceId, input.workerId, cacheName)
        : input.versionId !== undefined || input.crossVersionCache === false
          ? automaticNamespace({
              instanceId: input.instanceId,
              workerId: input.workerId,
              versionId: input.versionId ?? "",
              entrypoint: input.entrypoint ?? "default",
              crossVersionCache: input.crossVersionCache ?? false,
            })
          : cacheApiNamespace(input.instanceId, input.workerId, undefined);
    const cacheKey =
      typeof input.cacheKey === "string" && input.cacheKey.length > 0
        ? input.cacheKey
        : undefined;
    const status = await purgeEntryInCacheDir(
      env.CACHE_DIR,
      scopedNs,
      targetUrl,
      cacheKey,
    );
    await forgetEntry(
      env.CACHE_DIR,
      input.instanceId,
      input.workerId,
      scopedNs,
      targetUrl,
      cacheKey,
    );
    const purged = status === 200;
    return Response.json({
      success: status === 200 || status === 404,
      purged,
      deleted: purged ? 1 : 0,
      status,
    });
  }
  const hasFilter =
    input.tags !== undefined ||
    input.pathPrefixes !== undefined ||
    input.purgeEverything !== undefined;
  let options: PurgeRequestOptions;
  try {
    options = hasFilter
      ? parsePurgeOptions({
          ...(input.tags === undefined ? {} : { tags: input.tags }),
          ...(input.pathPrefixes === undefined
            ? {}
            : { pathPrefixes: input.pathPrefixes }),
          ...(input.purgeEverything === undefined
            ? {}
            : { purgeEverything: input.purgeEverything }),
        })
      : { purgeEverything: true };
  } catch {
    return Response.json(
      { success: false, error: "CACHE_PROTOCOL_ERROR" },
      { status: 400 },
    );
  }
  try {
    const deleted = await purgeWorkerEntries(
      env.CACHE_DIR,
      input.instanceId,
      input.workerId,
      options,
    );
    return Response.json({ success: true, deleted });
  } catch (error) {
    const code =
      error instanceof Error
        ? Object.getOwnPropertyDescriptor(error, "stableCode")?.value
        : undefined;
    return Response.json(
      {
        success: false,
        error:
          typeof code === "string" && /^CACHE_[A-Z0-9_]{1,127}$/.test(code)
            ? code
            : "CACHE_UNAVAILABLE",
      },
      { status: 503 },
    );
  }
}

/** Internal authenticated admin stats route (`POST /internal/admin/cache/stats`). */
export async function handleCacheAdminStats(
  request: Request,
  env: CacheEnv,
): Promise<Response> {
  let filterInstance: string | undefined;
  let filterWorker: string | undefined;
  const text = await request.text();
  if (text.trim().length > 0) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
    } catch {
      return Response.json(
        { success: false, error: "CACHE_PROTOCOL_ERROR" },
        { status: 400 },
      );
    }
    if (!isRecord(parsed)) {
      return Response.json(
        { success: false, error: "CACHE_PROTOCOL_ERROR" },
        { status: 400 },
      );
    }
    if (typeof parsed.instanceId === "string" && parsed.instanceId.length > 0) {
      filterInstance = parsed.instanceId;
    }
    if (typeof parsed.workerId === "string" && parsed.workerId.length > 0) {
      filterWorker = parsed.workerId;
    }
  }
  let entries = 0;
  let bodyBytes = 0;
  const nowMs = Date.now();
  if (filterInstance !== undefined && filterWorker !== undefined) {
    const map = await loadPersistedIndex(
      env.CACHE_DIR,
      filterInstance,
      filterWorker,
    );
    if (pruneExpiredEntries(map, nowMs)) {
      await scheduleIndexPersist(env.CACHE_DIR, filterInstance, filterWorker);
    }
    entries = map.size;
    for (const entry of map.values()) bodyBytes += entry.bytes;
  } else {
    for (const [key, map] of workerIndices.entries()) {
      const [inst, worker] = key.split("\0");
      if (filterInstance !== undefined && inst !== filterInstance) continue;
      if (filterWorker !== undefined && worker !== filterWorker) continue;
      if (
        inst !== undefined &&
        worker !== undefined &&
        pruneExpiredEntries(map, nowMs)
      ) {
        await scheduleIndexPersist(env.CACHE_DIR, inst, worker);
      }
      entries += map.size;
      for (const entry of map.values()) bodyBytes += entry.bytes;
    }
  }
  return Response.json({ success: true, entries, bodyBytes });
}
