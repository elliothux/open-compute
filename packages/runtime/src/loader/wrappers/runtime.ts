import entrypoints from "cloudflare-internal:workers";
import {
  env as currentEnv,
  exports as currentExports,
  waitUntil,
  withEnv,
  withExports,
  WorkerEntrypoint,
} from "cloudflare:workers";
import type { CacheRuntime, CacheRuntimeFactory } from "../../cache/facade.js";
import { privateWeakMap } from "../../private-weak-map.js";
import {
  detachServiceWebSocketHandoffs,
  serviceWebSocketHandoffHandles,
} from "../../services/websocket-handoff.js";
import {
  drainTrackedTasks,
  resultDrain,
  rootResult,
  scheduleRootCompletion,
} from "./completion.js";
import { tenantExports } from "./loopback.js";
import type {
  Callable,
  Environment,
  TenantConstructor,
  TrackedContext,
} from "./types.js";

export { loopbackDurableObjectMetadata } from "./loopback.js";
export type {
  Environment,
  TenantConstructor,
  TrackedContext,
} from "./types.js";

type WorkflowScheduleTrigger = (
  value: unknown,
  schedule: { cron: string; scheduledTime: number },
) => Promise<void>;
interface ScheduledWorkflowRuntime {
  readonly targets: readonly {
    cron: string;
    scheduledHandler: boolean;
    workflowBindings: readonly string[];
  }[];
  readonly trigger: WorkflowScheduleTrigger;
}
const nativeApply = Reflect.apply;
const nativePush = Array.prototype.push;
const nativeIncludes = Array.prototype.includes;
const ownHas = Object.hasOwn;
const nativeGet = Reflect.get;
const NativeProxy = Proxy;
const nativeBind = Function.prototype.bind;
const nativeHas = Reflect.has;
const nativeOwnKeys = Reflect.ownKeys;
const nativeDescriptor = Reflect.getOwnPropertyDescriptor;
const nativeSet = Reflect.set;
const nativeReflectDefine = Reflect.defineProperty;
const emptyUserProps = Object.freeze({});
const nativeDelete = Reflect.deleteProperty;

const SCHEDULED_WORKFLOW_BINDING = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;
const NON_RPC_PROPERTIES = new Set([
  "then",
  "catch",
  "finally",
  "constructor",
  "__proto__",
  "prototype",
  "toJSON",
  "valueOf",
  "toString",
  "ctx",
  "env",
  "fetch",
  "connect",
]);

interface NativeServiceContext {
  scopeId: string;
  frame: string;
  completion?: Fetcher;
  backgroundSignal?: Fetcher;
  rpcGetter?: boolean;
  serviceBindings?: Record<string, Fetcher>;
}
const nativeServiceContexts = privateWeakMap<object, NativeServiceContext>();

function overlayServiceBindings(
  env: Environment,
  serviceBindings: Record<string, Fetcher> | undefined,
): Environment {
  if (!serviceBindings) return env;
  const keys = nativeOwnKeys(serviceBindings);
  if (keys.length === 0) return env;
  const next: Environment = {};
  for (const key of nativeOwnKeys(env)) {
    const descriptor = Object.getOwnPropertyDescriptor(env, key);
    if (descriptor) Object.defineProperty(next, key, descriptor);
  }
  for (const key of keys) {
    if (typeof key !== "string") continue;
    const binding: unknown = nativeGet(serviceBindings, key, serviceBindings);
    if (binding !== undefined) {
      Object.defineProperty(next, key, {
        value: binding,
        enumerable: true,
        configurable: true,
        writable: false,
      });
    }
  }
  return next;
}

function copyCurrentEnvironment(): Environment {
  if (
    currentEnv === null ||
    (typeof currentEnv !== "object" && typeof currentEnv !== "function")
  ) {
    return {};
  }
  const copy: Environment = {};
  for (const key of nativeOwnKeys(currentEnv)) {
    const descriptor = Object.getOwnPropertyDescriptor(currentEnv, key);
    if (descriptor) Object.defineProperty(copy, key, descriptor);
  }
  return copy;
}

function isFetcherLike(value: unknown): value is Fetcher {
  return (
    value !== null &&
    typeof value === "object" &&
    callable(nativeGet(value, "fetch"))
  );
}

