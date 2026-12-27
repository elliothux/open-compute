import {
  RpcStub,
  RpcTarget,
  waitUntil,
  WorkerEntrypoint,
} from "cloudflare:workers";
import { registerVersionAssets } from "../assets/host.js";
import { routeDefaultHttp } from "../assets/router.js";
import type { BindingEnv, ServiceBindingProps } from "../bindings/protocol.js";
import { tenantEnv } from "../loader/bindings.js";
import { modulesFor } from "../loader/modules.js";
import { PRIVATE_POLICY, type WorkerPolicy } from "../loader/policy.js";
import type {
  LoaderEnv,
  NativeHostExtensionPort,
  RuntimeSnapshot,
} from "../loader/protocol.js";
import {
  assembleOnce,
  bindingError,
  doPolicy,
  INTERNAL_HEADERS,
  resolveSnapshot,
  snapshotWorkerCode,
  tenantGlobalOutbound,
} from "../loader/shared.js";
import { observedEntrypoint } from "../observability/collector.js";
import {
  inboundSocketTargetAddress,
  tunnelSockets,
} from "../sockets/tunnel.js";
import { retryServiceControl, serviceControl } from "./control.js";
import { serviceDeadline, serviceDeadlineAt } from "./deadline.js";
import { appendServiceWebSocketHandoff } from "./websocket-handoff.js";

const MAX_SERVICE_DEPTH = 16;

const RPC_RESERVED = new Set([
  "then",
  "catch",
  "finally",
  "fetch",
  "connect",
  "scheduled",
  "queue",
  "tail",
  "constructor",
  "__proto__",
  "dup",
  "toJSON",
  "valueOf",
  "toString",
  "ctx",
  "env",
]);

interface ServiceAdmission {
  handle: string;
  frame: string;
  callerFrame: string;
  deadlineMs: number;
  target:
    | {
        kind: "worker";
        loaderKey: string;
        workerCodeSha256: string;
        routeGeneration: number;
        contentKind: "worker" | "assets_only";
        entrypoint?: string;
        props?: Record<string, unknown>;
      }
    | {
        kind: "extension";
        loaderKey: string;
        mainModule: string;
        moduleBase64: string;
        sessionIdentity: string;
        entrypoint?: string;
        props?: Record<string, unknown>;
      }
    | {
        kind: "private_http";
        sessionIdentity: string;
      };
}

interface ServiceTargetContext {
  scopeId: string;
  frame: string;
  completion?: Fetcher;
  backgroundSignal?: Fetcher;
  rpcGetter?: boolean;
  serviceBindings?: Record<string, Fetcher>;
}

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function serviceObject(value: unknown): value is object {
  return (
    value !== null && (typeof value === "object" || typeof value === "function")
  );
}

function serviceCallable(
  value: unknown,
): value is (...args: unknown[]) => unknown {
  return typeof value === "function";
}

const RpcStubCtor: unknown = RpcStub;

