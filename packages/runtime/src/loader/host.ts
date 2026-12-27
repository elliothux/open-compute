import { handleCacheAdminPurge, handleCacheAdminStats } from "../cache/host.js";
import { D1_ADMIN_PATHS, handleD1Admin } from "../d1/admin.js";
import { handleKvAdmin, KV_ADMIN_PATHS } from "../kv/admin.js";
import { handleWorkflow } from "../workflows/host.js";
import {
  handleDispatch,
  handleQueue,
  handleScheduled,
  validateDurableObjectClass,
} from "./dispatch.js";
import { revokeWorkerLoaders } from "./namespaces.js";
import type { LoaderEnv } from "./protocol.js";
import { preparePython } from "./python-prepare.js";

export { BuiltinD1Entrypoint } from "../d1/host.js";
export { BuiltinKvEntrypoint } from "../kv/host.js";

export { modulesFor } from "./modules.js";
export {
  AlarmIndex,
  ArtifactsTransport,
  AssetTransport,
  DoTransport,
  ObservabilityTail,
  QueueTransport,
  R2Transport,
} from "./transports.js";

export { tenantEnv } from "./bindings.js";
export { WorkflowBindingTransport } from "../workflows/binding.js";

export {
  bindingError,
  doPolicy,
  resolveSnapshot,
  snapshotWorkerCode,
  tenantGlobalOutbound,
} from "./shared.js";
export {
  DispatchCompletion,
  DynamicServiceDispatcher,
  ExtensionCacheTransport,
  PrivateHttpTransport,
  ServiceBackgroundSignal,
  ServiceFetchCompletion,
} from "../services/transport.js";
export { ScopedCacheTransport } from "../cache/host.js";
export { ImageTransport } from "../images/host.js";
export { BrowserTransport } from "../browser/host.js";
export { AiTransport } from "../ai/host.js";
export { VectorizeTransport } from "../vectorize/host.js";
export { AiSearchTransport } from "../ai-search/host.js";
export default {
  async fetch(
    request: Request,
    env: LoaderEnv,
    ctx: ExecutionContext,
  ): Promise<Response> {
    const path = new URL(request.url).pathname;
    if (request.method === "POST" && path === "/internal/prepare-python")
      return preparePython(request, env, ctx);
    if (
      request.method === "POST" &&
      path === "/internal/worker-loaders/revoke"
    ) {
      return revokeWorkerLoaders(request, env.WORKER_LOADER_FACTORY);
    }
    if (request.method === "POST" && path === "/internal/admin/cache/purge") {
      return handleCacheAdminPurge(request, env);
    }
    if (request.method === "POST" && path === "/internal/admin/cache/stats") {
      return handleCacheAdminStats(request, env);
    }
    if (request.method === "POST" && KV_ADMIN_PATHS.has(path)) {
      return handleKvAdmin(request, env);
    }
    if (request.method === "POST" && D1_ADMIN_PATHS.has(path)) {
      return handleD1Admin(request, env);
    }
    if (
      request.method === "POST" &&
      ["/internal/workflow", "/internal/validate-workflow"].includes(path)
    ) {
      return handleWorkflow(
        request,
        env,
        ctx,
        path === "/internal/validate-workflow",
      );
    }
    if (
      path === "/internal/dispatch" &&
      (request.method === "POST" ||
        (request.method === "GET" &&
          request.headers.get("upgrade")?.toLowerCase() === "websocket"))
    ) {
      return handleDispatch(request, env, ctx, false);
    }
    if (request.method === "POST" && path === "/internal/queue") {
      return handleQueue(request, env, ctx);
    }
    if (request.method === "POST" && path === "/internal/scheduled") {
      return handleScheduled(request, env, ctx);
    }
    if (
      request.method === "POST" &&
      ["/internal/validate", "/internal/probe"].includes(path)
    )
      return handleDispatch(
        request,
        env,
        ctx,
        true,
        path === "/internal/probe",
      );
    if (request.method === "POST" && path === "/internal/validate-do") {
      return validateDurableObjectClass(request, env);
    }
    return new Response(null, { status: 404 });
  },
};
