import assert from "node:assert/strict";
import test from "node:test";
import { compileRuntime, moduleUrl } from "../compiled-runtime.mjs";

const cloudflare = moduleUrl(`
  export class RpcTarget {}
  export class RpcStub {
    constructor(target) {
      const state = { target, refs: 1 };
      const makeHandle = () => {
        let disposed = false;
        return new Proxy(
          {},
          {
            get(_t, prop) {
              if (prop === "dup") {
                return () => {
                  if (disposed) throw new TypeError("RPC stub used after being disposed.");
                  state.refs += 1;
                  return makeHandle();
                };
              }
              if (prop === Symbol.dispose) {
                return () => {
                  if (disposed) return;
                  disposed = true;
                  state.refs -= 1;
                  if (state.refs === 0) state.target[Symbol.dispose]?.();
                };
              }
              const val = Reflect.get(state.target, prop);
              return typeof val === "function"
                ? (...args) => {
                    if (disposed) throw new TypeError("RPC stub used after being disposed.");
                    return Reflect.apply(val, state.target, args);
                  }
                : val;
            },
          },
        );
      };
      return makeHandle();
    }
  }
  export class WorkerEntrypoint {
    constructor(ctx, env) { this.ctx = ctx; this.env = env; }
  }
  export const background = [];
  export function waitUntil(task) { background.push(task); }
`);

const inert = moduleUrl(`
  export const routeDefaultHttp = () => "worker";
  export const tenantEnv = (_snapshot, _policy, _ctx, _factory, _versionId, _doPolicy, _do, _ep, depth) => ({
    env: {},
    depth,
  });
  export const modulesFor = (snapshot, validation, entrypointName) => ({
    mainModule: snapshot.mainModule,
    modules: snapshot.modules,
    policy: { validation, entrypointName },
  });
  export const inboundSocketTargetAddress = async () => "example.invalid:443";
  export const tunnelControl = { run: async () => {} };
  export const tunnelSockets = (...args) => tunnelControl.run(...args);
  export const assembleOnce = async (_key, factory) => factory();
  export const bindingError = (code) =>
    Object.assign(new Error(code), { stableCode: code });
  export const observedEntrypoint = (stub, _factory, _ctx, _identity, name, options) =>
    stub.getEntrypoint(name, options);
  export const doPolicy = () => ({});
  export const INTERNAL_HEADERS = ["x-open-compute-secret"];
  export const snapshotWorkerCode = () => ({});
  export const snapshotControl = {
    run: async () => ({ routeGeneration: 1, contentKind: "worker" }),
  };
  export const resolveSnapshot = (...args) => snapshotControl.run(...args);
  export const tenantGlobalOutbound = () => ({});
  export const appendServiceWebSocketHandoff = (response, handle) => {
    response.handoff = handle;
    return response;
  };
`);

globalThis.scheduler = {
  wait: (_delay, options) =>
    options?.signal
      ? new Promise((_resolve, reject) =>
          options.signal.addEventListener(
            "abort",
            () => reject(Error("cancelled deadline")),
            { once: true },
          ),
        )
      : Promise.resolve(),
};

const deadlineUrl = moduleUrl(
  await compileRuntime("services/deadline.ts", {
    "../loader/shared.js": inert,
  }),
);
const controlUrl = moduleUrl(
  await compileRuntime("services/control.ts", {
    "../loader/shared.js": inert,
  }),
);
const transportUrl = moduleUrl(
  await compileRuntime("services/transport.ts", {
    "../loader/policy.js": moduleUrl(await compileRuntime("loader/policy.ts")),
    "cloudflare:workers": cloudflare,
    "../assets/host.js": moduleUrl(
      "export function registerVersionAssets() {}",
    ),
    "../assets/router.js": inert,
    "../loader/bindings.js": inert,
    "../loader/modules.js": inert,
    "../observability/collector.js": inert,
    "./websocket-handoff.js": inert,
    "./deadline.js": deadlineUrl,
    "./control.js": controlUrl,
    "../sockets/tunnel.js": inert,
    "../loader/shared.js": inert,
  }),
);

const {
  DynamicServiceDispatcher,
  ServiceBackgroundSignal,
  ServiceFetchCompletion,
} = await import(transportUrl);
const { background } = await import(cloudflare);

function makeHarness({ targetImpl, activeVersion = "v1", depth = 1 } = {}) {
  const controlCalls = [];
  const loaderKeys = [];
  let version = activeVersion;
  let retentionCounter = 0;

  const env = {
    SYSTEM_COMPATIBILITY_DATE: "2026-09-08",
    SYSTEM_COMPATIBILITY_FLAGS: ["experimental"],
    LOADER: {
      get(runtimeKey, factory) {
        loaderKeys.push(runtimeKey);
        return {
          getEntrypoint(_name, options) {
            return targetImpl(version, options, factory);
          },
        };
      },
    },
    WORKER_LOADER_FACTORY: {
      getEntrypoint(stub, _tails, name, options) {
        return stub.getEntrypoint(name, options);
      },
    },
    BINDING_BACKEND: {
      async fetch(url, init) {
        const body = JSON.parse(init.body);
        controlCalls.push([url, body]);
        if (url.endsWith("/resolve")) {
          return Response.json({
            handle: `0194fb2c-1d20-7000-8000-00000000000${controlCalls.length}`,
            frame: crypto.randomUUID(),
            callerFrame: crypto.randomUUID(),
            deadlineMs: 30_000,
            target: {
              kind: "worker",
              loaderKey: `account/target/${version}`,
              workerCodeSha256: "a".repeat(64),
              routeGeneration: 1,
              contentKind: "worker",
            },
          });
        }
        if (url.endsWith("/retain")) {
          retentionCounter += 1;
          return Response.json({ retention: `ret-${retentionCounter}` });
        }
        return Response.json({ ok: true });
      },
    },
  };

  const ctx = {
    props: {
      versionId: "caller-v1",
      bindingName: "TARGET",
      descriptorSha256: "b".repeat(64),
      depth,
    },
    exports: {
      ServiceFetchCompletion: ({ props }) =>
        new ServiceFetchCompletion({ props }, env),
      ServiceBackgroundSignal: ({ props }) =>
        new ServiceBackgroundSignal({ props }, env),
    },
    waitUntil(p) {
      background.push(p);
    },
  };

  return {
    dispatcher: new DynamicServiceDispatcher(ctx, env),
    controlCalls,
    loaderKeys,
    setVersion(next) {
      version = next;
    },
  };
}

