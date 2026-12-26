import { WorkerEntrypoint } from "cloudflare:workers";
import type { AssetBindingProps } from "../bindings/protocol.js";
import type {
  LoaderEnv,
  RuntimeAssetEntry,
  RuntimeAssetManifest,
  RuntimeAssetRouting,
  RuntimeAssets,
} from "../loader/protocol.js";
import { bindingError, isRecord, resolveSnapshot } from "../loader/shared.js";

const SHA256_HEX = /^[0-9a-f]{64}$/;
const MAX_CACHED_VERSION_ASSETS = 512;

interface IndexedAssets {
  assets: RuntimeAssets;
  byPath: Map<string, RuntimeAssetEntry>;
}

const versionAssetsCache = new Map<string, IndexedAssets>();

function assetCacheKey(versionId: string, descriptorSha256: string): string {
  return `${versionId}\0${descriptorSha256}`;
}

/** Register validated version assets for in-process `ASSETS_DISK` serving. */
export function registerVersionAssets(
  versionId: string,
  descriptorSha256: string,
  assets: RuntimeAssets,
): void {
  const key = assetCacheKey(versionId, descriptorSha256);
  const existing = versionAssetsCache.get(key);
  if (existing) {
    versionAssetsCache.delete(key);
    versionAssetsCache.set(key, existing);
    return;
  }
  const byPath = new Map<string, RuntimeAssetEntry>();
  for (const entry of assets.manifest.entries) {
    byPath.set(entry.path, entry);
  }
  versionAssetsCache.set(key, { assets, byPath });
  while (versionAssetsCache.size > MAX_CACHED_VERSION_ASSETS) {
    const oldest = versionAssetsCache.keys().next().value;
    if (oldest === undefined) break;
    versionAssetsCache.delete(oldest);
  }
}

function lookupVersionAssets(
  versionId: string,
  descriptorSha256: string,
): IndexedAssets | undefined {
  const key = assetCacheKey(versionId, descriptorSha256);
  const found = versionAssetsCache.get(key);
  if (!found) return undefined;
  versionAssetsCache.delete(key);
  versionAssetsCache.set(key, found);
  return found;
}

/** Clear cached asset manifests (tests only). */
export function clearVersionAssetsCache(): void {
  versionAssetsCache.clear();
}

export interface AssetResponsePlan {
  status: number;
  entry?: RuntimeAssetEntry;
  headers: Map<string, string>;
  head: boolean;
}

type Selection =
  | { kind: "entry"; entry: RuntimeAssetEntry }
  | { kind: "redirect"; location: string }
  | { kind: "missing" };

function trailing(path: string): string {
  return path === "/" ? "/" : `${path}/`;
}

function splitPath(value: string): [string, string | undefined] {
  const index = value.indexOf("?");
  return index < 0 ? [value, undefined] : [value.slice(0, index), value.slice(index + 1)];
}

function redirectLocation(
  destination: string,
  query: string | undefined,
): string {
  if (destination.includes("?") || query === undefined) return destination;
  return `${destination}?${query}`;
}

function ifNoneMatch(headerValue: string | null, etag: string): boolean {
  if (headerValue === null) return false;
  for (const raw of headerValue.split(",")) {
    const candidate = raw.trim();
    if (
      candidate === "*" ||
      candidate === etag ||
      candidate === `W/${etag}`
    ) {
      return true;
    }
  }
  return false;
}

function matchText(
  pattern: string,
  target: string,
  patternAt: number,
  targetAt: number,
  captures: Map<string, string>,
): Map<string, string> | null {
  if (patternAt === pattern.length) {
    return targetAt === target.length ? new Map(captures) : null;
  }
  const ch = pattern[patternAt]!;
  if (ch === "*") {
    const hadPrevious = captures.has("splat");
    const previous = captures.get("splat");
    for (let end = target.length; end >= targetAt; end--) {
      captures.set("splat", target.slice(targetAt, end));
      const matched = matchText(pattern, target, patternAt + 1, end, captures);
      if (matched !== null) return matched;
    }
    if (hadPrevious && previous !== undefined) captures.set("splat", previous);
    else captures.delete("splat");
    return null;
  }
  if (ch === ":") {
    let nameEnd = patternAt + 1;
    while (
      nameEnd < pattern.length &&
      /[A-Za-z0-9_]/.test(pattern[nameEnd]!)
    ) {
      nameEnd += 1;
    }
    const name = pattern.slice(patternAt + 1, nameEnd);
    const hostPlaceholder = !pattern.slice(0, patternAt).includes("/");
    const delimiter = hostPlaceholder ? "." : "/";
    const delimIndex = target.indexOf(delimiter, targetAt);
    const end = delimIndex < 0 ? target.length : delimIndex;
    if (end === targetAt) return null;
    const hadPrevious = captures.has(name);
    const previous = captures.get(name);
    captures.set(name, target.slice(targetAt, end));
    const matched = matchText(pattern, target, nameEnd, end, captures);
    if (hadPrevious && previous !== undefined) captures.set(name, previous);
    else captures.delete(name);
    return matched;
  }
  if (targetAt < target.length && target[targetAt] === ch) {
    return matchText(pattern, target, patternAt + 1, targetAt + 1, captures);
  }
  return null;
}

