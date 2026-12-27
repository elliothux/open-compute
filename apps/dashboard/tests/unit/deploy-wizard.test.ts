import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
  capturePostLoginPathFromWindow,
  clearPostLoginPath,
  consumePostLoginPath,
  createAuthHeaders,
  parseSafePostLoginPath,
  POST_LOGIN_PATH_KEY,
  readPostLoginPath,
} from "../../src/lib/operator-auth";
import {
  buildFallbackCliCommand,
  cancelBuildJob,
  evaluateDeployReadiness,
  executeDeploy,
  getBuildJob,
  getBuildLogs,
  getDeployOperation,
  isDeployStateActive,
  listDeployOperations,
  quotePosixArg,
  requestDeployPlan,
  sanitizeDeploySearch,
  type DeployPlan,
} from "../../src/routes/deploy";
import {
  fetchTemplateCatalog,
  filterTemplates,
  syncTemplateCatalog,
  type TemplateEntryView,
} from "../../src/routes/templates";

class MemoryStorage implements Storage {
  private map = new Map<string, string>();
  get length() {
    return this.map.size;
  }
  clear() {
    this.map.clear();
  }
  getItem(key: string) {
    return this.map.get(key) ?? null;
  }
  key(index: number) {
    return [...this.map.keys()][index] ?? null;
  }
  removeItem(key: string) {
    this.map.delete(key);
  }
  setItem(key: string, value: string) {
    this.map.set(key, value);
  }
}

const originalFetch = globalThis.fetch;
const originalSessionStorage = globalThis.sessionStorage;
const originalWindow = globalThis.window;

function samplePlan(overrides: Partial<DeployPlan> = {}): DeployPlan {
  return {
    schema_version: 1,
    instance_id: "inst-1",
    source_url: "https://github.com/open-compute/example-worker",
    git_ref: "main",
    commit_oid: "0123456789abcdef0123456789abcdef01234567",
    subdir: "",
    template_id: null,
    script_name: "example-worker",
    language: "javascript",
    build_mode: "direct_upload",
    broker_available: false,
    can_execute_on_server: true,
    cli_command: "ocd deploy https://github.com/open-compute/example-worker",
    bindings: [
      {
        name: "COUNTER",
        kind: "kv",
        resource_name: "counter-kv",
        action: "create",
        existing_id: null,
        resolved: true,
      },
    ],
    secret_names: ["API_KEY"],
    unresolved_fields: [],
    d1_migrations: [],
    required_capabilities: ["workers", "kv"],
    capability_blockers: [],
    warnings: [],
    ...overrides,
  };
}

describe("post-login local-path restore (P29.4)", () => {
  let storage: MemoryStorage;

  beforeEach(() => {
    storage = new MemoryStorage();
    Object.defineProperty(globalThis, "sessionStorage", {
      value: storage,
      configurable: true,
    });
  });

  afterEach(() => {
    Object.defineProperty(globalThis, "sessionStorage", {
      value: originalSessionStorage,
      configurable: true,
    });
    Object.defineProperty(globalThis, "window", {
      value: originalWindow,
      configurable: true,
    });
  });

  test("preserves /operator/deploy query params while stripping secret or unknown keys", () => {
    const parsed = parseSafePostLoginPath(
      "/operator/deploy",
      "?repo=https%3A%2F%2Fgithub.com%2Forg%2Fapp&ref=main&subdir=worker&template=kv-counter&token=secret-leak&code=abc&redirect=https%3A%2F%2Fevil.test",
    );
    expect(parsed).toEqual({
      to: "/deploy",
      search: {
        repo: "https://github.com/org/app",
        ref: "main",
        subdir: "worker",
        template: "kv-counter",
      },
    });
  });

  test("rejects open redirects, traversal, and non-wizard routes", () => {
    expect(parseSafePostLoginPath("//evil.test/deploy", "?repo=x")).toBeNull();
    expect(
      parseSafePostLoginPath("https://evil.test/operator/deploy", ""),
    ).toBeNull();
    expect(parseSafePostLoginPath("/operator/../deploy", "")).toBeNull();
    expect(parseSafePostLoginPath("/operator/workers", "")).toBeNull();
    expect(parseSafePostLoginPath("/operator/login", "")).toBeNull();
    expect(parseSafePostLoginPath("/operator/deploy\u0000", "")).toBeNull();
  });

  test("captures from window and consumes once from sessionStorage", () => {
    Object.defineProperty(globalThis, "window", {
      value: {
        location: {
          pathname: "/operator/deploy",
          search: "?template=d1-notes&name=notes-app",
        },
      },
      configurable: true,
    });

    const captured = capturePostLoginPathFromWindow();
    expect(captured).toEqual({
      to: "/deploy",
      search: { template: "d1-notes", name: "notes-app" },
    });
    expect(readPostLoginPath()).toEqual(captured);
    expect(consumePostLoginPath()).toEqual(captured);
    expect(readPostLoginPath()).toBeNull();
  });

  test("drops corrupted or tampered sessionStorage redirect entries", () => {
    storage.setItem(POST_LOGIN_PATH_KEY, "{invalid-json");
    expect(readPostLoginPath()).toBeNull();
    expect(storage.getItem(POST_LOGIN_PATH_KEY)).toBeNull();

    storage.setItem(
      POST_LOGIN_PATH_KEY,
      JSON.stringify({ to: "//evil.test", search: { token: "nope" } }),
    );
    expect(readPostLoginPath()).toBeNull();
    expect(storage.getItem(POST_LOGIN_PATH_KEY)).toBeNull();

    storage.setItem(
      POST_LOGIN_PATH_KEY,
      JSON.stringify({ to: "/templates", search: { category: "kv" } }),
    );
    clearPostLoginPath();
    expect(storage.getItem(POST_LOGIN_PATH_KEY)).toBeNull();
  });
});

