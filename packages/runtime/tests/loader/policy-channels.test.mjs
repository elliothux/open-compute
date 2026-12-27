import assert from "node:assert/strict";
import test from "node:test";
import { compileRuntime, moduleUrl } from "../compiled-runtime.mjs";

const cloudflare = moduleUrl(`
  export let env = {};
  export const pending = [];
  export function withEnv(value, action) {
    const before = env;
    env = value;
    try {
      const result = action();
      if (result && typeof result.then === "function")
        return Promise.resolve(result).finally(() => { env = before; });
      env = before;
      return result;
    } catch (error) { env = before; throw error; }
  }
  export function waitUntil(promise) { pending.push(promise); promise.catch(() => {}); }
  export const exports = {};
  export function withExports(_value, action) { return action(); }
  export class WorkerEntrypoint {}
`);

const handoffUrl = moduleUrl(
  await compileRuntime("services/websocket-handoff.ts"),
);
const completionUrl = moduleUrl(
  await compileRuntime("loader/wrappers/completion.ts"),
);
const runtimeUrl = moduleUrl(
  await compileRuntime("loader/wrappers/runtime.ts", {
    "cloudflare:workers": cloudflare,
    "cloudflare-internal:workers": moduleUrl(
      "export default { withWaitUntilObserver(_observer, action) { return action(); } };",
    ),
    "../../services/websocket-handoff.js": handoffUrl,
    "./completion.js": completionUrl,
    "./loopback.js": moduleUrl(
      "export const tenantExports = () => ({}); export const loopbackDurableObjectMetadata = () => {};",
    ),
  }),
);
const { createPolicyChannelCallbacks } = await import(runtimeUrl);
const workersMock = await import(cloudflare);
const { pending, withEnv } = workersMock;

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
}

async function drainTasks() {
  const tasks = pending.splice(0);
  await Promise.all(tasks);
}

test("channel registration captures declared env descriptors", async () => {
  const binding = Object.freeze({ declared: true });
  const variables = { BINDING: binding };
  Object.defineProperty(variables, "TOKEN", {
    value: "declared-value",
    enumerable: false,
  });
  const seen = [];
  const channel = withEnv(variables, () =>
    createPolicyChannelCallbacks({
      async fetch() {
        seen.push({
          binding: workersMock.env.BINDING,
          token: Object.getOwnPropertyDescriptor(workersMock.env, "TOKEN"),
          keys: Reflect.ownKeys(workersMock.env),
        });
        return new Response("body");
      },
      connect() {
        throw Error("not called");
      },
      async hold() {
        throw Error("not called");
      },
    }),
  );
  for (let index = 0; index < 2; index++) {
    const { response, leaseBody, errorCode } = await withEnv(
      { PRIVATE_POLICY: "not captured" },
      () => channel.fetch(new Request("https://public/")),
    );
    assert.equal(leaseBody, null);
    assert.equal(errorCode, null);
    assert.equal(await response.text(), "body");
  }
  await drainTasks();
  assert.equal(seen.length, 2);
  for (const value of seen) {
    assert.equal(value.binding, binding);
    assert.deepEqual(value.token, {
      value: "declared-value",
      writable: false,
      enumerable: false,
      configurable: false,
    });
    assert.equal(value.keys.includes("PRIVATE_POLICY"), false);
  }
});

test("late response cancellation propagates real body cancellation", async () => {
  const ready = deferred();
  const end = deferred();
  let canceled = false;
  const channel = withEnv({ DECLARED: "ok" }, () =>
    createPolicyChannelCallbacks({
      async fetch() {
        ready.resolve();
        await end.promise;
        return new Response(
          new ReadableStream({
            cancel() {
              canceled = true;
            },
          }),
        );
      },
      connect() {
        throw Error("not called");
      },
      async hold() {
        throw Error("not called");
      },
    }),
  );
  const result = channel.fetch(new Request("https://late/"));
  await ready.promise;
  end.resolve();
  const { response } = await result;
  await response.body.cancel();
  await drainTasks();
  assert.equal(canceled, true);
});