function serviceContext(ctx: object): {
  context: object;
  native?: NativeServiceContext;
} {
  const props: unknown = nativeGet(ctx, "props", ctx);
  if (props === null || typeof props !== "object") return { context: ctx };
  const native: unknown = nativeGet(props, "__OPEN_COMPUTE_SERVICE_CONTEXT");
  if (native === null || typeof native !== "object") return { context: ctx };
  const completion: unknown = nativeGet(native, "completion");
  const backgroundSignal: unknown = nativeGet(native, "backgroundSignal");
  const rpcGetter: unknown = nativeGet(native, "rpcGetter");
  const rawServiceBindings: unknown = nativeGet(native, "serviceBindings");
  if (completion !== undefined && !isFetcherLike(completion))
    throw new Error("SERVICE_BINDING_DENIED");
  if (backgroundSignal !== undefined && !isFetcherLike(backgroundSignal))
    throw new Error("SERVICE_BINDING_DENIED");
  let serviceBindings: Record<string, Fetcher> | undefined;
  if (rawServiceBindings !== undefined) {
    if (rawServiceBindings === null || typeof rawServiceBindings !== "object")
      throw new Error("SERVICE_BINDING_DENIED");
    serviceBindings = {};
    for (const key of nativeOwnKeys(rawServiceBindings)) {
      if (typeof key !== "string") continue;
      const binding: unknown = nativeGet(
        rawServiceBindings,
        key,
        rawServiceBindings,
      );
      if (!isFetcherLike(binding)) throw new Error("SERVICE_BINDING_DENIED");
      serviceBindings[key] = binding;
    }
  }
  if (
    typeof nativeGet(native, "scopeId") !== "string" ||
    typeof nativeGet(native, "frame") !== "string"
  )
    throw new Error("SERVICE_BINDING_DENIED");
  const rawUserProps: unknown = nativeGet(props, "userProps");
  const userProps = rawUserProps === undefined ? emptyUserProps : rawUserProps;
  return {
    context: new NativeProxy(ctx, {
      get(target, property) {
        if (property === "props") return userProps;
        const value: unknown = nativeGet(target, property, target);
        return callable(value)
          ? nativeApply(nativeBind, value, [target])
          : value;
      },
    }),
    native: {
      scopeId: nativeGet(native, "scopeId"),
      frame: nativeGet(native, "frame"),
      ...(completion === undefined ? {} : { completion }),
      ...(backgroundSignal === undefined ? {} : { backgroundSignal }),
      ...(typeof rpcGetter === "boolean" ? { rpcGetter } : {}),
      ...(serviceBindings === undefined ? {} : { serviceBindings }),
    },
  };
}

async function nativeServiceFetch(
  owner: unknown,
  fn: Callable,
  request: Request,
  env: Environment,
  tracked: TrackedContext,
  native: NativeServiceContext,
  objectHandler: boolean,
  cache?: CacheRuntime,
): Promise<Response> {
  const completion = native.completion;
  if (!completion) throw new Error("SERVICE_BINDING_DENIED");
  tracked = takeDispatchContext(tracked);
  let drained: Promise<void> = Promise.resolve();
  let handoffWebSocket = false;
  try {
    const invokeOrigin = () =>
      withTenantEnvironment(
        env,
        () =>
          nativeApply(
            fn,
            owner,
            objectHandler ? [request, env, tracked.context] : [request],
          ),
        tracked,
      );
    const value: unknown = await (cache === undefined
      ? invokeOrigin()
      : cache.dispatch(
          invokeOrigin,
          request,
          tracked.context as ExecutionContext,
        ));
    if (!(value instanceof Response)) throw new Error("SERVICE_UNAVAILABLE");
    const result = resultDrain(value);
    drained = result.drained;
    handoffWebSocket = result.handoffWebSocket;
    return result.value as Response;
  } finally {
    const background = drained.then(() => drainTrackedTasks(tracked));
    tracked.extendLifetime(
      handoffWebSocket
        ? background
        : background.then(async () => {
            const response = await completion.fetch(
              "https://service-completion.internal/",
            );
            if (!response.ok) throw new Error("SERVICE_UNAVAILABLE");
          }),
    );
  }
}

function notifyBackgroundDone(tracked: TrackedContext, signal: Fetcher): void {
  const dispatchTracked = takeDispatchContext(tracked);
  dispatchTracked.extendLifetime(
    drainTrackedTasks(dispatchTracked)
      .then(() => signal.fetch("https://service-completion.internal/"))
      .catch(() => undefined),
  );
}