test("DynamicServiceDispatcher resolves active target per call for HTTP fetch and tracks deploy promotion", async () => {
  const seenProps = [];
  const h = makeHarness({
    targetImpl(version, options) {
      return {
        async fetch(request) {
          seenProps.push({
            version,
            hasInternalHeader: request.headers.has("x-open-compute-secret"),
          });
          await options.props.__OPEN_COMPUTE_SERVICE_CONTEXT.completion.fetch(
            "https://service-completion.internal/",
          );
          return new Response(`reply-${version}`);
        },
      };
    },
  });

  const first = await h.dispatcher.fetch(
    new Request("https://service.test/one", {
      headers: { "x-open-compute-secret": "nope" },
    }),
  );
  assert.equal(await first.text(), "reply-v1");
  assert.equal(seenProps[0].hasInternalHeader, false);

  h.setVersion("v2");
  const second = await h.dispatcher.fetch(
    new Request("https://service.test/two"),
  );
  assert.equal(await second.text(), "reply-v2");
  assert.equal(h.loaderKeys.length, 2);
  assert.ok(h.loaderKeys[0].includes("/v1/"));
  assert.ok(h.loaderKeys[1].includes("/v2/"));
  assert.ok(
    h.controlCalls.some(([url]) =>
      url.endsWith("/internal/services/v1/complete"),
    ),
  );
  assert.ok(
    h.controlCalls.some(([url]) =>
      url.endsWith("/internal/services/v1/root/complete"),
    ),
  );
});

test("DynamicServiceDispatcher supports JS RPC methods, getters, structured errors, and retained RpcTarget capabilities", async () => {
  let disposedUnderlying = 0;
  const h = makeHarness({
    targetImpl(version, options) {
      const signal = () =>
        options.props.__OPEN_COMPUTE_SERVICE_CONTEXT.backgroundSignal.fetch(
          "https://service-completion.internal/",
        );
      return {
        async multiply(a, b) {
          await signal();
          return a * b;
        },
        get label() {
          return signal().then(() => `label-${version}`);
        },
        async bindingProps() {
          await signal();
          return JSON.parse(
            '{"constructor":{"enabled":true},"nested":[1,{"__proto__":"ordinary JSON data"}]}',
          );
        },
        async failure() {
          await signal();
          throw new Error("business-failure");
        },
        async capability(name) {
          await signal();
          const stub = Object.assign(() => `called:${name}`, {
            ping: async (suffix) => `${version}:${name}:${suffix}`,
            get label() {
              return `label:${version}:${name}`;
            },
            dup: () => stub,
            [Symbol.dispose]() {
              disposedUnderlying += 1;
            },
          });
          return stub;
        },
      };
    },
  });

  assert.equal(await h.dispatcher.multiply(6, 7), 42);
  assert.equal(await h.dispatcher.label, "label-v1");
  const propsResult = await h.dispatcher.bindingProps();
  assert.equal(
    JSON.stringify(propsResult),
    '{"constructor":{"enabled":true},"nested":[1,{"__proto__":"ordinary JSON data"}]}',
  );
  assert.equal(Object.hasOwn(propsResult.nested[1], "__proto__"), true);
  await assert.rejects(() => h.dispatcher.failure(), /business-failure/);

  const cap = await h.dispatcher.capability("held");
  assert.equal(await cap.ping("ok"), "v1:held:ok");
  assert.ok(
    h.controlCalls.some(([url]) =>
      url.endsWith("/internal/services/v1/retain"),
    ),
  );
  const dup = cap.dup();
  cap[Symbol.dispose]();
  assert.equal(
    h.controlCalls.some(([url]) =>
      url.endsWith("/internal/services/v1/release"),
    ),
    false,
  );
  assert.equal(await dup.ping("still-alive"), "v1:held:still-alive");
  dup[Symbol.dispose]();
  await Promise.allSettled(background.splice(0));
  assert.equal(disposedUnderlying, 1);
  assert.ok(
    h.controlCalls.some(([url]) =>
      url.endsWith("/internal/services/v1/release"),
    ),
  );
});

test("DynamicServiceDispatcher enforces MAX_SERVICE_DEPTH recursion cap before calling backend", async () => {
  const h = makeHarness({
    depth: 17,
    targetImpl() {
      throw new Error("must not load target");
    },
  });
  await assert.rejects(
    h.dispatcher.fetch(new Request("https://service.test/recurse")),
    /SERVICE_LIMIT_EXCEEDED/,
  );
  await assert.rejects(() => h.dispatcher.recurse(), /SERVICE_LIMIT_EXCEEDED/);
  assert.equal(h.controlCalls.length, 0);
});
