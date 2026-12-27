import { describe, expect, test } from "bun:test";
import { APIError } from "@open-compute/sdk";
import {
  buildCliDeployCommand,
  buildInstanceDeployUrl,
  buildShareableDeployLink,
  hasConflictingSources,
} from "../../../website/src/pages/deploy/_deploy-utils";
import {
  createDashboardQueryClient,
  createManagementClient,
  createV4HttpError,
} from "../../src/lib/management-client";
import {
  controlDaemonInstance,
  getInstanceGeneration,
  listDaemonInstances,
  notifyUnauthorized,
  parseSafePostLoginPath,
  registerUnauthorizedHandler,
  sanitizeSafeDeployRepoUrl,
} from "../../src/lib/operator-auth";
import { queryKeys, workflowQuery } from "../../src/lib/query-keys";
import { fetchR2ObjectBlob } from "../../src/lib/r2-transfer";
import {
  MAX_PLAYGROUND_INSTANCES,
  normalizePlaygroundInstanceSelection,
} from "../../src/routes/ai-search/-playground";
import {
  buildDeployExecuteBody,
  requestDeployPlan,
  sanitizeDeploySearch,
} from "../../src/routes/deploy";
import {
  decodeKvValueBytes,
  formatBinaryPreview,
  isKvPreviewFallbackError,
  resolveKvEditPayloadValue,
  summarizeBulkKvResult,
} from "../../src/routes/kv/-pairs";
import { listR2BucketsPage } from "../../src/routes/r2/index";
import { fetchTemplateCatalog } from "../../src/routes/templates";