const trackedContexts = privateWeakMap<object, TrackedContext>();
const trackedInstances = privateWeakMap<object, TrackedContext>();
const instanceEnvironments = privateWeakMap<object, Environment>();
function callable(value: unknown): value is Callable {
  return typeof value === "function";
}

function preserveSubrequestLimit(error: unknown): Response {
  const message = String(error instanceof Error ? error.message : error);
  if (!/too many subrequests/i.test(message)) throw error;
  return new Response(null, {
    status: 500,
    headers: { "x-open-compute-resource-limit": "subrequests" },
  });
}

function catchSubrequestLimit(value: unknown): unknown {
  return value instanceof Promise
    ? value.catch(preserveSubrequestLimit)
    : value;
}

/** Read the full native export table before tenant export filtering begins. */
export function trustedContextExports(context: unknown): object | undefined {
  if (context === null || typeof context !== "object") return undefined;
  const value: unknown = nativeGet(context, "exports", context);
  return value !== null && typeof value === "object" ? value : undefined;
}

function withTenantEnvironment<T>(
  env: Environment,
  fn: () => T,
  tracked?: TrackedContext,
): T {
  const exports = tenantExports(currentExports);
  const run = () => withEnv(env, () => withExports(exports, fn)) as T;
  const tasks = tracked?.tasks;
  return tasks
    ? entrypoints.withWaitUntilObserver((promise) => {
        nativeApply(nativePush, tasks, [promise]);
      }, run)
    : run();
}

/** Validate only constructibility; tenant code still runs inside its isolate. */
export function tenantConstructor(value: unknown): TenantConstructor {
  if (!constructible(value)) throw new Error("missing entrypoint");
  // A scoped base keeps `super()` as a normal, type-checked constructor call.
  // Reflect.construct preserves new.target and the native inheritance chain.
  return new NativeProxy(value, {
    construct(target, args: unknown[], newTarget) {
      const env = args[1];
      if (env === null || typeof env !== "object" || Array.isArray(env))
        throw new Error("invalid tenant env");
      const ctx = args[0];
      const tracked =
        ctx !== null && typeof ctx === "object"
          ? trackedContexts.get(ctx)
          : undefined;
      try {
        const instance: unknown = withTenantEnvironment(
          env as Environment,
          () => Reflect.construct(target, args, newTarget),
          tracked,
        );
        if (
          instance === null ||
          (typeof instance !== "object" && typeof instance !== "function")
        ) {
          throw new Error("invalid tenant constructor result");
        }
        return instance;
      } catch (error) {
        scheduleRootCompletion(tracked);
        throw error;
      }
    },
  });
}

function constructible(value: unknown): value is TenantConstructor {
  if (typeof value !== "function") return false;
  const prototype: unknown = nativeGet(value, "prototype");
  if (prototype === null || typeof prototype !== "object") return false;
  try {
    Reflect.construct(Object, [], value);
    return true;
  } catch {
    return false;
  }
}

