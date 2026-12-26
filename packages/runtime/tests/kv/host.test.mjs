import assert from "node:assert/strict";
import test from "node:test";
import { importRuntime, moduleUrl } from "../compiled-runtime.mjs";

const calls = [];
let nextResponse = () =>
  new Response("hello", {
    status: 200,
    headers: {
      "CF-Cache-Status": "MISS",
      "CF-KV-Metadata": '{"a":1}',
    },
  });

const { BuiltinKvEntrypoint } = await importRuntime("kv/host.ts", {
  "cloudflare:workers": moduleUrl(
    "export class WorkerEntrypoint { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }",
  ),
  "../builtin/kv.js": moduleUrl(`
    export default {
      async fetch(request, env, ctx) {
        return env.__onFetch(request, ctx);
      },
    };
  `),
});

function makeEntrypoint(props) {
  const env = {
    __onFetch(request, ctx) {
      calls.push({
        method: request.method,
        url: request.url,
        namespace: ctx.props?.namespace,
      });
      return nextResponse(request, ctx);
    },
  };
  return new BuiltinKvEntrypoint({ props }, env);
}

test("BuiltinKvEntrypoint forwards to /workerd/kv.js with props.namespace and strips local CF-Cache-Status", async () => {
  calls.length = 0;
  nextResponse = () =>
    new Response("value-bytes", {
      status: 200,
      headers: {
        "CF-Cache-Status": "MISS",
        "CF-KV-Metadata": '{"k":"v"}',
      },
    });
  const ep = makeEntrypoint({
    namespace:
      "019c0000-0000-7000-8000-000000000001:019c0000-0000-7000-8000-000000000002",
    permissions: { read: true, write: true },
  });
  const res = await ep.fetch(
    new Request("https://fake-host/key?urlencoded=true"),
  );
  assert.equal(res.status, 200);
  assert.equal(await res.text(), "value-bytes");
  assert.equal(res.headers.get("cf-kv-metadata"), '{"k":"v"}');
  assert.equal(res.headers.has("cf-cache-status"), false);
  assert.deepEqual(calls, [
    {
      method: "GET",
      url: "https://fake-host/key?urlencoded=true",
      namespace:
        "019c0000-0000-7000-8000-000000000001:019c0000-0000-7000-8000-000000000002",
    },
  ]);
});

test("BuiltinKvEntrypoint enforces read/write permissions and drains rejected PUT bodies", async () => {
  calls.length = 0;
  let bodyDrained = false;
  const readonly = makeEntrypoint({
    namespace: "inst:res",
    permissions: { read: true, write: false },
  });
  const putStream = new ReadableStream({
    start(controller) {
      controller.enqueue(new TextEncoder().encode("denied-payload"));
      controller.close();
      bodyDrained = true;
    },
  });
  const deniedPut = await readonly.fetch(
    new Request("https://fake-host/k?urlencoded=true", {
      method: "PUT",
      body: putStream,
      duplex: "half",
    }),
  );
  assert.equal(deniedPut.status, 403);
  assert.equal(deniedPut.statusText, "BINDING_PERMISSION_DENIED");
  assert.equal(bodyDrained, true);
  assert.equal(calls.length, 0);

  const deniedDelete = await readonly.fetch(
    new Request("https://fake-host/k?urlencoded=true", { method: "DELETE" }),
  );
  assert.equal(deniedDelete.status, 403);
  assert.equal(deniedDelete.statusText, "BINDING_PERMISSION_DENIED");
  assert.equal(calls.length, 0);

  const writeonly = makeEntrypoint({
    namespace: "inst:res",
    permissions: { read: false, write: true },
  });
  const deniedGet = await writeonly.fetch(
    new Request("https://fake-host/k?urlencoded=true", { method: "GET" }),
  );
  assert.equal(deniedGet.status, 403);
  assert.equal(deniedGet.statusText, "BINDING_PERMISSION_DENIED");
  assert.equal(calls.length, 0);
});

test("BuiltinKvEntrypoint rejects missing or empty namespace", async () => {
  const ep = makeEntrypoint({ namespace: "" });
  const res = await ep.fetch(
    new Request("https://fake-host/k?urlencoded=true"),
  );
  assert.equal(res.status, 400);
  assert.equal(res.statusText, "KV_NAMESPACE_INVALID");
});

test("BuiltinKvEntrypoint normalizes /workerd/kv.js error statusText to match Cloudflare production", async () => {
  const ep = makeEntrypoint({
    namespace: "inst:res",
    permissions: { read: true, write: true },
  });
  const cases = [
    [
      new Request("https://fake-host/%ED%A0%80?urlencoded=true"),
      400,
      "Invalid key encoding",
      "Could not URL-decode key name",
    ],
    [
      new Request("https://fake-host/bulk/get", { method: "POST" }),
      400,
      "Key names must not be empty",
      "Key name  is not legal",
    ],
    [
      new Request("https://fake-host/bulk/get", { method: "POST" }),
      400,
      'Illegal key name ".". Please use a different name.',
      "Key name . is not legal",
    ],
    [
      new Request("https://fake-host/bulk/get", { method: "POST" }),
      400,
      'Illegal key name "..". Please use a different name.',
      "Key name .. is not legal",
    ],
    [
      new Request("https://fake-host/bulk/get", { method: "POST" }),
      414,
      "UTF-8 encoded length of 513 exceeds key length limit of 512.",
      "Encoded length of 513 is too long",
    ],
    [
      new Request("https://fake-host/?key_count_limit=1001"),
      400,
      "Invalid key_count_limit of 1001. Please specify an integer less than 1000.",
      "Invalid key_count_limit of 1001. Please specify integer less than 1000.",
    ],
    [
      new Request("https://fake-host/k?urlencoded=true", { method: "PUT" }),
      413,
      "Metadata length of 1025 exceeds limit of 1024.",
      "Payload Too Large",
    ],
  ];
  for (const [req, status, upstreamText, expectedText] of cases) {
    nextResponse = () =>
      new Response(null, { status, statusText: upstreamText });
    const res = await ep.fetch(req);
    assert.equal(res.status, status);
    assert.equal(res.statusText, expectedText);
  }
});
