import {
  cpSync,
  existsSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
} from "node:fs";
import { resolve } from "node:path";
import tailwindcss from "@tailwindcss/vite";
import { tanstackRouter } from "@tanstack/router-plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const stagedDist = resolve(import.meta.dirname, "../../.temp/dashboard-build");
const dist = resolve(import.meta.dirname, "dist");
const openapiSpecPath = resolve(
  import.meta.dirname,
  "../../openapi/open-compute-sdk.json",
);
const OPENAPI_VIRTUAL_ID = "virtual:openapi-catalog";
const RESOLVED_OPENAPI_VIRTUAL_ID = `\0${OPENAPI_VIRTUAL_ID}`;

interface RawOpenApiParameter {
  name?: string;
  in?: string;
  required?: boolean;
  description?: string;
}

interface RawOpenApiOperation {
  operationId?: string;
  summary?: string;
  description?: string;
  tags?: string[];
  parameters?: RawOpenApiParameter[];
  requestBody?: { required?: boolean };
}

function buildCompactOpenApiCatalog(): string {
  const raw = JSON.parse(readFileSync(openapiSpecPath, "utf8")) as {
    info?: { version?: string; title?: string };
    paths?: Record<string, Record<string, RawOpenApiOperation>>;
  };
  const operations: {
    id: string;
    method: string;
    path: string;
    summary: string;
    tag: string;
    pathParams: string[];
    queryParams: { name: string; required: boolean }[];
    hasBody: boolean;
  }[] = [];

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
      operations.push({
        id: op.operationId || `${upper} ${path}`,
        method: upper,
        path,
        summary: op.summary || op.description?.split("\n")[0] || "",
        tag: op.tags?.[0] ?? "",
        pathParams,
        queryParams,
        hasBody: Boolean(op.requestBody),
      });
    }
  }

  return `export const openApiVersion = ${JSON.stringify(raw.info?.version ?? "")};\nexport const openApiOperations = ${JSON.stringify(operations)};\n`;
}

const devApiOrigin = process.env.OPEN_COMPUTE_DASHBOARD_DEV_API_ORIGIN;
const devPort = Number(process.env.OPEN_COMPUTE_DASHBOARD_DEV_PORT ?? 5173);

export default defineConfig({
  base: "/operator/",
  plugins: [
    {
      name: "openapi-catalog-virtual",
      resolveId(id) {
        if (id === OPENAPI_VIRTUAL_ID) return RESOLVED_OPENAPI_VIRTUAL_ID;
        return null;
      },
      load(id) {
        if (id === RESOLVED_OPENAPI_VIRTUAL_ID) {
          return buildCompactOpenApiCatalog();
        }
        return null;
      },
    },
    tanstackRouter({
      target: "react",
      autoCodeSplitting: true,
      routesDirectory: resolve(import.meta.dirname, "src/routes"),
      generatedRouteTree: resolve(import.meta.dirname, "src/route-tree.gen.ts"),
    }),
    react(),
    tailwindcss(),
    {
      name: "stable-dashboard-assets",
      apply: "build",
      writeBundle() {
        // Cargo watches files and directories, so leave identical assets in place.
        if (existsSync(dist)) {
          for (const name of readdirSync(dist, {
            recursive: true,
            encoding: "utf8",
          }).reverse()) {
            const source = resolve(stagedDist, name);
            const destination = resolve(dist, name);
            if (
              !existsSync(source) ||
              statSync(source).isDirectory() !==
                statSync(destination).isDirectory()
            ) {
              rmSync(destination, { recursive: true, force: true });
            }
          }
        }
        cpSync(stagedDist, dist, {
          recursive: true,
          force: true,
          filter: (source, destination) =>
            statSync(source).isDirectory() ||
            !existsSync(destination) ||
            !readFileSync(source).equals(readFileSync(destination)),
        });
      },
    },
  ],
  build: {
    sourcemap: false,
    outDir: stagedDist,
    emptyOutDir: true,
  },
  server: {
    port: devPort,
    strictPort: devApiOrigin !== undefined,
    ...(devApiOrigin === undefined
      ? {}
      : {
          proxy: {
            "/client/v4": {
              target: devApiOrigin,
              ws: true,
              changeOrigin: true,
            },
            "/operator/session": { target: devApiOrigin, changeOrigin: true },
            "/operator/api": { target: devApiOrigin, changeOrigin: true },
          },
        }),
  },
});
