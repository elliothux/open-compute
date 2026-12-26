import { describe, expect, test } from "bun:test";
import type { WorkerEndpoint } from "@open-compute/sdk";
import type { ManagementClient } from "../../src/lib/management-client";
import {
  saveWorkerResourceBinding,
  selectPrimaryEndpointUrl,
} from "../../src/lib/worker-bindings";

function createMockClient(options: {
  initialVersionIds: string[];
  newVersionIds: string[];
  savedBindings: Record<string, unknown>[];
}) {
  let listCalls = 0;
  let editPayload: unknown = null;
  let deployPayload: unknown = null;

  const client = {
    workers: {
      scripts: {
        versions: {
          list: () => {
            listCalls += 1;
            const ids =
              listCalls === 1
                ? options.initialVersionIds
                : [...options.initialVersionIds, ...options.newVersionIds];
            return {
              async *[Symbol.asyncIterator]() {
                for (const id of ids) {
                  yield { id };
                }
              },
            };
          },
        },
        scriptAndVersionSettings: {
          edit: async (_workerId: string, body: unknown) => {
            editPayload = body;
            return { bindings: options.savedBindings };
          },
        },
        deployments: {
          create: async (_workerId: string, body: unknown) => {
            deployPayload = body;
            return { id: "dep-1" };
          },
        },
      },
    },
  } as unknown as ManagementClient;

  return {
    client,
    getEditPayload: () => editPayload,
    getDeployPayload: () => deployPayload,
  };
}

describe("worker-bindings", () => {
  test("selectPrimaryEndpointUrl prefers public_origin over local_origin and preserves non-default port", () => {
    const endpoints: WorkerEndpoint[] = [
      {
        id: "local",
        kind: "local_origin",
        transport: "local",
        url: "http://127.0.0.1:8787/",
      } as unknown as WorkerEndpoint,
      {
        id: "public",
        kind: "public_origin",
        transport: "external_proxy",
        url: "https://worker.example.test:8443/",
      } as unknown as WorkerEndpoint,
    ];
    expect(selectPrimaryEndpointUrl(endpoints)).toBe(
      "https://worker.example.test:8443/",
    );
    expect(selectPrimaryEndpointUrl([endpoints[0]!])).toBe(
      "http://127.0.0.1:8787/",
    );
    expect(selectPrimaryEndpointUrl([])).toBeUndefined();
  });

  test("saveWorkerResourceBinding saves immutable version, verifies exact binding, and deploys it", async () => {
    const mock = createMockClient({
      initialVersionIds: ["ver-1"],
      newVersionIds: ["ver-2"],
      savedBindings: [
        { type: "kv_namespace", name: "MY_KV", namespace_id: "ns-1" },
      ],
    });

    const versionId = await saveWorkerResourceBinding(
      mock.client,
      "inst-1",
      "demo-worker",
      ["EXISTING"],
      {
        type: "kv_namespace",
        originalName: null,
        name: "MY_KV",
        namespaceId: "ns-1",
      },
    );

    expect(versionId).toBe("ver-2");
    expect(mock.getDeployPayload()).toEqual({
      account_id: "inst-1",
      strategy: "percentage",
      versions: [{ version_id: "ver-2", percentage: 100 }],
      annotations: { "workers/message": "Add KV namespace binding" },
    });
  });

  test("saveWorkerResourceBinding supports browser and service bindings with props", async () => {
    const browserMock = createMockClient({
      initialVersionIds: ["ver-1"],
      newVersionIds: ["ver-2"],
      savedBindings: [{ type: "browser", name: "BROWSER" }],
    });
    const browserVer = await saveWorkerResourceBinding(
      browserMock.client,
      "inst-1",
      "demo-worker",
      [],
      { type: "browser", originalName: null, name: "BROWSER" },
    );
    expect(browserVer).toBe("ver-2");

    const svcMock = createMockClient({
      initialVersionIds: ["ver-2"],
      newVersionIds: ["ver-3"],
      savedBindings: [
        {
          type: "service",
          name: "RPC",
          service: "target-worker",
          entrypoint: "ApiEntrypoint",
          props: { b: 2, a: 1 },
        },
      ],
    });
    const svcVer = await saveWorkerResourceBinding(
      svcMock.client,
      "inst-1",
      "demo-worker",
      ["BROWSER"],
      {
        type: "service",
        originalName: null,
        name: "RPC",
        service: "target-worker",
        entrypoint: "ApiEntrypoint",
        props: { a: 1, b: 2 },
      },
    );
    expect(svcVer).toBe("ver-3");
  });

  test("refuses to deploy if new version cannot be uniquely identified or verification fails", async () => {
    const ambiguous = createMockClient({
      initialVersionIds: ["ver-1"],
      newVersionIds: ["ver-2", "ver-3"],
      savedBindings: [{ type: "images", name: "IMG" }],
    });
    await expect(
      saveWorkerResourceBinding(ambiguous.client, "inst-1", "w", [], {
        type: "images",
        originalName: null,
        name: "IMG",
      }),
    ).rejects.toThrow("could not be identified uniquely");
    expect(ambiguous.getDeployPayload()).toBeNull();

    const mismatch = createMockClient({
      initialVersionIds: ["ver-1"],
      newVersionIds: ["ver-2"],
      savedBindings: [
        { type: "r2_bucket", name: "BUCKET", bucket_name: "wrong" },
      ],
    });
    await expect(
      saveWorkerResourceBinding(mismatch.client, "inst-1", "w", [], {
        type: "r2_bucket",
        originalName: null,
        name: "BUCKET",
        bucketName: "expected",
      }),
    ).rejects.toThrow("does not match");
    expect(mismatch.getDeployPayload()).toBeNull();
  });
});
