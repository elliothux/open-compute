import type { CompactOpenApiOperation } from "virtual:openapi-catalog";
import type { Capabilities } from "@open-compute/sdk";

export type ExplorerProductGroup =
  | "Containers"
  | "Artifacts"
  | "Workers"
  | "KV"
  | "D1"
  | "R2"
  | "Queues"
  | "Workflows"
  | "Vectorize"
  | "AI Search"
  | "Platform"
  | "Accounts";

export type CapabilitySupport =
  "supported" | "supported_with_deviation" | "unsupported";

export interface ExplorerOperation extends CompactOpenApiOperation {
  group: ExplorerProductGroup;
  isWrite: boolean;
  support: CapabilitySupport;
  dependencies: readonly string[];
}

const SENSITIVE_KEY_PATTERN =
  /(secret|token|password|passwd|private[_-]?key|api[_-]?key|credential|cookie|jwt|auth)/i;

/** Recursively redact sensitive keys from JSON payloads before rendering or logging. */
export function redactSensitiveValues(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map((item) => redactSensitiveValues(item));
  }
  if (value !== null && typeof value === "object") {
    const output: Record<string, unknown> = {};
    for (const [key, entry] of Object.entries(value)) {
      if (SENSITIVE_KEY_PATTERN.test(key)) {
        output[key] = "[REDACTED]";
      } else {
        output[key] = redactSensitiveValues(entry);
      }
    }
    return output;
  }
  return value;
}

export function classifyOperationGroup(path: string): ExplorerProductGroup {
  if (path.includes("/containers/")) return "Containers";
  if (path.includes("/artifacts/")) return "Artifacts";
  if (path.includes("/ai-search/")) return "AI Search";
  if (path.includes("/vectorize/")) return "Vectorize";
  if (path.includes("/workflows")) return "Workflows";
  if (path.includes("/queues")) return "Queues";
  if (path.includes("/storage/kv/")) return "KV";
  if (path.includes("/d1/")) return "D1";
  if (path.includes("/r2/")) return "R2";
  if (path.includes("/workers/")) return "Workers";
  if (path.includes("/open-compute/")) return "Platform";
  return "Accounts";
}

export function operationDependencies(
  path: string,
  capabilities: Capabilities | undefined,
): string[] {
  const deps: string[] = [];
  if (path.includes("/containers/")) {
    deps.push("Requires Containers Broker & OCI runtime");
  }
  if (path.includes("/artifacts/")) {
    deps.push("Requires Artifacts Git storage enabled");
  }
  if (path.includes("/ai-search/")) {
    deps.push(
      capabilities?.configuration.ai_search
        ? "AI Search configured"
        : "Requires AI Search provider configuration",
    );
  }
  return deps;
}

function normalizeEndpointKey(method: string, path: string): string {
  return `${method.toUpperCase()} /client/v4${path}`;
}

export function resolveOperationSupport(
  op: CompactOpenApiOperation,
  capabilities: Capabilities | undefined,
): CapabilitySupport {
  if (!capabilities) return "supported";
  const endpoints = capabilities.endpoints;
  const direct =
    endpoints[normalizeEndpointKey(op.method, op.path)] ??
    endpoints[`${op.method.toUpperCase()} ${op.path}`] ??
    endpoints[op.path];
  if (direct) return direct;
  if (
    op.path.includes("/ai-search/") &&
    !capabilities.configuration.ai_search
  ) {
    return "unsupported";
  }
  return "supported";
}

export function enrichOpenApiOperations(
  operations: readonly CompactOpenApiOperation[],
  capabilities: Capabilities | undefined,
): ExplorerOperation[] {
  return operations.map((op) => ({
    ...op,
    group: classifyOperationGroup(op.path),
    isWrite: !["GET", "HEAD"].includes(op.method.toUpperCase()),
    support: resolveOperationSupport(op, capabilities),
    dependencies: operationDependencies(op.path, capabilities),
  }));
}

export function buildExplorerRequestUrl(
  path: string,
  pathParams: Record<string, string>,
  queryParams: Record<string, string>,
): string {
  const resolvedPath = path.replaceAll(/\{([^}]+)\}/g, (_match, name: string) =>
    encodeURIComponent(pathParams[name]?.trim() || `{${name}}`),
  );
  const url = new URL(`/client/v4${resolvedPath}`, window.location.origin);
  for (const [key, value] of Object.entries(queryParams)) {
    if (value.trim()) {
      url.searchParams.set(key, value.trim());
    }
  }
  return `${url.pathname}${url.search}`;
}