describe("dashboard regression fixes", () => {
  test("workflowQuery uses explicit detail segment to avoid collisions with list and settings", () => {
    expect(workflowQuery(null, "inst-1", "list").queryKey).toEqual([
      "ocd",
      "inst-1",
      "workflows",
      "detail",
      "list",
    ]);
    expect(workflowQuery(null, "inst-1", "settings").queryKey).toEqual([
      "ocd",
      "inst-1",
      "workflows",
      "detail",
      "settings",
    ]);
    expect(queryKeys.workflows("inst-1", "list")).toEqual([
      "ocd",
      "inst-1",
      "workflows",
      "list",
    ]);
    expect(queryKeys.workflows("inst-1", "settings")).toEqual([
      "ocd",
      "inst-1",
      "workflows",
      "settings",
    ]);
    expect(queryKeys.accounts("inst-1")).toEqual(["ocd", "inst-1", "accounts"]);
    expect(queryKeys.daemonInstances("inst-1")).toEqual([
      "ocd",
      "inst-1",
      "daemon-instances",
    ]);
  });

  test("createV4HttpError preserves HTTP status as SDK APIError for global 401 handling", () => {
    const withPayload = createV4HttpError(401, "Unauthorized", {
      errors: [{ message: "expired" }],
    });
    expect(withPayload).toBeInstanceOf(APIError);
    expect(withPayload.status).toBe(401);
    expect(withPayload.message).toContain("expired");

    const withoutPayload = createV4HttpError(401, "Session expired");
    expect(withoutPayload).toBeInstanceOf(APIError);
    expect(withoutPayload.status).toBe(401);
    expect(withoutPayload.message).toContain("Session expired");
  });

  test("decodeKvValueBytes handles UTF-8 and non-UTF-8 binary values cleanly", () => {
    const textBytes = new TextEncoder().encode("hello kv").buffer;
    const textDecoded = decodeKvValueBytes(textBytes);
    expect(textDecoded.isBinary).toBe(false);
    expect(textDecoded.text).toBe("hello kv");

    const rawBinary = new Uint8Array([0xff, 0xfe, 0x00, 0x01]).buffer;
    const binDecoded = decodeKvValueBytes(rawBinary);
    expect(binDecoded.isBinary).toBe(true);
    expect(binDecoded.text).toBeNull();
    expect(formatBinaryPreview(binDecoded.bytes)).toBe("ff fe 00 01");
  });

  test("summarizeBulkKvResult detects partial failures accurately", () => {
    expect(
      summarizeBulkKvResult(
        { successful_key_count: 3, unsuccessful_keys: [] },
        3,
      ),
    ).toEqual({
      successfulCount: 3,
      unsuccessfulKeys: [],
      isPartial: false,
    });

    expect(
      summarizeBulkKvResult(
        { successful_key_count: 1, unsuccessful_keys: ["k2", "k3"] },
        3,
      ),
    ).toEqual({
      successfulCount: 1,
      unsuccessfulKeys: ["k2", "k3"],
      isPartial: true,
    });
  });

  test("normalizePlaygroundInstanceSelection deduplicates and enforces 1-10 cap", () => {
    const ids = Array.from({ length: 14 }, (_, i) => `inst-${i}`);
    const selected = normalizePlaygroundInstanceSelection([
      "inst-0",
      "",
      " ",
      ...ids,
    ]);
    expect(selected).toHaveLength(MAX_PLAYGROUND_INSTANCES);
    expect(new Set(selected).size).toBe(MAX_PLAYGROUND_INSTANCES);
    expect(selected[0]).toBe("inst-0");
    expect(selected[9]).toBe("inst-9");
  });

  test("sanitizeDeploySearch preserves valid build mode and drops invalid values", () => {
    expect(
      sanitizeDeploySearch({
        repo: "https://github.com/org/app",
        mode: "broker_build",
      }),
    ).toEqual({
      repo: "https://github.com/org/app",
      mode: "broker_build",
    });

    expect(
      sanitizeDeploySearch({
        repo: "https://github.com/org/app",
        mode: "invalid_mode",
      }),
    ).toEqual({
      repo: "https://github.com/org/app",
    });
  });

  test("website deploy launcher enforces mutual exclusion between repo and template", () => {
    const conflicting = {
      repo: "https://github.com/org/app",
      ref: "",
      subdir: "",
      template: "kv-counter",
      name: "",
    };
    expect(hasConflictingSources(conflicting)).toBe(true);
    expect(
      buildInstanceDeployUrl("http://127.0.0.1:8787", conflicting),
    ).toBeNull();
    expect(buildCliDeployCommand(conflicting, "posix")).toBeNull();
    expect(buildShareableDeployLink(conflicting)).toBeNull();

    const repoOnly = { ...conflicting, template: "" };
    expect(hasConflictingSources(repoOnly)).toBe(false);
    expect(buildInstanceDeployUrl("http://127.0.0.1:8787", repoOnly)).toContain(
      "repo=",
    );
  });

  test("binary KV edit never falls back to empty string and preserves bytes only when opted in", async () => {
    const rawBinary = new Uint8Array([0xff, 0xfe, 0x00, 0x01]);
    const decoded = decodeKvValueBytes(rawBinary.buffer);
    expect(resolveKvEditPayloadValue(decoded, "", null)).toBeNull();
    expect(resolveKvEditPayloadValue(undefined, "ignored", null)).toBeNull();

    const preserved = resolveKvEditPayloadValue(decoded, "", null, {
      preserveBinaryOnMetadataOnly: true,
    });
    expect(preserved).toBeInstanceOf(Blob);
    expect(new Uint8Array(await (preserved as Blob).arrayBuffer())).toEqual(
      rawBinary,
    );

    const replacement = new File([new Uint8Array([1, 2, 3])], "bin.dat");
    expect(resolveKvEditPayloadValue(decoded, "", replacement)).toBe(
      replacement,
    );

    const textDecoded = decodeKvValueBytes(
      new TextEncoder().encode("ok").buffer,
    );
    expect(resolveKvEditPayloadValue(textDecoded, "updated", null)).toBe(
      "updated",
    );
  });

  test("isKvPreviewFallbackError rethrows 401/403/5xx/AbortError and only falls back on decoding errors", () => {
    expect(isKvPreviewFallbackError(createV4HttpError(401, "expired"))).toBe(
      false,
    );
    expect(isKvPreviewFallbackError(createV4HttpError(403, "forbidden"))).toBe(
      false,
    );
    expect(isKvPreviewFallbackError(createV4HttpError(500, "boom"))).toBe(
      false,
    );
    expect(
      isKvPreviewFallbackError(new DOMException("aborted", "AbortError")),
    ).toBe(false);
    expect(
      isKvPreviewFallbackError(createV4HttpError(400, "invalid utf8")),
    ).toBe(true);
    expect(isKvPreviewFallbackError(new SyntaxError("bad json"))).toBe(true);
  });

  test("listR2BucketsPage preserves result_info.cursor across multiple pages via the real SDK", async () => {
    const originalFetch = globalThis.fetch;
    const requestedCursors: Array<string | null> = [];
    globalThis.fetch = (async (input: unknown) => {
      const url = new URL(String(input));
      const cursor = url.searchParams.get("cursor");
      requestedCursors.push(cursor);
      if (!cursor) {
        return new Response(
          JSON.stringify({
            success: true,
            result: {
              buckets: Array.from({ length: 50 }, (_, i) => ({
                name: `bucket-${i}`,
              })),
            },
            result_info: {
              count: 50,
              cursor: "page-2-cursor",
              per_page: 50,
              total_count: 51,
            },
            errors: [],
            messages: [],
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      return new Response(
        JSON.stringify({
          success: true,
          result: { buckets: [{ name: "bucket-50" }] },
          result_info: {
            count: 1,
            cursor: "",
            per_page: 50,
            total_count: 51,
          },
          errors: [],
          messages: [],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }) as unknown as typeof fetch;

    try {
      const client = createManagementClient("tok-r2");
      const page1 = await listR2BucketsPage(client, {
        account_id: "inst-1",
        per_page: 50,
      });
      expect(page1.buckets).toHaveLength(50);
      expect(page1.cursor).toBe("page-2-cursor");
      expect(page1.totalCount).toBe(51);

      const page2 = await listR2BucketsPage(client, {
        account_id: "inst-1",
        cursor: page1.cursor!,
        per_page: 50,
      });
      expect(page2.buckets).toEqual([{ name: "bucket-50" }]);
      expect(page2.cursor).toBeUndefined();
      expect(requestedCursors).toEqual([null, "page-2-cursor"]);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  test("raw helpers preserve HTTP 401 status and trigger centralized unauthorized handler", async () => {
    const originalFetch = globalThis.fetch;
    let unauthorizedCalls = 0;
    const unregister = registerUnauthorizedHandler(() => {
      unauthorizedCalls += 1;
    });
    globalThis.fetch = (async () =>
      new Response(JSON.stringify({ success: false }), {
        status: 401,
        headers: { "content-type": "application/json" },
      })) as unknown as typeof fetch;

    try {
      await expect(listDaemonInstances("tok")).rejects.toMatchObject({
        status: 401,
      });
      await expect(
        controlDaemonInstance("tok", "inst-1", "start"),
      ).rejects.toMatchObject({ status: 401 });
      await expect(
        fetchR2ObjectBlob({
          token: "tok",
          instanceId: "inst-1",
          bucketId: "b1",
          key: "a.bin",
        }),
      ).rejects.toMatchObject({ status: 401 });
      expect(unauthorizedCalls).toBe(3);
    } finally {
      unregister();
      globalThis.fetch = originalFetch;
    }
  });

  test("sanitizeSafeDeployRepoUrl strips credentials, query, fragment, and non-HTTPS URLs", () => {
    expect(sanitizeSafeDeployRepoUrl("https://github.com/org/app")).toBe(
      "https://github.com/org/app",
    );
    expect(sanitizeSafeDeployRepoUrl("artifacts:team/repo")).toBe(
      "artifacts:team/repo",
    );
    expect(
      sanitizeSafeDeployRepoUrl("https://user:secret@github.com/org/app"),
    ).toBeNull();
    expect(
      sanitizeSafeDeployRepoUrl("https://github.com/org/app?token=abc"),
    ).toBeNull();
    expect(
      sanitizeSafeDeployRepoUrl("https://github.com/org/app#frag"),
    ).toBeNull();
    expect(sanitizeSafeDeployRepoUrl("http://github.com/org/app")).toBeNull();
    expect(
      sanitizeSafeDeployRepoUrl("https://github.com:8443/org/app"),
    ).toBeNull();
    expect(sanitizeSafeDeployRepoUrl("artifacts:../bad")).toBeNull();

    expect(
      sanitizeDeploySearch({
        repo: "https://user:pass@github.com/org/app",
        ref: "main",
      }),
    ).toEqual({ ref: "main" });

    expect(
      parseSafePostLoginPath(
        "/operator/deploy",
        "?repo=https%3A%2F%2Fgithub.com%2Forg%2Fapp%3Ftoken%3Dsecret&ref=main",
      ),
    ).toEqual({ to: "/deploy", search: { ref: "main" } });
  });

  test("unchanged KV metadata/TTL save preserves exact bytes through SDK multipart serialization", async () => {
    const samples = [
      new Uint8Array([0x0a, 0x01, 0x41]),
      new Uint8Array([0xef, 0xbb, 0xbf]),
      new Uint8Array([0xff, 0xfe, 0x00]),
    ];
    const originalFetch = globalThis.fetch;
    try {
      for (const sample of samples) {
        const decoded = decodeKvValueBytes(sample.buffer.slice(0));
        const payload = resolveKvEditPayloadValue(
          decoded,
          decoded.text ?? "",
          null,
          { preserveBinaryOnMetadataOnly: true },
        );
        expect(payload).toBeInstanceOf(File);
        const file = payload as File;
        expect(file.name).toBe("value.bin");
        expect(file.type).toBe("application/octet-stream");

        let capturedBytes: Uint8Array | null = null;
        let capturedFormValue: Uint8Array | null = null;
        globalThis.fetch = (async (
          input: RequestInfo | URL,
          init?: RequestInit,
        ) => {
          const req = new Request(input, init);
          const contentType = req.headers.get("content-type") ?? "";
          if (contentType.includes("multipart/form-data")) {
            const rawReq = req.clone();
            capturedBytes = new Uint8Array(await rawReq.arrayBuffer());
            const form = await req.formData();
            const entry = form.get("value");
            expect(entry).toBeInstanceOf(File);
            capturedFormValue = new Uint8Array(
              await (entry as File).arrayBuffer(),
            );
          }
          return new Response(
            JSON.stringify({
              success: true,
              errors: [],
              messages: [],
              result: {},
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          );
        }) as unknown as typeof fetch;

        const client = createManagementClient("tok");
        await client.kv.namespaces.values.update("k", {
          account_id: "inst-1",
          namespace_id: "ns-1",
          value: file,
          metadata: { tag: "keep-bytes" },
          expiration_ttl: 120,
        });

        expect(capturedFormValue).toEqual(sample);
        expect(capturedBytes).not.toBeNull();
        // Verify raw wire multipart body contains the exact byte sequence verbatim.
        const raw = capturedBytes!;
        let found = false;
        for (let i = 0; i <= raw.length - sample.length; i += 1) {
          let match = true;
          for (let j = 0; j < sample.length; j += 1) {
            if (raw[i + j] !== sample[j]) {
              match = false;
              break;
            }
          }
          if (match) {
            found = true;
            break;
          }
        }
        expect(found).toBe(true);
      }
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  test("stale 401 mutation after instance switch triggers zero auth clears or redirects", async () => {
    const originalFetch = globalThis.fetch;
    let unauthorizedCalls = 0;
    let activeGeneration = getInstanceGeneration();
    const unregister = registerUnauthorizedHandler(() => {
      unauthorizedCalls += 1;
    });
    const queryClient = createDashboardQueryClient();
    const client = createManagementClient("tok", {
      getGeneration: () => activeGeneration,
      onUnauthorized: (gen) => {
        if (gen !== undefined && gen === activeGeneration) {
          notifyUnauthorized(getInstanceGeneration());
        }
      },
    });
    globalThis.fetch = (async () => {
      // Simulate switching instance while the request is in flight.
      activeGeneration += 1;
      return new Response(JSON.stringify({ success: false }), {
        status: 401,
        headers: { "content-type": "application/json" },
      });
    }) as unknown as typeof fetch;

    try {
      await expect(
        queryClient
          .getMutationCache()
          .build(queryClient, {
            mutationFn: () =>
              client.workers.scripts.list({ account_id: "inst-1" }),
          })
          .execute(undefined),
      ).rejects.toMatchObject({ status: 401 });
      expect(unauthorizedCalls).toBe(0);

      // Direct stale generation call is also suppressed by notifyUnauthorized.
      notifyUnauthorized(getInstanceGeneration() - 1);
      expect(unauthorizedCalls).toBe(0);

      // Raw deploy and templates fetch helpers fire centralized 401 handler for current generation.
      await expect(
        requestDeployPlan("tok", "inst-1", {
          template_id: "kv-counter",
          build_mode: "auto",
        }),
      ).rejects.toMatchObject({ status: 401 });
      await expect(fetchTemplateCatalog("tok", "inst-1")).rejects.toMatchObject(
        { status: 401 },
      );
      expect(unauthorizedCalls).toBe(2);
    } finally {
      unregister();
      queryClient.clear();
      globalThis.fetch = originalFetch;
    }
  });

  test("deploy execute payloads keep template_id and source_url mutually exclusive for initial and retry", () => {
    const templatePlan = {
      template_id: "kv-counter",
      source_url: "https://github.com/org/templates",
      git_ref: "abc123",
      subdir: "templates/kv-counter",
      commit_oid: "0123456789abcdef0123456789abcdef01234567",
      script_name: "my-counter",
      build_mode: "direct_upload" as const,
      d1_migrations: [],
      secret_names: ["API_KEY"],
    };
    const templateInitial = buildDeployExecuteBody({
      plan: templatePlan,
      acknowledgeD1: true,
      secretValues: { API_KEY: "s3cr3t" },
    });
    expect(templateInitial.template_id).toBe("kv-counter");
    expect(templateInitial.commit_oid).toBe(templatePlan.commit_oid);
    expect("source_url" in templateInitial).toBe(false);
    expect("git_ref" in templateInitial).toBe(false);
    expect("subdir" in templateInitial).toBe(false);
    expect(templateInitial.operation_id).toBeUndefined();

    const templateRetry = buildDeployExecuteBody({
      plan: templatePlan,
      acknowledgeD1: true,
      secretValues: {},
      retryOperationId: "op-1",
    });
    expect(templateRetry.template_id).toBe("kv-counter");
    expect(templateRetry.operation_id).toBe("op-1");
    expect("source_url" in templateRetry).toBe(false);

    const repoPlan = {
      ...templatePlan,
      template_id: null,
      source_url: "https://github.com/org/app",
      git_ref: "main",
      subdir: "apps/worker",
    };
    const repoInitial = buildDeployExecuteBody({
      plan: repoPlan,
      acknowledgeD1: true,
      secretValues: {},
    });
    expect(repoInitial.source_url).toBe("https://github.com/org/app");
    expect(repoInitial.git_ref).toBe("main");
    expect(repoInitial.subdir).toBe("apps/worker");
    expect("template_id" in repoInitial).toBe(false);

    const repoRetry = buildDeployExecuteBody({
      plan: repoPlan,
      acknowledgeD1: true,
      secretValues: {},
      retryOperationId: "op-2",
    });
    expect(repoRetry.source_url).toBe("https://github.com/org/app");
    expect(repoRetry.operation_id).toBe("op-2");
    expect("template_id" in repoRetry).toBe(false);
  });
});
