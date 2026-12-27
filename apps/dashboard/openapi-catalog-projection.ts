import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

const defaultOpenApiSpecPath = resolve(
  import.meta.dirname,
  "../../openapi/open-compute-sdk.json",
);
const defaultCapabilityContractPath = resolve(
  import.meta.dirname,
  "../../openapi/p6-capability.json",
);

interface RawOpenApiParameter {
  name?: string;
  in?: string;
  required?: boolean;
  description?: string;
}

interface RawOpenApiRequestBody {
  $ref?: string;
  required?: boolean;
  content?: Record<string, unknown>;
}

interface RawOpenApiOperation {
  operationId?: string;
  summary?: string;
  description?: string;
  tags?: string[];
  parameters?: RawOpenApiParameter[];
  requestBody?: RawOpenApiRequestBody;
}

interface RawCapabilityRoute {
  id?: string;
  method?: string;
  path?: string;
  operationId?: string;
  group?: string;
  requestMediaType?: string;
  constraint?: string;
}

const REQUEST_BODY_REF_PREFIX = "#/components/requestBodies/";

function capabilityMediaTypes(mediaType: string | undefined): string[] {
  if (!mediaType || mediaType === "none") return [];
  if (mediaType === "json") return ["application/json"];
  if (mediaType === "multipart") return ["multipart/form-data"];
  if (mediaType === "ndjson") return ["application/x-ndjson"];
  if (mediaType === "binary" || mediaType === "octet-stream") {
    return ["application/octet-stream"];
  }
  return [mediaType];
}

function resolveRequestBodyContentTypes(
  requestBody: RawOpenApiRequestBody | undefined,
  requestBodies: Record<string, RawOpenApiRequestBody> | undefined,
): string[] {
  if (!requestBody) return [];
  const ref = requestBody.$ref;
  const resolved =
    typeof ref === "string" && ref.startsWith(REQUEST_BODY_REF_PREFIX)
      ? requestBodies?.[
          decodeURIComponent(ref.slice(REQUEST_BODY_REF_PREFIX.length))
        ]
      : requestBody;
  return resolved?.content ? Object.keys(resolved.content) : [];
}

/** Build the compact OpenAPI catalog data from open-compute-sdk.json and p6-capability.json. */
export function buildCompactOpenApiCatalogData(
  openapiSpecPath = defaultOpenApiSpecPath,
  capabilityContractPath = defaultCapabilityContractPath,
) {
  const raw = JSON.parse(readFileSync(openapiSpecPath, "utf8")) as {
    info?: { version?: string; title?: string };
    paths?: Record<string, Record<string, RawOpenApiOperation>>;
    components?: { requestBodies?: Record<string, RawOpenApiRequestBody> };
  };
  const requestBodies = raw.components?.requestBodies;
  const operations: {
    id: string;
    method: string;
    path: string;
    summary: string;
    tag: string;
    pathParams: string[];
    queryParams: { name: string; required: boolean }[];
    hasBody: boolean;
    contentTypes: string[];
  }[] = [];
  const seenMethodPaths = new Set<string>();

  for (const [path, methods] of Object.entries(raw.paths ?? {})) {
    for (const [method, op] of Object.entries(methods)) {
      const upper = method.toUpperCase();
      if (!["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"].includes(upper)) {
        continue;
      }
      const params = Array.isArray(op.parameters) ? op.parameters : [];
      const pathParams = [
        ...new Set([
          ...params
            .filter((p) => p.in === "path" && typeof p.name === "string")
            .map((p) => p.name!),
          ...[...path.matchAll(/\{([^}]+)\}/g)].map((m) => m[1]!),
        ]),
      ];
      const queryParams = params
        .filter((p) => p.in === "query" && typeof p.name === "string")
        .map((p) => ({ name: p.name!, required: Boolean(p.required) }));
      const contentTypes = resolveRequestBodyContentTypes(
        op.requestBody,
        requestBodies,
      );
      seenMethodPaths.add(`${upper} ${path}`);
      operations.push({
        id: op.operationId || `${upper} ${path}`,
        method: upper,
        path,
        summary: op.summary || op.description?.split("\n")[0] || "",
        tag: op.tags?.[0] ?? "",
        pathParams,
        queryParams,
        hasBody: Boolean(op.requestBody),
        contentTypes,
      });
    }
  }

  if (existsSync(capabilityContractPath)) {
    const contract = JSON.parse(
      readFileSync(capabilityContractPath, "utf8"),
    ) as { managementApi?: { routes?: RawCapabilityRoute[] } };
    for (const route of contract.managementApi?.routes ?? []) {
      const upper = route.method?.toUpperCase();
      const path = route.path;
      if (!upper || !path || seenMethodPaths.has(`${upper} ${path}`)) continue;
      const contentTypes = capabilityMediaTypes(route.requestMediaType);
      seenMethodPaths.add(`${upper} ${path}`);
      operations.push({
        id: route.operationId || route.id || `${upper} ${path}`,
        method: upper,
        path,
        summary: route.constraint ?? "",
        tag: route.group ?? "",
        pathParams: [
          ...new Set([...path.matchAll(/\{([^}]+)\}/g)].map((m) => m[1]!)),
        ],
        queryParams: [],
        hasBody: contentTypes.length > 0,
        contentTypes,
      });
    }
  }

  return {
    version: raw.info?.version ?? "",
    operations,
  };
}