describe("deploy wizard helpers & readiness (P29.4)", () => {
  test("sanitizes deploy search params and strips tokens/control characters", () => {
    expect(
      sanitizeDeploySearch({
        repo: " https://github.com/org/repo ",
        ref: "main",
        subdir: "apps/api",
        template: "kv-counter",
        name: "my-api",
        operation: "op-123",
        build: "bld-456",
        token: "must-be-dropped",
        secret: "must-be-dropped",
      }),
    ).toEqual({
      repo: "https://github.com/org/repo",
      ref: "main",
      subdir: "apps/api",
      template: "kv-counter",
      name: "my-api",
      operation: "op-123",
      build: "bld-456",
    });

    expect(
      sanitizeDeploySearch({
        repo: "https://example.com\nrm -rf /",
        ref: "   ",
      }),
    ).toEqual({});
  });

  test("quotes CLI fallback arguments safely against shell injection", () => {
    expect(quotePosixArg("main")).toBe("main");
    expect(quotePosixArg("a b; $(rm -rf /)")).toBe("'a b; $(rm -rf /)'");
    expect(quotePosixArg("it's")).toBe("'it'\\''s'");

    expect(
      buildFallbackCliCommand({
        sourceUrl: "https://github.com/org/repo",
        gitRef: "feat/$(whoami)",
        subdir: "apps/my worker",
        scriptName: "demo",
      }),
    ).toBe(
      "ocd deploy https://github.com/org/repo --ref 'feat/$(whoami)' --subdir 'apps/my worker' --name demo",
    );

    expect(
      buildFallbackCliCommand({
        templateId: "kv-counter",
        scriptName: "counter",
      }),
    ).toBe("ocd templates deploy kv-counter --name counter");
  });

  test("evaluates readiness for capability blockers, missing Broker, and D1 migration acknowledgment", () => {
    expect(evaluateDeployReadiness(samplePlan(), false)).toEqual({
      ready: true,
      reason: null,
    });

    const blocked = evaluateDeployReadiness(
      samplePlan({
        capability_blockers: [
          {
            code: "CAP_MISSING",
            capability: "r2",
            message: "R2 is not enabled on this instance.",
            remediation: "Enable R2 in compute.toml.",
          },
        ],
      }),
      true,
    );
    expect(blocked.ready).toBe(false);
    expect(blocked.reason).toContain("R2");

    const noBroker = evaluateDeployReadiness(
      samplePlan({
        build_mode: "local_build",
        broker_available: false,
        can_execute_on_server: false,
      }),
      true,
    );
    expect(noBroker.ready).toBe(false);
    expect(noBroker.reason).toContain("Container Broker");

    const d1Plan = samplePlan({
      d1_migrations: [
        {
          database_name: "app-db",
          binding_name: "DB",
          migration_files: ["0001_init.sql"],
          has_existing_data: true,
          restore_point_warning: "Take a D1 backup before migrating.",
        },
      ],
    });
    expect(evaluateDeployReadiness(d1Plan, false).ready).toBe(false);
    expect(evaluateDeployReadiness(d1Plan, true).ready).toBe(true);
  });

  test("identifies active vs terminal deploy/build states", () => {
    expect(isDeployStateActive("queued")).toBe(true);
    expect(isDeployStateActive("initializing")).toBe(true);
    expect(isDeployStateActive("building")).toBe(true);
    expect(isDeployStateActive("publishing")).toBe(true);
    expect(isDeployStateActive("succeeded")).toBe(false);
    expect(isDeployStateActive("failed")).toBe(false);
    expect(isDeployStateActive("canceled")).toBe(false);
  });
});