test("channel TCP completion follows opened and real closed", async () => {
  const opened = deferred();
  const closed = deferred();
  const socket = { opened: opened.promise, closed: closed.promise };
  const channel = withEnv({ DECLARED: "ok" }, () =>
    createPolicyChannelCallbacks({
      async fetch() {
        throw Error("not called");
      },
      connect(address) {
        assert.equal(address, "public:443");
        return socket;
      },
      async hold() {
        throw Error("not called");
      },
    }),
  );
  let returned = false;
  const result = channel.connect("public:443").then((value) => {
    returned = true;
    return value;
  });
  await Promise.resolve();
  assert.equal(returned, false);
  opened.resolve({});
  assert.equal(await result, socket);
  closed.resolve();
  await drainTasks();
});

test("channel TCP opened rejection preserves the error", async () => {
  const opened = deferred();
  const closed = deferred();
  const channel = withEnv({}, () =>
    createPolicyChannelCallbacks({
      async fetch() {
        throw Error("not called");
      },
      connect() {
        return { opened: opened.promise, closed: closed.promise };
      },
      async hold() {
        throw Error("not called");
      },
    }),
  );
  const failure = assert.rejects(
    channel.connect("public:443"),
    /connect denied/,
  );
  opened.reject(Error("connect denied"));
  await failure;
  closed.reject(Error("connection closed"));
  await drainTasks();
});

test("channel handoff activates WebSocket lease and strips internal handoff header", async () => {
  const OriginalResponse = Response;
  class WebSocketResponse extends OriginalResponse {
    constructor(body, init = {}) {
      super(body, { ...init, status: init.status === 101 ? 200 : init.status });
      if (init.status === 101)
        Object.defineProperty(this, "status", { value: 101 });
      if (init.webSocket)
        Object.defineProperty(this, "webSocket", { value: init.webSocket });
    }
  }
  globalThis.Response = WebSocketResponse;
  try {
    const handle = "0194fb2c-1d20-7000-8000-000000000001";
    const lease = new ReadableStream({});
    const response = new Response(null, {
      status: 101,
      webSocket: {},
      headers: { "x-open-compute-service-websocket-handoffs": handle },
    });
    const activate = deferred();
    const channel = withEnv({}, () =>
      createPolicyChannelCallbacks({
        async fetch() {
          return response;
        },
        connect() {
          throw Error("not called");
        },
        async hold(handles) {
          assert.deepEqual(handles, [handle]);
          await activate.promise;
          return lease;
        },
      }),
    );
    const result = channel.fetch(new Request("https://public/"));
    await Promise.resolve();
    activate.resolve();
    const packet = await result;
    assert.equal(
      packet.response.headers.has("x-open-compute-service-websocket-handoffs"),
      false,
    );
    assert.equal(packet.leaseBody, lease);
    assert.equal(packet.errorCode, null);
    await packet.leaseBody.cancel();
    await drainTasks();
  } finally {
    globalThis.Response = OriginalResponse;
  }
});

test("failed channel activation retains the Response in a fixed failure packet for native cleanup", async () => {
  const OriginalResponse = Response;
  class WebSocketResponse extends OriginalResponse {
    constructor(body, init = {}) {
      super(body, { ...init, status: init.status === 101 ? 200 : init.status });
      if (init.status === 101)
        Object.defineProperty(this, "status", { value: 101 });
      if (init.webSocket)
        Object.defineProperty(this, "webSocket", { value: init.webSocket });
    }
  }
  globalThis.Response = WebSocketResponse;
  try {
    const handle = "0194fb2c-1d20-7000-8000-000000000002";
    const response = new Response(null, {
      status: 101,
      webSocket: {},
      headers: { "x-open-compute-service-websocket-handoffs": handle },
    });
    const channel = withEnv({}, () =>
      createPolicyChannelCallbacks({
        async fetch() {
          return response;
        },
        connect() {
          throw Error("not called");
        },
        async hold() {
          throw Error("private cause must not cross this boundary");
        },
      }),
    );
    const packet = await channel.fetch(new Request("https://public/"));
    assert.equal(packet.response.webSocket, response.webSocket);
    assert.equal(packet.leaseBody, null);
    assert.equal(packet.errorCode, "SERVICE_UNAVAILABLE");
    await drainTasks();
  } finally {
    globalThis.Response = OriginalResponse;
  }
});