/** Track waitUntil work while preserving the native execution-context receiver. */
export function trackExecutionContext<Context extends object>(
  ctx: Context,
  cacheContext?: object,
  runScope?: <T>(fn: () => T) => T,
  trustedExports?: object,
): TrackedContext<Context> {
  const tasks: Promise<unknown>[] = [];
  const nativeWaitUntil: unknown = nativeGet(ctx, "waitUntil", ctx);
  const extendLifetime = callable(nativeWaitUntil)
    ? (promise: Promise<unknown>) => {
        nativeApply(nativeWaitUntil, ctx, [promise]);
      }
    : (promise: Promise<unknown>) => {
        waitUntil(promise);
      };
  const exports = tenantExports(trustedExports ?? currentExports);
  let trackedRef: TrackedContext<Context> | undefined;
  const trackedWaitUntil = (promise: Promise<unknown>) => {
    const task = Promise.resolve(promise);
    extendLifetime(task);
    const activeTasks = trackedRef?.tasks ?? tasks;
    if (!nativeApply(nativeIncludes, activeTasks, [task])) {
      nativeApply(nativePush, activeTasks, [task]);
    }
  };
  const context = new NativeProxy(Object.create(null) as Context, {
    get(target, property, receiver) {
      if (property === "cache" && cacheContext !== undefined)
        return cacheContext;
      if (property === "exports") return exports;
      if (property === "waitUntil")
        return ownHas(target, property)
          ? nativeGet(target, property, receiver)
          : trackedWaitUntil;
      const value: unknown = nativeGet(ctx, property, ctx);
      return callable(value) ? nativeApply(nativeBind, value, [ctx]) : value;
    },
    has(target, property) {
      if (ownHas(target, property)) return true;
      if (property === "exports") return true;
      if (property === "cache" && cacheContext !== undefined) return true;
      return nativeHas(ctx, property);
    },
    ownKeys(target) {
      const keys = nativeOwnKeys(ctx);
      for (const key of nativeOwnKeys(target))
        if (!keys.includes(key)) keys.push(key);
      if (!keys.includes("exports")) keys.push("exports");
      return keys;
    },
    getOwnPropertyDescriptor(target, property) {
      if (ownHas(target, property)) return nativeDescriptor(target, property);
      if (property === "exports") {
        return {
          configurable: true,
          enumerable: true,
          writable: false,
          value: exports,
        };
      }
      if (property === "cache" && cacheContext !== undefined) {
        return {
          configurable: true,
          enumerable: true,
          writable: false,
          value: cacheContext,
        };
      }
      const descriptor = nativeDescriptor(ctx, property);
      if (!descriptor) return undefined;
      const value: unknown = nativeGet(ctx, property, ctx);
      return {
        configurable: true,
        enumerable: descriptor.enumerable ?? false,
        writable: descriptor.writable ?? false,
        value:
          property === "waitUntil"
            ? trackedWaitUntil
            : callable(value)
              ? nativeApply(nativeBind, value, [ctx])
              : value,
      };
    },
    getPrototypeOf() {
      return null;
    },
    set(target, property, value) {
      if (property === "exports" || property === "cache") return false;
      if (property === "waitUntil")
        return nativeSet(target, property, value, target);
      return nativeSet(ctx, property, value, ctx);
    },
    defineProperty(target, property, descriptor) {
      if (property === "exports" || property === "cache") return false;
      if (property === "waitUntil")
        return nativeReflectDefine(target, property, descriptor);
      return nativeReflectDefine(ctx, property, descriptor);
    },
    deleteProperty(target, property) {
      if (property === "exports" || property === "cache") return false;
      if (property === "waitUntil") return nativeDelete(target, property);
      return nativeDelete(ctx, property);
    },
  });
  const tracked = {
    context,
    tasks,
    extendLifetime,
    ...(runScope === undefined ? {} : { runScope }),
  };
  trackedRef = tracked;
  trackedContexts.set(ctx, tracked);
  trackedContexts.set(context, tracked);
  return tracked;
}

function takeDispatchContext(tracked: TrackedContext): TrackedContext {
  const tasks = tracked.tasks;
  tracked.tasks = [];
  return { ...tracked, tasks };
}

function invoke(
  owner: unknown,
  fn: Callable,
  args: unknown[],
  env: Environment,
  trackedOverride?: TrackedContext,
): unknown {
  const source =
    trackedOverride ??
    (owner !== null && typeof owner === "object"
      ? trackedInstances.get(owner)
      : undefined);
  const tracked =
    source === undefined ? undefined : takeDispatchContext(source);
  const run = () => {
    try {
      const value = withTenantEnvironment(
        env,
        () => nativeApply(fn, owner, args),
        tracked,
      );
      return rootResult(value, tracked);
    } catch (error) {
      scheduleRootCompletion(tracked);
      throw error;
    }
  };
  return tracked?.runScope ? tracked.runScope(run) : run();
}