function matchRule(
  pattern: string,
  host: string,
  path: string,
): Map<string, string> | null {
  if (pattern.startsWith("https://")) {
    return matchText(pattern.slice(8), `${host}${path}`, 0, 0, new Map());
  }
  return matchText(pattern, path, 0, 0, new Map());
}

function substitute(value: string, captures: Map<string, string>): string {
  const sortedNames = [...captures.keys()].sort();
  let result = value;
  for (const name of sortedNames) {
    result = result.replaceAll(`:${name}`, captures.get(name)!);
  }
  return result;
}

function selectAsset(
  byPath: Map<string, RuntimeAssetEntry>,
  handling: RuntimeAssetRouting["htmlHandling"],
  path: string,
): Selection {
  if (handling === "none") {
    const entry = byPath.get(path);
    return entry ? { kind: "entry", entry } : { kind: "missing" };
  }
  if (handling === "auto-trailing-slash") {
    const suffix = path.endsWith("/index.html")
      ? "/index.html"
      : path.endsWith("/index")
        ? "/index"
        : path.endsWith(".html")
          ? ".html"
          : undefined;
    if (suffix !== undefined) {
      const raw = path.slice(0, -suffix.length);
      const alias = raw || "/";
      const fileCandidate = `${alias}.html`;
      const indexCandidate =
        alias === "/" ? "/index.html" : `${alias}/index.html`;
      if (byPath.has(fileCandidate) || byPath.has(indexCandidate)) {
        return { kind: "redirect", location: alias };
      }
    }
  }
  const trimmed = path.replace(/\/+$/, "");
  const root = trimmed || "/";
  const withoutHtml = root.endsWith(".html") ? root.slice(0, -5) : root;
  const withoutIndex = withoutHtml.endsWith("/index")
    ? withoutHtml.slice(0, -6)
    : withoutHtml;
  const canonicalStem = withoutIndex || "/";
  const fileCandidate = `${canonicalStem}.html`;
  const indexCandidate =
    canonicalStem === "/" ? "/index.html" : `${canonicalStem}/index.html`;
  const file = byPath.get(fileCandidate);
  const index = byPath.get(indexCandidate);
  let entry: RuntimeAssetEntry | undefined;
  let canonical = path;
  switch (handling) {
    case "auto-trailing-slash":
      if (file) {
        entry = file;
        canonical = canonicalStem;
      } else if (index) {
        entry = index;
        canonical = trailing(canonicalStem);
      } else {
        entry = byPath.get(path);
      }
      break;
    case "force-trailing-slash":
      if (file ?? index) {
        entry = file ?? index;
        canonical = trailing(canonicalStem);
      } else {
        entry = byPath.get(path);
      }
      break;
    case "drop-trailing-slash":
      if (file ?? index) {
        entry = file ?? index;
        canonical = canonicalStem;
      } else {
        entry = byPath.get(path);
      }
      break;
  }
  if (!entry) return { kind: "missing" };
  if (path !== canonical) return { kind: "redirect", location: canonical };
  return { kind: "entry", entry };
}

function missingEntry(
  byPath: Map<string, RuntimeAssetEntry>,
  handling: RuntimeAssetRouting["notFoundHandling"],
  requestPath: string,
): [number, RuntimeAssetEntry | undefined] {
  switch (handling) {
    case "none":
      return [404, undefined];
    case "single-page-application":
      return [200, byPath.get("/index.html")];
    case "404-page": {
      let parent = requestPath.replace(/\/+$/, "");
      for (;;) {
        const slash = parent.lastIndexOf("/");
        parent = slash <= 0 ? "" : parent.slice(0, slash);
        const candidate = parent === "" ? "/404.html" : `${parent}/404.html`;
        const entry = byPath.get(candidate);
        if (entry) return [404, entry];
        if (parent === "") return [404, undefined];
      }
    }
  }
}

