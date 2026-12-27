import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import type { ManagementClient } from "../../src/lib/management-client";
import {
  AUTH_SESSION_KEY,
  clearAuthSession,
  controlDaemonInstance,
  createAuthHeaders,
  exchangeLoginCode,
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  listAllAccounts,
  listDaemonInstances,
  mintSessionFromAdmin,
  readAuthSession,
  revokeSession,
  takeLoginCodeFromHash,
  writeAuthSession,
} from "../../src/lib/operator-auth";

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

describe("operator-auth", () => {
  let storage: MemoryStorage;

  beforeEach(() => {
    storage = new MemoryStorage();
    Object.defineProperty(globalThis, "sessionStorage", {
      value: storage,
      configurable: true,
    });
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    Object.defineProperty(globalThis, "sessionStorage", {
      value: originalSessionStorage,
      configurable: true,
    });
    Object.defineProperty(globalThis, "window", {
      value: originalWindow,
      configurable: true,
    });
  });

  test("persists and clears short-lived session in sessionStorage only", () => {
    expect(readAuthSession()).toBeNull();
    writeAuthSession("sess-123", "inst-abc");
    expect(readAuthSession()).toEqual({
      token: "sess-123",
      instanceId: "inst-abc",
    });
    clearAuthSession();
    expect(readAuthSession()).toBeNull();
  });

  test("drops malformed sessionStorage entries safely", () => {
    storage.setItem(AUTH_SESSION_KEY, "{not-valid-json");
    expect(readAuthSession()).toBeNull();
    expect(storage.getItem(AUTH_SESSION_KEY)).toBeNull();

    storage.setItem(AUTH_SESSION_KEY, JSON.stringify({ token: "" }));
    expect(readAuthSession()).toBeNull();
    expect(storage.getItem(AUTH_SESSION_KEY)).toBeNull();
  });

  test("extracts #login=<code> and scrubs the URL hash via history.replaceState", () => {
    let replacedUrl: string | null = null;
    Object.defineProperty(globalThis, "window", {
      value: {
        location: {
          origin: "http://127.0.0.1:8787",
          pathname: "/operator/",
          search: "?foo=bar",
          hash: "#login=one-time-code%2042",
        },
        history: {
          replaceState: (_state: unknown, _title: string, url: string) => {
            replacedUrl = url;
          },
        },
      },
      configurable: true,
    });

    expect(takeLoginCodeFromHash()).toBe("one-time-code 42");
    expect(replacedUrl as string | null).toBe("/operator/?foo=bar");
  });

  test("exchangeLoginCode posts same-origin JSON and validates response", async () => {
    let seenMethod = "";
    let seenCredentials = "";
    let seenBody = "";
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
      seenMethod = init?.method ?? "";
      seenCredentials = String(init?.credentials ?? "");
      seenBody = String(init?.body ?? "");
      return new Response(
        JSON.stringify({ session_token: "tok-1", expires_at_ms: 9_999 }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }) as unknown as typeof fetch;

    const session = await exchangeLoginCode("code-xyz");
    expect(session).toEqual({ session_token: "tok-1", expires_at_ms: 9_999 });
    expect(seenMethod).toBe("POST");
    expect(seenCredentials).toBe("same-origin");
    expect(seenBody).toBe(JSON.stringify({ code: "code-xyz" }));
  });

  test("mintSessionFromAdmin sends same-origin POST with constructed auth header", async () => {
    let seenAuth = "";
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
      const headers = new Headers(init?.headers);
      seenAuth = headers.get("authorization") ?? "";
      return new Response(
        JSON.stringify({ session_token: "minted", expires_at_ms: 12345 }),
        { status: 200 },
      );
    }) as unknown as typeof fetch;

    const res = await mintSessionFromAdmin("admin-secret");
    expect(res.session_token).toBe("minted");
    expect(seenAuth).toBe(createAuthHeaders("admin-secret").Authorization);
  });

  test("revokeSession sends same-origin DELETE and throws on failure", async () => {
    let seenMethod = "";
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
      seenMethod = init?.method ?? "";
      return new Response(null, { status: 204 });
    }) as unknown as typeof fetch;

    await revokeSession("sess-token");
    expect(seenMethod).toBe("DELETE");

    globalThis.fetch = (async () =>
      new Response(null, { status: 401 })) as unknown as typeof fetch;
    await expect(revokeSession("bad-token")).rejects.toThrow(
      "Session revocation failed.",
    );
  });

  test("listDaemonInstances returns null on 404 and parses daemon instances when available", async () => {
    globalThis.fetch = (async () =>
      new Response(null, { status: 404 })) as unknown as typeof fetch;
    expect(await listDaemonInstances("tok")).toBeNull();

    globalThis.fetch = (async () =>
      new Response(
        JSON.stringify({
          instances: [
            { instance_id: "inst-1", name: "primary", state: "running" },
          ],
        }),
        { status: 200 },
      )) as unknown as typeof fetch;
    expect(await listDaemonInstances("tok")).toEqual([
      { instance_id: "inst-1", name: "primary", state: "running" },
    ]);
  });

  test("controlDaemonInstance posts start/stop action", async () => {
    let seenUrl = "";
    globalThis.fetch = (async (input: unknown) => {
      seenUrl = String(input);
      return new Response(null, { status: 202 });
    }) as unknown as typeof fetch;

    await controlDaemonInstance("tok", "inst-1", "stop");
    expect(seenUrl).toBe("/operator/api/instances/inst-1/stop");
  });

  test("listAllAccounts paginates with per_page 50 across multiple pages", async () => {
    const requestedPages: Array<{ page?: number; per_page?: number }> = [];
    const fakeClient = {
      accounts: {
        list: async (params: { page?: number; per_page?: number }) => {
          requestedPages.push(params);
          if (params.page === 1) {
            return {
              result: Array.from({ length: 50 }, (_, idx) => ({
                id: `acc-${idx + 1}`,
                name: `Account ${idx + 1}`,
              })),
              result_info: { total_pages: 2, total_count: 52 },
            };
          }
          return {
            result: [
              { id: "acc-51", name: "Account 51" },
              { id: "acc-52", name: "Account 52" },
            ],
            result_info: { total_pages: 2, total_count: 52 },
          };
        },
      },
    } as unknown as ManagementClient;

    const all = await listAllAccounts(fakeClient);
    expect(all).toHaveLength(52);
    expect(requestedPages).toEqual([
      { page: 1, per_page: 50 },
      { page: 2, per_page: 50 },
    ]);
  });

  test("instance generation helper tracks current generation", () => {
    const gen = getInstanceGeneration();
    expect(isCurrentInstanceGeneration(gen)).toBe(true);
    expect(isCurrentInstanceGeneration(gen + 1)).toBe(false);
  });
});