/** Give each delivered native DO policy callback a fresh tracked scope and normal completion. */
export function createPolicyChannelCallbacks(callbacks: {
  readonly fetch: (request: Request) => Promise<Response>;
  readonly connect: (address: string) => Socket;
  readonly hold: (
    handles: readonly string[],
  ) => Promise<ReadableStream<Uint8Array>>;
}) {
  const env = copyCurrentEnvironment();
  return {
    fetch(request: Request): Promise<{
      response: Response;
      leaseBody: ReadableStream<Uint8Array> | null;
      errorCode: "SERVICE_UNAVAILABLE" | null;
    }> {
      let leaseBody: ReadableStream<Uint8Array> | null = null;
      let errorCode: "SERVICE_UNAVAILABLE" | null = null;
      const result = invoke(
        undefined,
        async () => {
          const response = await callbacks.fetch(request);
          const handles = serviceWebSocketHandoffHandles(response);
          if (handles.length > 0) {
            try {
              const held = await callbacks.hold(handles);
              if (!(held instanceof ReadableStream))
                throw Error("SERVICE_UNAVAILABLE");
              leaseBody = held;
            } catch {
              errorCode = "SERVICE_UNAVAILABLE";
            }
            return detachServiceWebSocketHandoffs(response);
          }
          return response;
        },
        [],
        env,
        trackExecutionContext({}),
      );
      return Promise.resolve(result).then((response: unknown) => {
        if (!(response instanceof Response))
          throw new TypeError("SERVICE_BINDING_DENIED");
        return {
          response: detachServiceWebSocketHandoffs(response),
          leaseBody,
          errorCode,
        };
      });
    },
    connect(address: string): Promise<Socket> {
      const tracked = trackExecutionContext({});
      const tasks = tracked.tasks;
      let socket: Socket | undefined;
      const result = invoke(
        undefined,
        async () => {
          socket = callbacks.connect(address);
          nativeApply(nativePush, tasks, [socket.closed]);
          await socket.opened;
          return socket;
        },
        [],
        env,
        tracked,
      );
      return Promise.resolve(result).then((value: unknown) => {
        if (socket === undefined || value !== socket)
          throw new TypeError("SERVICE_BINDING_DENIED");
        return socket;
      });
    },
  };
}

/** Preserve native/private-field receivers while restoring the tenant env scope. */
export function wrapInstance<T extends object>(
  instance: T,
  env: Environment,
  tracked?: TrackedContext,
  cache?: CacheRuntime,
  hostMethods?: Readonly<Record<string, unknown>>,
  beforeFetch?: (args: unknown[]) => (() => Promise<void>) | undefined,
): T {
  if (tracked) {
    trackedInstances.set(instance, tracked);
    instanceEnvironments.set(instance, env);
  }
  return new NativeProxy(instance, {
    get(target, property) {
      const native = nativeServiceContexts.get(target);
      const isHostMethod =
        hostMethods !== undefined &&
        typeof property === "string" &&
        ownHas(hostMethods, property);
      const rpcSignal =
        native?.backgroundSignal !== undefined &&
        tracked !== undefined &&
        typeof property === "string" &&
        !NON_RPC_PROPERTIES.has(property)
          ? native.backgroundSignal
          : undefined;
      let value: unknown;
      if (isHostMethod) {
        value = hostMethods[property];
      } else if (rpcSignal !== undefined && tracked !== undefined) {
        try {
          value = withTenantEnvironment(
            env,
            () => nativeGet(target, property, target),
            tracked,
          );
        } catch (error) {
          notifyBackgroundDone(tracked, rpcSignal);
          throw error;
        }
      } else {
        value = nativeGet(target, property, target);
      }
      if (!callable(value)) {
        if (
          rpcSignal !== undefined &&
          tracked !== undefined &&
          native?.rpcGetter !== false
        ) {
          if (value instanceof Promise) {
            return value.finally(() =>
              notifyBackgroundDone(tracked, rpcSignal),
            );
          }
          notifyBackgroundDone(tracked, rpcSignal);
        }
        return value;
      }
      return (...args: unknown[]) => {
        if (
          property === "fetch" &&
          native?.completion &&
          args[0] instanceof Request &&
          tracked
        ) {
          return nativeServiceFetch(
            target,
            value,
            args[0],
            env,
            tracked,
            native,
            false,
            cache,
          );
        }
        if (rpcSignal !== undefined && tracked !== undefined) {
          let result: unknown;
          try {
            result = withTenantEnvironment(
              env,
              () => nativeApply(value, target, args),
              tracked,
            );
          } catch (error) {
            notifyBackgroundDone(tracked, rpcSignal);
            throw error;
          }
          if (result instanceof Promise) {
            return result.finally(() =>
              notifyBackgroundDone(tracked, rpcSignal),
            );
          }
          notifyBackgroundDone(tracked, rpcSignal);
          return result;
        }
        if (
          property === "fetch" &&
          cache !== undefined &&
          args[0] instanceof Request &&
          tracked
        ) {
          const operation: Callable = () =>
            cache.dispatch(
              () => nativeApply(value, target, args),
              args[0] as Request,
              tracked.context as ExecutionContext,
            );
          return invoke(target, operation, [], env, tracked);
        }
        const started = property === "fetch" ? beforeFetch?.(args) : undefined;
        let result: unknown;
        try {
          result = invoke(target, value, args, env, tracked);
        } finally {
          if (started) waitUntil(started().catch(() => undefined));
        }
        return property === "fetch" ? catchSubrequestLimit(result) : result;
      };
    },
  });
}

