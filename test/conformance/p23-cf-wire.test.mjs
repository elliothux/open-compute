import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import test from "node:test";

const cfRoot = new URL("../../node_modules/cf/", import.meta.url);
const cfVersion = JSON.parse(
  readFileSync(new URL("package.json", cfRoot)),
).version;
// The 1.4.0 deploy implementation imports export g from this exact bundle.
// Exports f and _ configure its API client and Worker Version discovery.
const source = new URL("dist/deploy-context-d03c905d.mjs", cfRoot);
const sourceSha256 = createHash("sha256")
  .update(readFileSync(source))
  .digest("hex");
const { g: deploy, f: configure, _: initialize } = await import(source.href);
const contract = JSON.parse(
  readFileSync(new URL("fixtures/containers-cf-wire.json", import.meta.url)),
);
const account = "00000000000000000000000000000001";
const namespace = "00000000000000000000000000000002";
const oldImage = `registry.example/app@sha256:${"a".repeat(64)}`;
const newImage = `registry.example/app@sha256:${"b".repeat(64)}`;
const container = {
  name: "container-app",
  class_name: "ContainerClass",
  max_instances: 4,
  instance_type: "lite",
  scheduling_policy: "default",
  constraints: { tiers: [1, 2] },
  rollout_active_grace_period: 0,
  rollout_kind: "full_auto",
  rollout_step_percentage: [10, 100],
  observability: { logs_enabled: true },
};
const worker = {
  containers: [container],
  durable_objects: {
    bindings: [{ name: "CONTAINER", class_name: container.class_name }],
  },
};

async function capture({
  existing,
  image = oldImage,
  config = container,
  failRollout = false,
  expectedError,
}) {
  const requests = [];
  const originalFetch = globalThis.fetch;
  const versionPath = `/accounts/${account}/workers/scripts/container-worker/versions/worker-version`;
  const applicationsPath = `/client/v4/accounts/${account}/containers/applications`;
  const server = createServer(async (request, response) => {
    try {
      assert.equal(request.headers.authorization, "Bearer fixture-token");
      const path = request.url;
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const wire = { method: request.method, path };
      if (chunks.length)
        wire.body = JSON.parse(Buffer.concat(chunks).toString());
      requests.push(wire);
      let result;
      if (request.method === "GET" && path === versionPath) {
        result = {
          resources: {
            bindings: [
              {
                type: "durable_object_namespace",
                class_name: container.class_name,
                namespace_id: namespace,
              },
            ],
          },
        };
      } else if (request.method === "GET" && path === applicationsPath) {
        result = existing === undefined ? [] : [existing];
      } else if (request.method === "POST" && path === applicationsPath) {
        result = { ...wire.body, id: "application-id" };
      } else if (
        request.method === "PATCH" &&
        path === `${applicationsPath}/application-id`
      ) {
        result = { ...existing, ...wire.body };
      } else if (
        request.method === "POST" &&
        path === `${applicationsPath}/application-id/rollouts`
      ) {
        if (failRollout) {
          response.writeHead(400, { "content-type": "application/json" });
          response.end(
            JSON.stringify({
              success: false,
              errors: [{ code: 1001, message: "fixture rollout denied" }],
              messages: [],
            }),
          );
          return;
        }
        result = { id: "rollout-id" };
      } else {
        throw new Error(`Unexpected request: ${request.method} ${path}`);
      }
      response.writeHead(200, { "content-type": "application/json" });
      response.end(
        JSON.stringify({ success: true, errors: [], messages: [], result }),
      );
    } catch (error) {
      response.writeHead(500, { "content-type": "application/json" });
      response.end(
        JSON.stringify({
          success: false,
          errors: [{ code: 1002, message: String(error) }],
          messages: [],
        }),
      );
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  globalThis.fetch = (input, options) => {
    const url = new URL(input instanceof Request ? input.url : input);
    assert.equal(url.origin, origin, "cf must stay on the fixture origin");
    return originalFetch(input, options);
  };
  configure(account, "fixture-token", `${origin}/client/v4`);
  initialize({
    logger: {
      debug() {},
      debugWithSanitization() {},
      log() {},
      warn() {},
      error() {},
    },
    async fetchResult(_config, path) {
      assert.equal(path, versionPath);
      const response = await fetch(`${origin}${path}`, {
        headers: { authorization: "Bearer fixture-token" },
      });
      assert.equal(response.status, 200);
      return (await response.json()).result;
    },
  });
  let error;
  try {
    await deploy(
      { ...worker, containers: [config] },
      [{ container: config, imageRef: { remoteDigest: image } }],
      {
        versionId: "worker-version",
        accountId: account,
        scriptName: "container-worker",
        configFileName: "cloudflare.config.ts",
      },
    );
  } catch (caught) {
    error = caught;
  } finally {
    globalThis.fetch = originalFetch;
    await new Promise((resolve, reject) =>
      server.close((failure) => (failure ? reject(failure) : resolve())),
    );
  }
  if (expectedError) {
    assert.ok(error instanceof Error);
    assert.match(error.message, expectedError);
  } else if (error) {
    throw error;
  }
  return requests;
}

test("P23 pins the actual cf standard Container deploy producer", () => {
  assert.equal(cfVersion, contract.cfVersion);
  assert.equal(sourceSha256, contract.deployModuleSha256);
});

test("cf creates an application only after resolving the uploaded Worker Version", async () => {
  const requests = await capture({});
  assert.deepEqual(requests, contract.create);
});

test("cf modifies an application before creating a separate progressive rollout", async () => {
  const requests = await capture({
    existing: contract.application,
    image: newImage,
  });
  assert.deepEqual(requests, contract.update);
});

test("cf skips application mutation for an unchanged effective configuration", async () => {
  const requests = await capture({ existing: contract.application });
  assert.deepEqual(requests, contract.create.slice(0, 2));
});

test("cf rollout none prevents both configuration mutation and rollout", async () => {
  const requests = await capture({
    existing: contract.application,
    image: newImage,
    config: { ...container, rollout_kind: "none" },
  });
  assert.deepEqual(requests, contract.create.slice(0, 2));
});

test("cf rejects an existing application owned by a different namespace", async () => {
  const requests = await capture({
    existing: {
      ...contract.application,
      durable_objects: { namespace_id: "other-namespace" },
    },
    expectedError: /different durable object namespace/,
  });
  assert.deepEqual(requests, contract.create.slice(0, 2));
});

test("cf propagates rollout failure after the successful application mutation", async () => {
  const requests = await capture({
    existing: contract.application,
    image: newImage,
    failRollout: true,
    expectedError: /fixture rollout denied/,
  });
  assert.deepEqual(requests, contract.update);
});
