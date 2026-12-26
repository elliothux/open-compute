import { WorkerEntrypoint } from "cloudflare:workers";
import kvHandler, { type KvBuiltinEnv } from "../builtin/kv.js";

const MAX_DRAIN_BYTES = 25 * 1024 * 1024;

export interface BuiltinKvProps {
  namespace: string;
  permissions?: {
    read: boolean;
    write: boolean;
  };
}

async function drainRejectedBody(request: Request): Promise<void> {
  if (request.method !== "PUT" || !request.body || request.body.locked) return;
  const reader = request.body.getReader();
  let seen = 0;
  try {
    for (;;) {
      const next = await reader.read();
      if (next.done) break;
      seen += next.value.byteLength;
      if (seen > MAX_DRAIN_BYTES) {
        await reader.cancel();
        break;
      }
    }
  } catch {
    // Permission denial remains authoritative even if the upload stream aborts.
  } finally {
    reader.releaseLock();
  }
}

function requiredPermission(method: string): "read" | "write" {
  return method === "PUT" || method === "DELETE" ? "write" : "read";
}

function normalizeKvErrorStatusText(
  method: string,
  pathname: string,
  status: number,
  statusText: string,
): string {
  if (status === 400 && statusText === "Invalid key encoding") {
    return "Could not URL-decode key name";
  }
  if (method === "POST" && pathname === "/bulk/get") {
    if (status === 400 && statusText === "Key names must not be empty") {
      return "Key name  is not legal";
    }
    if (status === 400) {
      const illegal =
        /^Illegal key name "(\.|\.\.)"\. Please use a different name\.$/.exec(
          statusText,
        );
      if (illegal) return `Key name ${illegal[1]} is not legal`;
    }
    if (status === 414) {
      const tooLong =
        /^UTF-8 encoded length of (\d+) exceeds key length limit of 512\.$/.exec(
          statusText,
        );
      if (tooLong) return `Encoded length of ${tooLong[1]} is too long`;
    }
  }
  if (method === "GET" && pathname === "/" && status === 400) {
    const highList =
      /^(Invalid key_count_limit of \d+\. Please specify) an (integer less than 1000\.)$/.exec(
        statusText,
      );
    if (highList) return `${highList[1]} ${highList[2]}`;
  }
  if (
    method === "PUT" &&
    status === 413 &&
    /^Metadata length of \d+ exceeds limit of 1024\.$/.test(statusText)
  ) {
    return "Payload Too Large";
  }
  return statusText;
}

/**
 * Dynamic per-binding entrypoint backed by workerd's built-in `/workerd/kv.js`
 * (`KVNamespace` SQLite Durable Object + `kv-blobs` disk directory).
 */
export class BuiltinKvEntrypoint extends WorkerEntrypoint<
  KvBuiltinEnv,
  BuiltinKvProps
> {
  async fetch(request: Request): Promise<Response> {
    const props = this.ctx.props;
    if (
      !props ||
      typeof props.namespace !== "string" ||
      props.namespace.length === 0
    ) {
      await drainRejectedBody(request);
      return new Response(null, {
        status: 400,
        statusText: "KV_NAMESPACE_INVALID",
      });
    }
    const permission = requiredPermission(request.method);
    if (props.permissions && props.permissions[permission] !== true) {
      await drainRejectedBody(request);
      return new Response(null, {
        status: 403,
        statusText: "BINDING_PERMISSION_DENIED",
      });
    }
    const response = await kvHandler.fetch(request, this.env, {
      props: { namespace: props.namespace },
    });
    const statusText =
      response.status >= 400
        ? normalizeKvErrorStatusText(
            request.method,
            new URL(request.url).pathname,
            response.status,
            response.statusText,
          )
        : response.statusText;
    // Single-machine local KV does not populate an edge cache; omitting
    // CF-Cache-Status keeps getWithMetadata().cacheStatus aligned with list().
    const stripCacheStatus = response.headers.has("cf-cache-status");
    if (!stripCacheStatus && statusText === response.statusText) {
      return response;
    }
    const headers = new Headers(response.headers);
    if (stripCacheStatus) headers.delete("cf-cache-status");
    return new Response(response.body, {
      status: response.status,
      statusText,
      headers,
    });
  }
}