/** Invoke a system-owned entrypoint adapter with the same root lifecycle as public events. */
export function invokeEntrypoint(
  owner: unknown,
  fn: Callable,
  args: unknown[],
  env: Environment,
  tracked: TrackedContext,
): unknown {
  return invoke(owner, fn, args, env, tracked);
}

function normalizedEvent(kind: string, event: unknown): unknown {
  if (
    kind !== "scheduled" ||
    event === null ||
    typeof event !== "object" ||
    nativeGet(event, "type") !== undefined
  )
    return event;
  return new NativeProxy(event, {
    get(target, property) {
      if (property === "type") return "scheduled";
      const value: unknown = nativeGet(target, property, target);
      return callable(value) ? nativeApply(nativeBind, value, [target]) : value;
    },
  });
}

function scheduledInvocation(
  event: unknown,
  targets: ScheduledWorkflowRuntime["targets"],
): {
  controller: unknown;
  scheduledHandler: boolean;
  workflowBindings: string[];
  schedule: { cron: string; scheduledTime: number };
} {
  if (event === null || typeof event !== "object")
    throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
  const cron: unknown = nativeGet(event, "cron", event);
  const time: unknown = nativeGet(event, "scheduledTime", event);
  let scheduledTime = Number.NaN;
  try {
    if (
      typeof time === "number" ||
      (time !== null && typeof time === "object")
    ) {
      scheduledTime = Number(time);
    }
  } catch {
    /* rejected below */
  }
  if (
    typeof cron !== "string" ||
    cron.length < 1 ||
    cron.length > 256 ||
    !Number.isSafeInteger(scheduledTime) ||
    scheduledTime < 0 ||
    scheduledTime % 60_000 !== 0
  ) {
    throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
  }
  const target = targets.find((candidate) => candidate.cron === cron);
  if (
    !target ||
    typeof target.scheduledHandler !== "boolean" ||
    !Array.isArray(target.workflowBindings) ||
    target.workflowBindings.length > 100 ||
    (!target.scheduledHandler && target.workflowBindings.length === 0) ||
    !target.workflowBindings.every(
      (value, index) =>
        typeof value === "string" &&
        SCHEDULED_WORKFLOW_BINDING.test(value) &&
        !value.startsWith("OPEN_COMPUTE_") &&
        !value.startsWith("__") &&
        (index === 0 || target.workflowBindings[index - 1]! < value),
    )
  ) {
    throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
  }
  return {
    controller: normalizedEvent("scheduled", event),
    scheduledHandler: target.scheduledHandler,
    workflowBindings: [...target.workflowBindings],
    schedule: { cron, scheduledTime },
  };
}

async function invokeScheduledWorkflows(
  event: unknown,
  env: Environment,
  runtime: ScheduledWorkflowRuntime,
): Promise<ReturnType<typeof scheduledInvocation>> {
  const invocation = scheduledInvocation(event, runtime.targets);
  await Promise.all(
    invocation.workflowBindings.map((name) =>
      runtime.trigger(env[name], invocation.schedule),
    ),
  );
  return invocation;
}

function wrapHandler(
  owner: unknown,
  fn: Callable,
  kind: string,
  cache?: CacheRuntimeFactory,
) {
  return (event: unknown, env: Environment, ctx: ExecutionContext): unknown => {
    const boundCache = cache?.bind();
    const trustedExports = trustedContextExports(ctx);
    const wrapped = env;
    const tracked = trackExecutionContext(
      ctx,
      boundCache?.context,
      undefined,
      trustedExports,
    );
    const args = [normalizedEvent(kind, event), wrapped, tracked.context];
    if (
      kind === "fetch" &&
      boundCache !== undefined &&
      event instanceof Request
    ) {
      const operation: Callable = () =>
        boundCache.dispatch(
          () => nativeApply(fn, owner, args),
          event,
          tracked.context as ExecutionContext,
        );
      return catchSubrequestLimit(
        invoke(owner, operation, [], wrapped, tracked),
      );
    }
    const result = invoke(owner, fn, args, wrapped, tracked);
    return kind === "fetch" ? catchSubrequestLimit(result) : result;
  };
}