function applyHeaders(
  headers: Map<string, string>,
  routing: RuntimeAssetRouting,
  host: string,
  path: string,
): void {
  const custom = new Set<string>();
  for (const rule of routing.headers) {
    const captures = matchRule(rule.pattern, host, path);
    if (captures === null) continue;
    for (const operation of rule.operations) {
      if (operation.value === null || operation.value === undefined) {
        headers.delete(operation.name);
        custom.add(operation.name);
      } else {
        const rendered = substitute(operation.value, captures);
        if (!custom.has(operation.name)) {
          headers.set(operation.name, rendered);
          custom.add(operation.name);
        } else {
          const existing = headers.get(operation.name);
          headers.set(
            operation.name,
            existing === undefined ? rendered : `${existing}, ${rendered}`,
          );
        }
      }
    }
  }
}

/** Pure static-asset response planning matching Cloudflare Workers Assets semantics. */
export function planAssetResponse(
  manifest: RuntimeAssetManifest,
  routing: RuntimeAssetRouting,
  request: Request,
  preindexed?: Map<string, RuntimeAssetEntry>,
): AssetResponsePlan {
  let url: URL;
  try {
    url = new URL(request.url);
  } catch {
    throw bindingError("BINDING_PROTOCOL_ERROR");
  }
  if (
    (url.protocol !== "http:" && url.protocol !== "https:") ||
    url.username !== "" ||
    url.password !== "" ||
    url.hostname === ""
  ) {
    throw bindingError("BINDING_PROTOCOL_ERROR");
  }
  const method = request.method;
  const head = method === "HEAD";
  if (method !== "GET" && method !== "HEAD") {
    return { status: 405, headers: new Map(), head };
  }
  const byPath =
    preindexed ??
    new Map(manifest.entries.map((entry) => [entry.path, entry] as const));
  const host = url.hostname;
  const query = url.search.length > 0 ? url.search.slice(1) : undefined;
  let path = url.pathname;

  for (const redirect of routing.redirects) {
    const captures = matchRule(redirect.from, host, path);
    if (captures === null) continue;
    const destination = substitute(redirect.to, captures);
    if (redirect.status === 200) {
      path = splitPath(destination)[0];
      break;
    }
    const headers = new Map<string, string>([
      ["location", redirectLocation(destination, query)],
    ]);
    return { status: redirect.status, headers, head };
  }

  const selected = selectAsset(byPath, routing.htmlHandling, path);
  let status: number;
  let entry: RuntimeAssetEntry | undefined;
  if (selected.kind === "entry") {
    status = 200;
    entry = selected.entry;
  } else if (selected.kind === "redirect") {
    const headers = new Map<string, string>([
      ["location", redirectLocation(selected.location, query)],
    ]);
    return { status: 307, headers, head };
  } else {
    [status, entry] = missingEntry(byPath, routing.notFoundHandling, path);
  }

  if (!entry) {
    return { status, headers: new Map(), head };
  }

  const etag = `"oc-${entry.sha256}"`;
  const notModified = ifNoneMatch(request.headers.get("if-none-match"), etag);
  const headers = new Map<string, string>([
    ["content-type", entry.contentType],
    ["etag", etag],
  ]);
  if (!request.headers.has("authorization") && !request.headers.has("range")) {
    headers.set("cache-control", "public, max-age=0, must-revalidate");
  }
  if (!notModified) {
    headers.set("content-length", String(entry.size));
  }
  applyHeaders(headers, routing, host, path);
  return {
    status: notModified ? 304 : status,
    ...(notModified ? {} : { entry }),
    headers,
    head,
  };
}

function verifySizedStream(
  source: ReadableStream<Uint8Array>,
  expectedSize: number,
): ReadableStream<Uint8Array> {
  let observed = 0;
  return source.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        observed += chunk.byteLength;
        if (observed > expectedSize) {
          controller.error(bindingError("ASSET_INTEGRITY_ERROR"));
          return;
        }
        controller.enqueue(chunk);
      },
      flush(controller) {
        if (observed !== expectedSize) {
          controller.error(bindingError("ASSET_INTEGRITY_ERROR"));
        }
      },
    }),
  );
}