function isRpcStubValue(value: unknown): value is object & {
  dup?: () => unknown;
  [Symbol.dispose]?: () => void;
} {
  if (!serviceObject(value)) return false;
  if (
    typeof RpcStubCtor === "function" &&
    value instanceof (RpcStubCtor as new (...args: unknown[]) => object)
  ) {
    return true;
  }
  const candidate = value as Record<PropertyKey, unknown>;
  return (
    typeof candidate.dup === "function" &&
    typeof candidate[Symbol.dispose] === "function"
  );
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (value === null || typeof value !== "object" || Array.isArray(value))
    return false;
  const proto: unknown = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

async function completeInvocation(
  env: BindingEnv,
  handle: string,
  callerFrame: string,
  closeRoot = true,
): Promise<void> {
  try {
    await retryServiceControl(env, "/internal/services/v1/complete", {
      handle,
    });
  } finally {
    if (closeRoot) {
      await retryServiceControl(env, "/internal/services/v1/root/complete", {
        frame: callerFrame,
      }).catch(() => undefined);
    }
  }
}

async function finalizeServiceConnect(
  env: BindingEnv,
  admission: ServiceAdmission,
  closeRoot = true,
): Promise<void> {
  if (!closeRoot) {
    await retryServiceControl(env, "/internal/services/v1/complete", {
      handle: admission.handle,
    });
    return;
  }
  await retryServiceControl(env, "/internal/services/v1/connect/finalize", {
    handle: admission.handle,
    callerFrame: admission.callerFrame,
  });
}

class ServiceDrain {
  readonly #env: BindingEnv;
  readonly #handle: string;
  readonly #callerFrame: string;
  readonly #closeRoot: boolean;
  #background = false;
  #result = false;
  #completed = false;
  #fallbackAbort: AbortController | undefined;

  constructor(
    env: BindingEnv,
    handle: string,
    callerFrame: string,
    closeRoot = true,
  ) {
    this.#env = env;
    this.#handle = handle;
    this.#callerFrame = callerFrame;
    this.#closeRoot = closeRoot;
  }

  backgroundDone(): Promise<void> {
    this.#background = true;
    return this.#complete();
  }

  resultDone(): void {
    this.#result = true;
    waitUntil(this.#complete().catch(() => undefined));
  }

  forceDone(): Promise<void> {
    this.#background = true;
    this.#result = true;
    return this.#complete();
  }

  /**
   * Ensure an orphaned drain is reclaimed by the invocation deadline if a
   * target constructor or RPC transport throws before signaling background
   * completion, without releasing live background tasks early.
   */
  scheduleFallbackCleanup(deadlineAt: number): void {
    if (this.#completed || this.#background || this.#fallbackAbort) return;
    if (
      typeof scheduler === "undefined" ||
      typeof scheduler.wait !== "function"
    ) {
      return;
    }
    const remaining = Math.max(0, Math.ceil(deadlineAt - Date.now()));
    const controller = new AbortController();
    this.#fallbackAbort = controller;
    waitUntil(
      scheduler
        .wait(remaining, { signal: controller.signal })
        .then(
          () => this.forceDone(),
          () => undefined,
        )
        .finally(() => {
          if (this.#fallbackAbort === controller) {
            this.#fallbackAbort = undefined;
          }
        }),
    );
  }

  async #complete(): Promise<void> {
    if (this.#completed || !this.#background || !this.#result) return;
    this.#completed = true;
    if (this.#fallbackAbort) {
      this.#fallbackAbort.abort();
      this.#fallbackAbort = undefined;
    }
    activeDrains.delete(this.#handle);
    await completeInvocation(
      this.#env,
      this.#handle,
      this.#callerFrame,
      this.#closeRoot,
    );
  }
}

const activeDrains = new Map<string, ServiceDrain>();

class RetentionLease {
  readonly #env: BindingEnv;
  readonly #retention: string;
  #count = 0;
  #released = false;

  constructor(env: BindingEnv, retention: string) {
    this.#env = env;
    this.#retention = retention;
  }

  acquire(): void {
    this.#count += 1;
  }

  release(): void {
    if (this.#count > 0) this.#count -= 1;
    if (this.#count === 0 && !this.#released) {
      this.#released = true;
      waitUntil(
        retryServiceControl(this.#env, "/internal/services/v1/release", {
          handle: this.#retention,
        }).catch(() => undefined),
      );
    }
  }
}

function wrapRetainedNested(
  value: unknown,
  lease: RetentionLease,
  seen = new WeakMap<object, unknown>(),
): unknown {
  if (isRpcStubValue(value)) {
    return wrapRetainedStub(value, lease);
  }
  if (Array.isArray(value)) {
    if (seen.has(value)) return seen.get(value);
    const out: unknown[] = [];
    seen.set(value, out);
    for (let i = 0; i < value.length; i += 1) {
      out[i] = wrapRetainedNested(value[i], lease, seen);
    }
    return out;
  }
  if (isPlainObject(value)) {
    if (seen.has(value)) return seen.get(value);
    const out: Record<string, unknown> =
      Object.getPrototypeOf(value) === null ? Object.create(null) : {};
    seen.set(value, out);
    for (const [k, v] of Object.entries(value)) {
      Object.defineProperty(out, k, {
        value: wrapRetainedNested(v, lease, seen),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return out;
  }
  return value;
}

/**
 * Wrap any returned workerd JsRpcStub (note: every JsRpcStub has typeof === "function")
 * in a callable Proxy whose prototype is RpcTarget.prototype, then wrap in native RpcStub.
 * Supports methods (stub.ping()), getters (await stub.label), direct calls (stub()),
 * nested returned stubs, and native refcounted dup() / [Symbol.dispose]().
 */
function wrapRetainedStub(
  stub: object & { dup?: () => unknown; [Symbol.dispose]?: () => void },
  lease: RetentionLease,
): unknown {
  lease.acquire();
  let disposed = false;
  const dispose = () => {
    if (disposed) return;
    disposed = true;
    try {
      stub[Symbol.dispose]?.();
    } finally {
      lease.release();
    }
  };
  const callMember = async (prop: string, args: unknown[]) => {
    if (disposed) throw new TypeError("RPC stub used after being disposed.");
    const fn = Reflect.get(stub, prop);
    if (typeof fn !== "function") {
      throw new TypeError(
        `The RPC receiver does not implement the method "${prop}".`,
      );
    }
    const result = await Reflect.apply(fn, stub, args);
    return wrapRetainedNested(result, lease);
  };
  const getMember = async (prop: string) => {
    if (disposed) throw new TypeError("RPC stub used after being disposed.");
    const result = await Promise.resolve(Reflect.get(stub, prop));
    return wrapRetainedNested(result, lease);
  };
  const carrier = function retainedRpcCarrier() {};
  Object.setPrototypeOf(carrier, RpcTarget.prototype);
  const proxy = new Proxy(carrier, {
    getOwnPropertyDescriptor() {
      return undefined;
    },
    getPrototypeOf() {
      return RpcTarget.prototype;
    },
    async apply(_target, _thisArg, args: unknown[]) {
      if (disposed) throw new TypeError("RPC stub used after being disposed.");
      const result = await Reflect.apply(
        stub as (...a: unknown[]) => unknown,
        undefined,
        args,
      );
      return wrapRetainedNested(result, lease);
    },
    get(_target, prop) {
      if (prop === "then") return undefined;
      if (prop === Symbol.dispose) return dispose;
      if (typeof prop === "symbol") return undefined;
      if (prop === "constructor" || prop === "__proto__") {
        return Reflect.get(RpcTarget.prototype, prop);
      }
      const member = (...args: unknown[]) => callMember(prop, args);
      member.then = (
        onFulfilled?: ((value: unknown) => unknown) | null,
        onRejected?: ((reason: unknown) => unknown) | null,
      ) => getMember(prop).then(onFulfilled, onRejected);
      return member;
    },
  });
  return typeof RpcStubCtor === "function"
    ? new (RpcStubCtor as new (value: object) => object)(proxy)
    : proxy;
}

async function retainReturnedCapabilities(
  env: BindingEnv,
  handle: string,
  value: unknown,
): Promise<unknown> {
  let lease: RetentionLease | undefined;
  const ensureLease = async (): Promise<RetentionLease> => {
    if (!lease) {
      const retained = await serviceControl<{ retention: string }>(
        env,
        "/internal/services/v1/retain",
        { handle, owner: "target" },
      );
      if (!record(retained) || typeof retained.retention !== "string") {
        throw bindingError("SERVICE_UNAVAILABLE");
      }
      lease = new RetentionLease(env, retained.retention);
    }
    return lease;
  };
  const visit = async (
    current: unknown,
    seen: WeakMap<object, unknown>,
  ): Promise<unknown> => {
    if (isRpcStubValue(current)) {
      const activeLease = await ensureLease();
      return wrapRetainedStub(current, activeLease);
    }
    if (Array.isArray(current)) {
      if (seen.has(current)) return seen.get(current);
      const out: unknown[] = Array.from({ length: current.length });
      seen.set(current, out);
      for (let i = 0; i < current.length; i += 1) {
        out[i] = await visit(current[i], seen);
      }
      return out;
    }
    if (isPlainObject(current)) {
      if (seen.has(current)) return seen.get(current);
      const out: Record<string, unknown> =
        Object.getPrototypeOf(current) === null ? Object.create(null) : {};
      seen.set(current, out);
      for (const [k, v] of Object.entries(current)) {
        Object.defineProperty(out, k, {
          value: await visit(v, seen),
          enumerable: true,
          writable: true,
          configurable: true,
        });
      }
      return out;
    }
    return current;
  };
  return visit(value, new WeakMap());
}

function drainedStream(
  stream: ReadableStream<Uint8Array>,
  done: () => void,
): ReadableStream<Uint8Array> {
  const reader = stream.getReader();
  let finished = false;
  const finish = () => {
    if (!finished) {
      finished = true;
      done();
    }
  };
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const part = await reader.read();
        if (part.done) {
          finish();
          controller.close();
        } else controller.enqueue(part.value);
      } catch (error) {
        finish();
        controller.error(error);
      }
    },
    async cancel(reason) {
      try {
        await reader.cancel(reason);
      } finally {
        finish();
      }
    },
  });
}

function drainedWritable(
  stream: WritableStream<unknown>,
  done: () => void,
): WritableStream<unknown> {
  const writer = stream.getWriter();
  let finished = false;
  const finish = () => {
    if (!finished) {
      finished = true;
      done();
    }
  };
  writer.closed.then(finish, finish);
  return new WritableStream<unknown>({
    write(chunk) {
      return writer.write(chunk);
    },
    async close() {
      try {
        await writer.close();
      } finally {
        finish();
      }
    },
    async abort(reason) {
      try {
        await writer.abort(reason);
      } finally {
        finish();
      }
    },
  });
}

function trackServiceResult(value: unknown, drain: ServiceDrain): unknown {
  if (value instanceof Response) {
    if (value.webSocket) {
      value.webSocket.addEventListener("close", () => drain.resultDone(), {
        once: true,
      });
      value.webSocket.addEventListener("error", () => drain.resultDone(), {
        once: true,
      });
      return value;
    }
    if (!value.body) {
      drain.resultDone();
      return value;
    }
    return new Response(
      drainedStream(value.body, () => drain.resultDone()),
      {
        status: value.status,
        statusText: value.statusText,
        headers: value.headers,
      },
    );
  }
  if (value instanceof ReadableStream) {
    return drainedStream(value, () => drain.resultDone());
  }
  if (value instanceof WritableStream) {
    return drainedWritable(value, () => drain.resultDone());
  }
  if (value instanceof Request) {
    if (!value.body) {
      drain.resultDone();
      return value;
    }
    return new Request(value, {
      body: drainedStream(value.body, () => drain.resultDone()),
    });
  }
  drain.resultDone();
  return value;
}

function extensionEnvironment(
  host: NativeHostExtensionPort,
  entrypoint: string | undefined,
  cache: object,
  policy: WorkerPolicy,
) {
  return {
    env: { HOST: host },
    openComputePrivateEnv: {
      [PRIVATE_POLICY]: policy,
      __OPEN_COMPUTE_PRIVATE_CACHE: Object.freeze({
        [entrypoint ?? "default"]: cache,
      }),
    },
    openComputeHostPolicy: true as const,
  };
}

async function loadedServiceTarget(
  env: LoaderEnv,
  ctx: ExecutionContext,
  admission: ServiceAdmission,
  depth: number,
  serviceContext?: ServiceTargetContext,
): Promise<{ snapshot: RuntimeSnapshot; target: Fetcher }> {
  if (admission.target.kind === "private_http") {
    return {
      snapshot: {
        schemaVersion: 1,
        loaderKey: `private-http/${admission.target.sessionIdentity}`,
        workerCodeSha256: "private-http",
        routeGeneration: 1,
        compatibilityDate: env.SYSTEM_COMPATIBILITY_DATE,
        compatibilityFlags: [...env.SYSTEM_COMPATIBILITY_FLAGS],
        limits: { cpuMs: 30_000, subRequests: 1_000 },
        contentKind: "worker",
        mainModule: "private-http",
        modules: [],
        moduleBindings: [],
        workerLoaders: [],
        browserBindings: [],
        containerClasses: [],
        env: {},
        bindings: [],
        scheduledTargets: [],
        services: [],
        cachePolicy: {
          enabled: false,
          crossVersionCache: false,
          failOpen: false,
          entrypoints: {},
        },
      },
      target: ctx.exports.PrivateHttpTransport({
        props: { sessionIdentity: admission.target.sessionIdentity },
      }),
    };
  }
  if (admission.target.kind === "extension") {
    const extension = admission.target;
    const source = atob(extension.moduleBase64);
    const bytes = new Uint8Array(source.length);
    for (let index = 0; index < source.length; index += 1)
      bytes[index] = source.charCodeAt(index);
    const snapshot: RuntimeSnapshot = {
      schemaVersion: 1,
      loaderKey: extension.loaderKey,
      workerCodeSha256: "extension",
      routeGeneration: 1,
      compatibilityDate: env.SYSTEM_COMPATIBILITY_DATE,
      compatibilityFlags: [...env.SYSTEM_COMPATIBILITY_FLAGS],
      limits: { cpuMs: 30_000, subRequests: 1_000 },
      contentKind: "worker",
      mainModule: extension.mainModule,
      modules: [
        {
          name: extension.mainModule,
          type: "esModule",
          bytesBase64: extension.moduleBase64,
        },
      ],
      moduleBindings: [],
      workerLoaders: [],
      browserBindings: [],
      containerClasses: [],
      env: {},
      bindings: [],
      scheduledTargets: [],
      services: [],
      cachePolicy: {
        enabled: false,
        crossVersionCache: false,
        failOpen: false,
        entrypoints: {},
      },
    };
    new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes);
    const entrypoint = extension.entrypoint;
    const stub = env.LOADER.get(extension.loaderKey, async () => {
      const built = modulesFor(snapshot, false, entrypoint);
      return {
        ...(await snapshotWorkerCode(env, snapshot, "runtime")),
        mainModule: built.mainModule,
        modules: built.modules,
        ...extensionEnvironment(
          env.HOST_EXTENSION_FACTORY.get(extension.sessionIdentity),
          entrypoint,
          ctx.exports.ExtensionCacheTransport({ props: {} }),
          built.policy,
        ),
        globalOutbound: null,
      };
    });
    return {
      snapshot,
      target: env.WORKER_LOADER_FACTORY.getEntrypoint(
        stub,
        [],
        entrypoint ?? "__OpenComputeDefaultService",
        serviceContext === undefined
          ? extension.props === undefined
            ? undefined
            : { props: extension.props }
          : {
              props: {
                __OPEN_COMPUTE_SERVICE_CONTEXT: serviceContext,
                userProps: extension.props,
              },
            },
      ),
    };
  }
  const worker = admission.target;
  const envelope = {
    loaderKey: worker.loaderKey,
    expected: worker.workerCodeSha256,
    routeGeneration: worker.routeGeneration,
  };
  const snapshot = await resolveSnapshot(env, envelope, "runtime");
  if (
    snapshot.routeGeneration !== worker.routeGeneration ||
    snapshot.contentKind !== worker.contentKind
  ) {
    throw bindingError("VERSION_INVARIANT_VIOLATION");
  }
  if (snapshot.contentKind !== "worker")
    throw bindingError("SERVICE_ENTRYPOINT_NOT_FOUND");
  const entrypoint = worker.entrypoint;
  const depthSuffix = depth > 1 ? `/d${depth}` : "";
  const runtimeKey =
    `service/${worker.loaderKey}/${worker.workerCodeSha256}` +
    `/${worker.routeGeneration}/${entrypoint || "default"}${depthSuffix}`;
  const stub = env.LOADER.get(runtimeKey, async () => {
    const code = await assembleOnce(runtimeKey, async () => {
      const built = modulesFor(snapshot, false, entrypoint);
      const versionId = worker.loaderKey.split("/")[2]!;
      return {
        ...(await snapshotWorkerCode(env, snapshot, "runtime")),
        mainModule: built.mainModule,
        modules: built.modules,
        ...tenantEnv(
          snapshot,
          built.policy,
          ctx,
          env.WORKER_LOADER_FACTORY,
          versionId,
          doPolicy(env),
          false,
          entrypoint ?? "default",
          depth,
        ),
        globalOutbound: tenantGlobalOutbound(env, false),
      };
    });
    return code;
  });
  const runtimeEntrypoint = entrypoint ?? "__OpenComputeDefaultService";
  let effectiveContext = serviceContext;
  if (
    serviceContext !== undefined &&
    snapshot.services.length > 0 &&
    typeof ctx.exports?.DynamicServiceDispatcher === "function"
  ) {
    const targetVersionId = worker.loaderKey.split("/")[2]!;
    const serviceBindings: Record<string, Fetcher> = {};
    for (const service of snapshot.services) {
      serviceBindings[service.name] = ctx.exports.DynamicServiceDispatcher({
        props: Object.freeze({
          versionId: targetVersionId,
          bindingName: service.name,
          descriptorSha256: service.descriptorSha256,
          ...(service.entrypoint === undefined
            ? {}
            : { entrypoint: service.entrypoint }),
          depth: depth + 1,
          parentFrame: serviceContext.frame,
        }),
      });
    }
    effectiveContext = { ...serviceContext, serviceBindings };
  }
  return {
    snapshot,
    target: observedEntrypoint(
      stub,
      env.WORKER_LOADER_FACTORY,
      ctx,
      snapshot.observability,
      runtimeEntrypoint,
      effectiveContext === undefined
        ? worker.props === undefined
          ? undefined
          : { props: worker.props }
        : {
            props: {
              __OPEN_COMPUTE_SERVICE_CONTEXT: effectiveContext,
              userProps: worker.props,
            },
          },
    ),
  };
}

/** Completion capability for Service fetch; completes operation + root once target drains. */
export class ServiceFetchCompletion extends WorkerEntrypoint<
  LoaderEnv,
  { handle: string; callerFrame: string; closeRoot?: boolean }
> {
  async fetch(): Promise<Response> {
    await completeInvocation(
      this.env,
      this.ctx.props.handle,
      this.ctx.props.callerFrame,
      this.ctx.props.closeRoot !== false,
    );
    return new Response(null, { status: 204 });
  }
}

/** Completion capability for public HTTP dispatch; releases the generation guard after waitUntil drains. */
export class DispatchCompletion extends WorkerEntrypoint<
  LoaderEnv,
  { requestId: string }
> {
  async fetch(): Promise<Response> {
    await retryServiceControl(
      this.env,
      "/internal/services/v1/dispatch/complete",
      { requestId: this.ctx.props.requestId },
    ).catch(() => undefined);
    return new Response(null, { status: 204 });
  }
}

/** In-process signal invoked by target entrypoint once its waitUntil tasks settle. */
export class ServiceBackgroundSignal extends WorkerEntrypoint<
  LoaderEnv,
  { handle: string }
> {
  async fetch(): Promise<Response> {
    const drain = activeDrains.get(this.ctx.props.handle);
    if (drain) {
      await drain.backgroundDone();
    }
    return new Response(null, { status: 204 });
  }
}

/** Serializable deny-all Cache transport used by host-extension facades. */
export class ExtensionCacheTransport extends WorkerEntrypoint {
  match(): never {
    throw bindingError("CACHE_UNAVAILABLE");
  }

  putAutomatic(): never {
    throw bindingError("CACHE_UNAVAILABLE");
  }

  purge(): never {
    throw bindingError("CACHE_UNAVAILABLE");
  }
}

export class PrivateHttpTransport extends WorkerEntrypoint<
  LoaderEnv,
  { sessionIdentity: string }
> {
  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const headers = new Headers(request.headers);
    headers.delete("authorization");
    headers.delete("cookie");
    headers.delete("proxy-authorization");
    headers.set(
      "x-open-compute-private-service",
      this.ctx.props.sessionIdentity,
    );
    headers.set("x-open-compute-private-path", `${url.pathname}${url.search}`);

    return this.env.BINDING_BACKEND.fetch(
      "http://binding-backend/internal/services/v1/private-http",
      {
        method: request.method,
        headers,
        body: request.body,
      },
    );
  }
}

/**
 * Stock transferable Fetcher Service Binding dispatcher.
 * Placed directly in WorkerCode.env (no OPEN_COMPUTE_SERVICE_FETCHER / PrivatePolicy).
 * Resolves the target Worker's active version via LOADER.get() per call.
 */
export class DynamicServiceDispatcher extends WorkerEntrypoint<
  LoaderEnv,
  ServiceBindingProps
> {
  constructor(ctx: ExecutionContext<ServiceBindingProps>, env: LoaderEnv) {
    super(ctx, env);
    return new Proxy(this, {
      getOwnPropertyDescriptor(target, prop) {
        if (typeof prop === "string" && !Object.hasOwn(target, prop)) {
          return undefined;
        }
        return Reflect.getOwnPropertyDescriptor(target, prop);
      },
      get(target, prop, receiver) {
        if (
          typeof prop === "symbol" ||
          prop in target ||
          RPC_RESERVED.has(prop)
        ) {
          const val = Reflect.get(target, prop, receiver);
          return typeof val === "function" ? val.bind(target) : val;
        }
        // Callable + thenable: supports both method calls (Operation::CALL_WITH_ARGS)
        // and property/getter reads (Operation::GET_PROPERTY via js.toPromise).
        const member = (...args: unknown[]) =>
          target.#invokeRpc(prop, args, false);
        member.then = (
          onFulfilled?: ((value: unknown) => unknown) | null,
          onRejected?: ((reason: unknown) => unknown) | null,
        ) => target.#invokeRpc(prop, [], true).then(onFulfilled, onRejected);
        return member;
      },
    });
  }

  #props(): ServiceBindingProps & { depth: number } {
    const props = this.ctx.props;
    if (
      !props ||
      typeof props.versionId !== "string" ||
      typeof props.bindingName !== "string" ||
      !/^[0-9a-f]{64}$/.test(props.descriptorSha256)
    ) {
      throw bindingError("SERVICE_BINDING_DENIED");
    }
    const depth =
      typeof props.depth === "number" &&
      Number.isSafeInteger(props.depth) &&
      props.depth >= 1
        ? props.depth
        : 1;
    return { ...props, depth };
  }

  async #admit(
    operation: "default_fetch" | "named_fetch" | "rpc" | "connect",
  ): Promise<{
    admitted: ServiceAdmission;
    depth: number;
    closeRoot: boolean;
  }> {
    const props = this.#props();
    if (props.depth > MAX_SERVICE_DEPTH) {
      throw bindingError("SERVICE_LIMIT_EXCEEDED");
    }
    const parentFrame =
      typeof props.parentFrame === "string" && props.parentFrame.length > 0
        ? props.parentFrame
        : null;
    const admitted = await serviceControl<ServiceAdmission>(
      this.env,
      "/internal/services/v1/resolve",
      {
        callerVersionId: props.versionId,
        bindingName: props.bindingName,
        descriptorSha256: props.descriptorSha256,
        parentFrame,
        operation,
      },
    );
    if (
      !record(admitted) ||
      typeof admitted.handle !== "string" ||
      typeof admitted.frame !== "string" ||
      typeof admitted.callerFrame !== "string" ||
      !record(admitted.target)
    ) {
      throw bindingError("SERVICE_UNAVAILABLE");
    }
    return {
      admitted,
      depth: props.depth,
      closeRoot: parentFrame === null,
    };
  }

  async #invokeRpc(
    method: string,
    args: unknown[],
    getter: boolean,
  ): Promise<unknown> {
    if (typeof method !== "string" || RPC_RESERVED.has(method)) {
      throw bindingError("SERVICE_BINDING_DENIED");
    }
    const { admitted, depth, closeRoot } = await this.#admit("rpc");
    const drain = new ServiceDrain(
      this.env,
      admitted.handle,
      admitted.callerFrame,
      closeRoot,
    );
    activeDrains.set(admitted.handle, drain);
    const deadlineAt = serviceDeadlineAt(admitted.deadlineMs);
    let dispatched = false;
    try {
      const backgroundSignal = this.ctx.exports.ServiceBackgroundSignal({
        props: { handle: admitted.handle },
      });
      const loaded = await serviceDeadline(
        () =>
          loadedServiceTarget(this.env, this.ctx, admitted, depth, {
            scopeId: crypto.randomUUID(),
            frame: admitted.frame,
            backgroundSignal,
            rpcGetter: getter,
          }),
        deadlineAt,
      );
      if (admitted.target.kind === "private_http") {
        throw bindingError("SERVICE_ENTRYPOINT_NOT_FOUND");
      }
      const value = await serviceDeadline(async () => {
        if (getter) {
          dispatched = true;
          return await Promise.resolve(Reflect.get(loaded.target, method));
        }
        const fn = Reflect.get(loaded.target, method);
        if (!serviceCallable(fn)) {
          throw bindingError("SERVICE_ENTRYPOINT_NOT_FOUND");
        }
        dispatched = true;
        return await Promise.resolve(Reflect.apply(fn, loaded.target, args));
      }, deadlineAt);
      const retained = await retainReturnedCapabilities(
        this.env,
        admitted.handle,
        value,
      );
      return trackServiceResult(retained, drain);
    } catch (error) {
      if (!dispatched) {
        await drain.forceDone().catch(() => undefined);
      } else {
        // Once dispatched, target errors (even with a forged stableCode own
        // property) may follow ctx.waitUntil() registration and must drain.
        drain.resultDone();
        drain.scheduleFallbackCleanup(deadlineAt);
      }
      throw error;
    }
  }

  override fetch(request: Request): Promise<Response> {
    const completion = this.#fetch(request);
    this.ctx.waitUntil(completion);
    return completion;
  }

  async #fetch(request: Request): Promise<Response> {
    const props = this.#props();
    const { admitted, depth, closeRoot } = await this.#admit(
      props.entrypoint ? "named_fetch" : "default_fetch",
    );
    let dispatched = false;
    try {
      const deadlineAt = serviceDeadlineAt(admitted.deadlineMs);
      const headers = new Headers(request.headers);
      for (const name of INTERNAL_HEADERS) headers.delete(name);
      request = new Request(request, { headers });
      const target = admitted.target;
      const snapshot =
        target.kind === "worker"
          ? await serviceDeadline(
              () =>
                resolveSnapshot(
                  this.env,
                  {
                    loaderKey: target.loaderKey,
                    expected: target.workerCodeSha256,
                    routeGeneration: target.routeGeneration,
                  },
                  "runtime",
                ),
              deadlineAt,
            )
          : undefined;
      if (
        target.kind === "worker" &&
        snapshot !== undefined &&
        !target.entrypoint &&
        routeDefaultHttp(snapshot, request) === "asset"
      ) {
        try {
          const assetVersionId = target.loaderKey.split("/")[2]!;
          if (snapshot.assets) {
            registerVersionAssets(
              assetVersionId,
              target.workerCodeSha256,
              snapshot.assets,
            );
          }
          return await serviceDeadline(
            () =>
              this.ctx.exports
                .AssetTransport({
                  props: Object.freeze({
                    versionId: assetVersionId,
                    descriptorSha256: target.workerCodeSha256,
                    loaderKey: target.loaderKey,
                    routeGeneration: target.routeGeneration,
                  }),
                })
                .fetch(request),
            deadlineAt,
          );
        } finally {
          dispatched = true;
          await completeInvocation(
            this.env,
            admitted.handle,
            admitted.callerFrame,
            closeRoot,
          );
        }
      }
      if (target.kind === "private_http") {
        const drain = new ServiceDrain(
          this.env,
          admitted.handle,
          admitted.callerFrame,
          closeRoot,
        );
        const loaded = await serviceDeadline(
          () => loadedServiceTarget(this.env, this.ctx, admitted, depth),
          deadlineAt,
        );
        const response = await serviceDeadline(() => {
          dispatched = true;
          return loaded.target.fetch(request);
        }, deadlineAt);
        void drain.backgroundDone();
        return trackServiceResult(response, drain) as Response;
      }
      const completion = this.ctx.exports.ServiceFetchCompletion({
        props: {
          handle: admitted.handle,
          callerFrame: admitted.callerFrame,
          closeRoot,
        },
      });
      const loaded = await serviceDeadline(
        () =>
          loadedServiceTarget(this.env, this.ctx, admitted, depth, {
            scopeId: crypto.randomUUID(),
            frame: admitted.frame,
            completion,
          }),
        deadlineAt,
      );
      const response = await serviceDeadline(() => {
        dispatched = true;
        return loaded.target.fetch(request);
      }, deadlineAt);
      if (!response.webSocket) return response;
      try {
        if (closeRoot) {
          // Close root anchor while keeping admitted.handle alive for WebSocket handoff lease.
          await retryServiceControl(
            this.env,
            "/internal/services/v1/root/complete",
            { frame: admitted.callerFrame },
          );
        }
        return appendServiceWebSocketHandoff(response, admitted.handle);
      } catch (error) {
        await completeInvocation(
          this.env,
          admitted.handle,
          admitted.callerFrame,
          closeRoot,
        );
        throw error;
      }
    } catch (error) {
      if (!dispatched) {
        await completeInvocation(
          this.env,
          admitted.handle,
          admitted.callerFrame,
          closeRoot,
        ).catch(() => undefined);
      }
      throw error;
    }
  }

  connect(socket: Socket): Promise<void> {
    const completion = this.#connect(socket);
    this.ctx.waitUntil(completion);
    return completion;
  }

  async #connect(socket: Socket): Promise<void> {
    let admitted: ServiceAdmission | undefined;
    let closeRoot = true;
    let target: Socket | undefined;
    try {
      const address = await inboundSocketTargetAddress(socket);
      const result = await this.#admit("connect");
      admitted = result.admitted;
      closeRoot = result.closeRoot;
      const deadlineAt = serviceDeadlineAt(admitted.deadlineMs);
      const loaded = await serviceDeadline(
        () =>
          loadedServiceTarget(this.env, this.ctx, admitted!, result.depth, {
            scopeId: crypto.randomUUID(),
            frame: admitted!.frame,
          }),
        deadlineAt,
      );
      if (
        !serviceObject(loaded.target) ||
        !serviceCallable(Reflect.get(loaded.target, "connect"))
      ) {
        throw bindingError("SERVICE_ENTRYPOINT_NOT_FOUND");
      }
      const connected = await serviceDeadline(async () => {
        const opened = (loaded.target as Fetcher).connect(address, {
          allowHalfOpen: true,
        });
        target = opened;
        await opened.opened;
        return opened;
      }, deadlineAt);
      await tunnelSockets(socket, connected);
    } catch {
      await socket.close().catch(() => undefined);
      await target?.close().catch(() => undefined);
      throw bindingError("SERVICE_UNAVAILABLE");
    } finally {
      if (admitted) {
        await finalizeServiceConnect(this.env, admitted, closeRoot);
      }
    }
  }
}