/** Wrap class entrypoints without replacing their native inheritance chain. */
export function wrapEntrypoint(
  target: unknown,
  name?: string,
  cache?: CacheRuntimeFactory,
  scheduledWorkflows?: ScheduledWorkflowRuntime,
): TenantConstructor {
  const Base = tenantConstructor(target);
  const Wrapped = class extends Base {
    constructor(ctx: unknown, env: Environment) {
      if (ctx === null || typeof ctx !== "object")
        throw new Error("invalid execution context");
      const boundCache = cache?.bind();
      const trustedExports = trustedContextExports(ctx);
      const service = serviceContext(ctx);
      const wrapped = overlayServiceBindings(
        env,
        service.native?.serviceBindings,
      );
      const tracked = trackExecutionContext(
        service.context as ExecutionContext,
        boundCache?.context,
        undefined,
        trustedExports,
      );
      let initialized = false;
      try {
        super(tracked.context, wrapped);
        trackedInstances.set(this, tracked);
        instanceEnvironments.set(this, wrapped);
        if (service.native) nativeServiceContexts.set(this, service.native);
        const methods = { ...hostMethods };
        const scheduled = methods.scheduled;
        if (callable(scheduled)) {
          const observed: unknown = nativeGet(this, "scheduled", this);
          const original =
            observed === scheduled
              ? nativeGet(Base.prototype, "scheduled", this)
              : observed;
          methods.scheduled = (event: unknown) =>
            nativeApply(scheduled, this, [event, original]);
        } else {
          const original: unknown = nativeGet(this, "scheduled", this);
          if (callable(original))
            methods.scheduled = (event: unknown) =>
              nativeApply(original, this, [
                normalizedEvent("scheduled", event),
                wrapped,
                tracked.context,
              ]);
        }
        const instance = wrapInstance(
          this,
          wrapped,
          tracked,
          boundCache,
          methods,
        );
        initialized = true;
        return instance;
      } finally {
        if (!initialized && service.native?.backgroundSignal) {
          notifyBackgroundDone(tracked, service.native.backgroundSignal);
        }
      }
    }
  };
  const hostMethods: Record<string, unknown> = {};
  if (name !== undefined)
    Object.defineProperty(Wrapped, "name", { value: name });
  if (scheduledWorkflows === undefined) return Wrapped;
  const Scheduled = class extends Wrapped {
    async scheduled(event: unknown, original: unknown): Promise<unknown> {
      const tracked = trackedInstances.get(this);
      const environment = instanceEnvironments.get(this);
      if (!tracked || !environment)
        throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
      const invocation = await invokeScheduledWorkflows(
        event,
        environment,
        scheduledWorkflows,
      );
      if (!invocation.scheduledHandler) return undefined;
      if (!callable(original)) throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
      return invoke(
        this,
        original,
        [invocation.controller, environment, tracked.context],
        environment,
        tracked,
      );
    }
  };
  hostMethods.scheduled = Scheduled.prototype.scheduled;
  return Scheduled;
}