/** Serve one planned static asset response directly from read-only `ASSETS_DISK`. */
export async function serveAssetFromDisk(
  assetsDisk: Fetcher,
  plan: AssetResponsePlan,
): Promise<Response> {
  const headers = new Headers();
  for (const [name, value] of plan.headers) {
    headers.set(name, value);
  }
  const entry = plan.entry;
  if (!entry) {
    return new Response(null, { status: plan.status, headers });
  }
  if (
    !SHA256_HEX.test(entry.sha256) ||
    !Number.isSafeInteger(entry.size) ||
    entry.size < 0
  ) {
    throw bindingError("ASSET_INTEGRITY_ERROR");
  }

  const assetUrl = `http://assets/${entry.sha256}`;
  if (plan.head) {
    const diskRes = await assetsDisk.fetch(assetUrl, { method: "HEAD" });
    if (!diskRes.ok) {
      throw bindingError("ASSET_STORAGE_UNAVAILABLE");
    }
    const diskLength = diskRes.headers.get("content-length");
    if (diskLength !== null && Number(diskLength) !== entry.size) {
      throw bindingError("ASSET_INTEGRITY_ERROR");
    }
    const representationLength = headers.get("content-length");
    if (representationLength !== null) {
      headers.set(
        "x-open-compute-asset-representation-length",
        representationLength,
      );
    }
    const response = new Response(null, { status: plan.status, headers });
    if (representationLength !== null) {
      response.headers.set("content-length", representationLength);
    }
    return response;
  }

  const diskRes = await assetsDisk.fetch(assetUrl, { method: "GET" });
  if (!diskRes.ok) {
    await diskRes.body?.cancel().catch(() => undefined);
    throw bindingError("ASSET_STORAGE_UNAVAILABLE");
  }
  const diskLength = diskRes.headers.get("content-length");
  if (diskLength !== null && Number(diskLength) !== entry.size) {
    await diskRes.body?.cancel().catch(() => undefined);
    throw bindingError("ASSET_INTEGRITY_ERROR");
  }
  if (entry.size === 0) {
    await diskRes.body?.cancel().catch(() => undefined);
    return new Response(new Uint8Array(0), { status: plan.status, headers });
  }
  if (!diskRes.body) {
    throw bindingError("ASSET_INTEGRITY_ERROR");
  }
  return new Response(verifySizedStream(diskRes.body, entry.size), {
    status: plan.status,
    headers,
  });
}

/** Version-scoped Static Assets transport backed directly by read-only `ASSETS_DISK`. */
export class AssetTransport extends WorkerEntrypoint<
  LoaderEnv,
  AssetBindingProps
> {
  #props(): AssetBindingProps {
    const props = this.ctx.props;
    if (
      !props ||
      typeof props.versionId !== "string" ||
      typeof props.descriptorSha256 !== "string" ||
      !SHA256_HEX.test(props.descriptorSha256)
    ) {
      throw bindingError("VERSION_INVARIANT_VIOLATION");
    }
    return props;
  }

  async #resolveAssets(props: AssetBindingProps): Promise<IndexedAssets> {
    const cached = lookupVersionAssets(props.versionId, props.descriptorSha256);
    if (cached) return cached;
    if (typeof props.loaderKey === "string") {
      const snapshot = await resolveSnapshot(
        this.env,
        {
          loaderKey: props.loaderKey,
          expected: props.descriptorSha256,
          ...(props.routeGeneration === undefined
            ? {}
            : { routeGeneration: props.routeGeneration }),
        },
        "runtime",
      );
      if (snapshot.assets) {
        registerVersionAssets(
          props.versionId,
          props.descriptorSha256,
          snapshot.assets,
        );
        const refreshed = lookupVersionAssets(
          props.versionId,
          props.descriptorSha256,
        );
        if (refreshed) return refreshed;
      }
    }
    throw bindingError("VERSION_INVARIANT_VIOLATION");
  }

  async fetchAsset(input: unknown): Promise<Response> {
    if (
      !isRecord(input) ||
      typeof input.url !== "string" ||
      typeof input.method !== "string" ||
      !Array.isArray(input.headers) ||
      input.headers.length > 256
    ) {
      throw bindingError("BINDING_PROTOCOL_ERROR");
    }
    const headers = new Headers();
    for (const pair of input.headers) {
      if (
        !Array.isArray(pair) ||
        pair.length !== 2 ||
        typeof pair[0] !== "string" ||
        typeof pair[1] !== "string"
      ) {
        throw bindingError("BINDING_PROTOCOL_ERROR");
      }
      headers.append(pair[0], pair[1]);
    }
    return this.#fetch(
      new Request(input.url, { method: input.method, headers }),
    );
  }

  fetch(request: Request): Promise<Response> {
    return this.#fetch(request);
  }

  async #fetch(request: Request): Promise<Response> {
    const props = this.#props();
    if (!this.env.ASSETS_DISK) {
      throw bindingError("ASSET_STORAGE_UNAVAILABLE");
    }
    const indexed = await this.#resolveAssets(props);
    const plan = planAssetResponse(
      indexed.assets.manifest,
      indexed.assets.routing,
      request,
      indexed.byPath,
    );
    return serveAssetFromDisk(this.env.ASSETS_DISK, plan);
  }
}