describe("deploy & template API clients + catalog filtering (P29.4 & P29.5)", () => {
  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  test("calls locked P29 deploy and build endpoints with same-origin auth headers", async () => {
    const calls: Array<{ url: string; method: string; auth: string }> = [];
    globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
      const headers = new Headers(init?.headers);
      const url = String(input);
      calls.push({
        url,
        method: init?.method ?? "GET",
        auth: headers.get("authorization") ?? "",
      });
      if (url.endsWith("/deploy/plan")) {
        return new Response(
          JSON.stringify({ success: true, result: samplePlan() }),
          { status: 200 },
        );
      }
      if (url.endsWith("/deploy/execute")) {
        return new Response(
          JSON.stringify({
            success: true,
            result: {
              operation_id: "op-1",
              state: "succeeded",
              script_name: "example-worker",
              worker_id: "example-worker",
              version_id: "ver-1",
              deployment_id: "dep-1",
              commit_oid: "0123456789abcdef0123456789abcdef01234567",
              subdir: "",
              build_mode: "direct_upload",
              build_uuid: null,
              url: "http://example-worker.127.0.0.1.nip.io:8787",
              artifact_remote_url: null,
              created_resources: [],
              warnings: [],
            },
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/deploy/operations")) {
        return new Response(JSON.stringify({ success: true, result: [] }), {
          status: 200,
        });
      }
      if (url.endsWith("/deploy/operations/op-1")) {
        return new Response(
          JSON.stringify({
            success: true,
            result: {
              operation_id: "op-1",
              source_url: "https://github.com/org/repo",
              commit_oid: "abc",
              subdir: "",
              script_name: "example-worker",
              state: "succeeded",
              version_id: "ver-1",
              error_code: null,
              created_resources: [],
              created_at_ms: 1,
              updated_at_ms: 2,
            },
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/builds/jobs/bld-1/logs")) {
        return new Response(
          JSON.stringify({
            success: true,
            result: {
              build_uuid: "bld-1",
              status: "running",
              lines: ["step 1"],
              truncated: false,
            },
          }),
          { status: 200 },
        );
      }
      if (url.endsWith("/builds/jobs/bld-1/cancel")) {
        return new Response(
          JSON.stringify({
            success: true,
            result: { build_uuid: "bld-1", status: "canceled" },
          }),
          { status: 200 },
        );
      }
      return new Response(
        JSON.stringify({
          success: true,
          result: { build_uuid: "bld-1", status: "running" },
        }),
        { status: 200 },
      );
    }) as unknown as typeof fetch;

    const expectedAuth = createAuthHeaders("sess-tok").Authorization ?? "";
    const plan = await requestDeployPlan("sess-tok", "inst-1", {
      source_url: "https://github.com/open-compute/example-worker",
    });
    expect(plan.script_name).toBe("example-worker");

    const exec = await executeDeploy("sess-tok", "inst-1", {
      source_url: plan.source_url,
      commit_oid: plan.commit_oid,
      build_mode: "direct_upload",
    });
    expect(exec.operation_id).toBe("op-1");

    expect(await listDeployOperations("sess-tok", "inst-1")).toEqual([]);
    expect((await getDeployOperation("sess-tok", "inst-1", "op-1")).state).toBe(
      "succeeded",
    );
    expect((await getBuildJob("sess-tok", "inst-1", "bld-1")).status).toBe(
      "running",
    );
    expect((await getBuildLogs("sess-tok", "inst-1", "bld-1")).lines).toEqual([
      "step 1",
    ]);
    expect((await cancelBuildJob("sess-tok", "inst-1", "bld-1")).status).toBe(
      "canceled",
    );

    expect(calls.map((c) => `${c.method} ${c.url}`)).toEqual([
      "POST /client/v4/accounts/inst-1/open-compute/deploy/plan",
      "POST /client/v4/accounts/inst-1/open-compute/deploy/execute",
      "GET /client/v4/accounts/inst-1/open-compute/deploy/operations",
      "GET /client/v4/accounts/inst-1/open-compute/deploy/operations/op-1",
      "GET /client/v4/accounts/inst-1/builds/jobs/bld-1",
      "GET /client/v4/accounts/inst-1/builds/jobs/bld-1/logs",
      "POST /client/v4/accounts/inst-1/builds/jobs/bld-1/cancel",
    ]);
    expect(calls.every((c) => c.auth === expectedAuth)).toBe(true);
  });

  test("fetches and syncs template catalog and surfaces v4 API errors", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(input);
      if (url.endsWith("/templates/sync")) {
        return new Response(
          JSON.stringify({
            success: true,
            result: {
              synced: false,
              source: "embedded",
              catalog_version: 1,
              etag: null,
              fallback_reason: "Offline mode",
            },
          }),
          { status: 200 },
        );
      }
      if (url.includes("bad-inst")) {
        return new Response(
          JSON.stringify({
            success: false,
            errors: [{ code: 1000, message: "Instance not found" }],
          }),
          { status: 404 },
        );
      }
      return new Response(
        JSON.stringify({
          success: true,
          result: {
            catalog_version: 1,
            generated_at: "2026-12-26T00:00:00Z",
            source: "embedded",
            signature_verified: true,
            templates: [],
          },
        }),
        { status: 200 },
      );
    }) as unknown as typeof fetch;

    const catalog = await fetchTemplateCatalog("tok", "inst-1");
    expect(catalog.signature_verified).toBe(true);
    expect(catalog.source).toBe("embedded");

    const sync = await syncTemplateCatalog("tok", "inst-1");
    expect(sync.fallback_reason).toBe("Offline mode");

    await expect(fetchTemplateCatalog("tok", "bad-inst")).rejects.toThrow(
      "Instance not found",
    );
  });

  test("filters templates by category, bilingual search, and compatibility", () => {
    const templates: TemplateEntryView[] = [
      {
        id: "kv-counter",
        name: "KV Counter",
        summary_en: "Stateful counter backed by Workers KV.",
        summary_zh: "基于 Workers KV 的计数器。",
        category: "kv",
        license: "MIT",
        source_url: "https://github.com/open-compute/templates",
        commit_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        subdir: "kv-counter",
        min_ocd_version: "0.1.0",
        language: "javascript",
        build_mode: "direct_upload",
        required_capabilities: ["kv"],
        bindings: [{ name: "COUNTER", kind: "kv" }],
        variables: [],
        has_d1_migrations: false,
        compatible: true,
        missing_capabilities: [],
      },
      {
        id: "d1-notes",
        name: "D1 Notes",
        summary_en: "SQLite notes app with D1 migrations.",
        summary_zh: "包含 D1 迁移的笔记应用。",
        category: "d1",
        license: "MIT",
        source_url: "https://github.com/open-compute/templates",
        commit_oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        subdir: "d1-notes",
        min_ocd_version: "0.1.0",
        language: "javascript",
        build_mode: "direct_upload",
        required_capabilities: ["d1"],
        bindings: [{ name: "DB", kind: "d1" }],
        variables: [],
        has_d1_migrations: true,
        compatible: false,
        missing_capabilities: ["d1"],
      },
    ];

    expect(
      filterTemplates(templates, {
        category: "all",
        query: "",
        compatibleOnly: true,
      }).map((t) => t.id),
    ).toEqual(["kv-counter"]);

    expect(
      filterTemplates(templates, {
        category: "d1",
        query: "迁移",
        compatibleOnly: false,
      }).map((t) => t.id),
    ).toEqual(["d1-notes"]);
  });
});