/** Give object/function-style defaults an env-aware private Service fetch entrypoint. */
export function wrapDefaultService(
  raw: unknown,
  cache?: CacheRuntimeFactory,
): TenantConstructor {
  if (
    callable(raw) &&
    /^\s*class\b/.test(Function.prototype.toString.call(raw))
  ) {
    return wrapEntrypoint(raw, "__OpenComputeDefaultService", cache);
  }
  const owner = raw !== null && typeof raw === "object" ? raw : undefined;
  const fetch = owner === undefined ? raw : nativeGet(owner, "fetch");
  const connectHandler =
    owner === undefined ? undefined : nativeGet(owner, "connect");
  return class OpenComputeDefaultService extends WorkerEntrypoint<Environment> {
    readonly #environment: Environment;
    readonly #tracked: TrackedContext;
    readonly #cache: CacheRuntime | undefined;

    constructor(ctx: unknown, env: Environment) {
      if (ctx === null || typeof ctx !== "object")
        throw new Error("invalid execution context");
      const boundCache = cache?.bind();
      const trustedExports = trustedContextExports(ctx);
      const service = serviceContext(ctx);
      const wrapped = overlayServiceBindings(
        env,
        service.native?.serviceBindings,
      );
      const tracked = trackExecutionContext(
        service.context as ExecutionContext,
        boundCache?.context,
        undefined,
        trustedExports,
      );
      super(tracked.context, wrapped);
      if (service.native) nativeServiceContexts.set(this, service.native);
      this.#cache = boundCache;
      this.#environment = wrapped;
      this.#tracked = tracked;
    }

    async fetch(request: Request): Promise<Response> {
      const native = nativeServiceContexts.get(this);
      if (!native || !callable(fetch))
        throw new Error("SERVICE_BINDING_DENIED");
      return nativeServiceFetch(
        owner,
        fetch,
        request,
        this.#environment,
        this.#tracked,
        native,
        true,
        this.#cache,
      );
    }

    async connect(socket: Socket): Promise<void> {
      if (!callable(connectHandler))
        throw new Error("SERVICE_ENTRYPOINT_NOT_FOUND");
      await invoke(
        owner,
        connectHandler,
        [socket, this.#environment, this.#tracked.context],
        this.#environment,
        this.#tracked,
      );
    }
  };
}

/** Preserve object handlers, function-style fetch, and class-style Workers. */
export function wrapDefault(
  raw: unknown,
  cache?: CacheRuntimeFactory,
  scheduledWorkflows?: ScheduledWorkflowRuntime,
): unknown {
  if (raw !== null && typeof raw === "object") {
    const result: Environment = { ...raw };
    for (const key of [
      "fetch",
      "connect",
      "scheduled",
      "queue",
      "email",
      "tail",
      "tailStream",
      "test",
      "trace",
    ]) {
      const handler: unknown = nativeGet(raw, key);
      if (callable(handler))
        result[key] = wrapHandler(raw, handler, key, cache);
    }
    if (scheduledWorkflows !== undefined) {
      const scheduled: unknown = nativeGet(raw, "scheduled");
      result.scheduled = wrapHandler(
        raw,
        async (...args: unknown[]) => {
          const [event, rawEnvironment, rawContext] = args;
          if (
            rawEnvironment === null ||
            typeof rawEnvironment !== "object" ||
            Array.isArray(rawEnvironment) ||
            rawContext === null ||
            typeof rawContext !== "object" ||
            Array.isArray(rawContext)
          ) {
            throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
          }
          const env = rawEnvironment as Environment;
          const ctx = rawContext as ExecutionContext;
          const invocation = await invokeScheduledWorkflows(
            event,
            env,
            scheduledWorkflows,
          );
          if (!invocation.scheduledHandler) return undefined;
          if (!callable(scheduled))
            throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
          return nativeApply(scheduled, raw, [invocation.controller, env, ctx]);
        },
        "scheduled",
        cache,
      );
    }
    return result;
  }
  if (callable(raw)) {
    return /^\s*class\b/.test(Function.prototype.toString.call(raw))
      ? wrapEntrypoint(raw, undefined, cache, scheduledWorkflows)
      : {
          fetch: wrapHandler(undefined, raw, "fetch", cache),
          ...(scheduledWorkflows !== undefined
            ? {
                scheduled: wrapHandler(
                  undefined,
                  async (...args: unknown[]) => {
                    const [event, rawEnvironment] = args;
                    if (
                      rawEnvironment === null ||
                      typeof rawEnvironment !== "object" ||
                      Array.isArray(rawEnvironment)
                    ) {
                      throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
                    }
                    const env = rawEnvironment as Environment;
                    const invocation = await invokeScheduledWorkflows(
                      event,
                      env,
                      scheduledWorkflows,
                    );
                    if (invocation.scheduledHandler)
                      throw new Error("CRON_CUSTOM_EVENT_UNSUPPORTED");
                  },
                  "scheduled",
                  cache,
                ),
              }
            : {}),
        };
  }
  return raw;
}

/** Validation checks the actual module namespace before returning its probe handler. */
export function validationHandler(
  tenant: Environment,
  name: string,
  requireConstructor: boolean,
) {
  if (
    !ownHas(tenant, name) ||
    (requireConstructor && !constructible(tenant[name]))
  )
    throw new Error("missing entrypoint");
  return {
    fetch(): Response {
      return new Response("open-compute-validation-v1");
    },
  };
}
