import { afterEach, describe, expect, test } from "bun:test";
import {
  clearLiveTailRows,
  liveTailStore,
  MAX_LIVE_TAIL_ROWS,
  parseLiveTailEvent,
  selectLiveTailWorker,
  startLiveTail,
  stopLiveTail,
} from "../../src/lib/live-tail-store";
import type { ManagementClient } from "../../src/lib/management-client";

const originalWebSocket = globalThis.WebSocket;

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  readonly url: string;
  closedWith: { code?: number; reason?: string } | null = null;
  private handlers = new Map<string, ((event: unknown) => void)[]>();

  constructor(url: string) {
    this.url = url;
    FakeWebSocket.instances.push(this);
  }

  addEventListener(type: string, handler: (event: unknown) => void) {
    const list = this.handlers.get(type) ?? [];
    list.push(handler);
    this.handlers.set(type, list);
  }

  removeEventListener(type: string, handler: (event: unknown) => void) {
    const list = this.handlers.get(type) ?? [];
    this.handlers.set(
      type,
      list.filter((item) => item !== handler),
    );
  }

  emit(type: string, event: unknown = {}) {
    for (const handler of [...(this.handlers.get(type) ?? [])]) {
      handler(event);
    }
  }

  close(code?: number, reason?: string) {
    if (code !== undefined && code !== 1000 && (code < 3000 || code > 4999)) {
      throw new RangeError(`Invalid WebSocket close code: ${code}`);
    }
    this.closedWith = {
      ...(code !== undefined ? { code } : {}),
      ...(reason !== undefined ? { reason } : {}),
    };
  }
}

describe("live-tail-store", () => {
  afterEach(() => {
    liveTailStore.reset();
    FakeWebSocket.instances = [];
    globalThis.WebSocket = originalWebSocket;
  });

  test("parses valid telemetry events and ignores malformed payloads", () => {
    expect(parseLiveTailEvent(null)).toBeUndefined();
    expect(parseLiveTailEvent({ source: "no-timestamp" })).toBeUndefined();

    const parsed = parseLiveTailEvent({
      timestamp: 1_700_000_000_000,
      $metadata: { id: "evt-1", level: "warn" },
      source: { message: "hello" },
    });
    expect(parsed).toEqual({
      id: "evt-1",
      timestamp: "2023-11-14T22:13:20.000Z",
      level: "warn",
      source: '{"message":"hello"}',
    });
  });

  test("caps retained live log rows at 100 and keeps newest first", () => {
    selectLiveTailWorker("inst-1", "worker-a");
    for (let i = 0; i < MAX_LIVE_TAIL_ROWS + 25; i += 1) {
      liveTailStore.prependRow({
        id: `row-${i}`,
        timestamp: "2026-01-01T00:00:00.000Z",
        level: "info",
        source: `msg-${i}`,
      });
    }
    const snap = liveTailStore.getSnapshot();
    expect(snap.rows).toHaveLength(MAX_LIVE_TAIL_ROWS);
    expect(snap.rows[0]?.id).toBe(`row-${MAX_LIVE_TAIL_ROWS + 24}`);

    clearLiveTailRows();
    expect(liveTailStore.getSnapshot().rows).toHaveLength(0);
  });

  test("streams live events, runs heartbeat, and tears down cleanly on worker/instance switch", async () => {
    let heartbeats = 0;
    globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket;

    const fakeClient = {
      workers: {
        observability: {
          telemetry: {
            liveTail: async () => ({ wsUrl: "ws://127.0.0.1/tail" }),
            liveTailHeartbeat: async () => {
              heartbeats += 1;
            },
          },
        },
      },
    } as unknown as ManagementClient;

    startLiveTail(fakeClient, "inst-1", "worker-a");
    await Promise.resolve();
    await Promise.resolve();

    expect(FakeWebSocket.instances).toHaveLength(1);
    const socket = FakeWebSocket.instances[0]!;
    socket.emit("open");
    expect(liveTailStore.getSnapshot().status).toBe("live");
    expect(heartbeats).toBe(1);

    socket.emit("message", {
      data: JSON.stringify({
        timestamp: 1_700_000_000_000,
        $metadata: { id: "e1", level: "info" },
        source: "request ok",
      }),
    });
    expect(liveTailStore.getSnapshot().rows).toHaveLength(1);
    expect(liveTailStore.getSnapshot().rows[0]?.source).toBe("request ok");

    // Switching instance stops and resets Live Tail
    selectLiveTailWorker("inst-2", "worker-a");
    expect(socket.closedWith?.code).toBe(1000);
    expect(liveTailStore.getSnapshot().enabled).toBe(false);
    expect(liveTailStore.getSnapshot().rows).toHaveLength(0);
    expect(liveTailStore.getSnapshot().instanceId).toBe("inst-2");
  });

  test("enters reconnecting state on unexpected close and stops cleanly on manual stop", async () => {
    globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket;

    const fakeClient = {
      workers: {
        observability: {
          telemetry: {
            liveTail: async () => ({ wsUrl: "ws://127.0.0.1/tail" }),
            liveTailHeartbeat: async () => undefined,
          },
        },
      },
    } as unknown as ManagementClient;

    startLiveTail(fakeClient, "inst-1", "worker-b");
    await Promise.resolve();
    await Promise.resolve();

    const socket = FakeWebSocket.instances[0]!;
    socket.emit("open");
    socket.emit("close");

    expect(liveTailStore.getSnapshot().status).toBe("reconnecting");
    expect(liveTailStore.getSnapshot().reconnectAttempts).toBe(1);

    stopLiveTail();
    expect(liveTailStore.getSnapshot().status).toBe("idle");
    expect(liveTailStore.getSnapshot().enabled).toBe(false);
  });

  test("closes socket with browser-valid code 4000 and detaches listeners on heartbeat failure", async () => {
    globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket;

    let failHeartbeat: ((error: Error) => void) | null = null;
    const fakeClient = {
      workers: {
        observability: {
          telemetry: {
            liveTail: async () => ({ wsUrl: "ws://127.0.0.1/tail" }),
            liveTailHeartbeat: () =>
              new Promise<void>((_resolve, reject) => {
                failHeartbeat = reject;
              }),
          },
        },
      },
    } as unknown as ManagementClient;

    startLiveTail(fakeClient, "inst-1", "worker-hb");
    await Promise.resolve();
    await Promise.resolve();

    const socket = FakeWebSocket.instances[0]!;
    socket.emit("open");
    expect(failHeartbeat).not.toBeNull();
    failHeartbeat!(new Error("heartbeat lost"));
    await Promise.resolve();
    await Promise.resolve();

    expect(socket.closedWith?.code).toBe(4000);
    // Late message on the detached failed socket must be ignored.
    const rowsBefore = liveTailStore.getSnapshot().rows.length;
    socket.emit("message", {
      data: JSON.stringify({
        timestamp: 1_700_000_000_000,
        $metadata: { id: "late-1", level: "info" },
        source: "should ignore",
      }),
    });
    expect(liveTailStore.getSnapshot().rows).toHaveLength(rowsBefore);
  });

  test("aborted heartbeat rejecting after terminal error does not restart Live Tail", async () => {
    globalThis.WebSocket = FakeWebSocket as unknown as typeof WebSocket;

    let failHeartbeat: ((error: Error) => void) | null = null;
    let heartbeatSignal: AbortSignal | undefined;
    const fakeClient = {
      workers: {
        observability: {
          telemetry: {
            liveTail: async () => ({ wsUrl: "ws://127.0.0.1/tail" }),
            liveTailHeartbeat: (
              _params: unknown,
              options?: { signal?: AbortSignal },
            ) =>
              new Promise<void>((_resolve, reject) => {
                heartbeatSignal = options?.signal;
                failHeartbeat = reject;
              }),
          },
        },
      },
    } as unknown as ManagementClient;

    startLiveTail(fakeClient, "inst-1", "worker-term");
    await Promise.resolve();
    await Promise.resolve();

    const socket = FakeWebSocket.instances[0]!;
    socket.emit("open");
    // Trigger a non-retryable terminal failure while the heartbeat is still in flight.
    socket.emit("message", { data: "{not-json" });
    expect(heartbeatSignal?.aborted).toBe(true);
    expect(liveTailStore.getSnapshot().enabled).toBe(false);
    expect(liveTailStore.getSnapshot().status).toBe("error");

    failHeartbeat!(new DOMException("aborted", "AbortError"));
    await Promise.resolve();
    await Promise.resolve();

    expect(liveTailStore.getSnapshot().enabled).toBe(false);
    expect(liveTailStore.getSnapshot().status).toBe("error");
    expect(liveTailStore.getSnapshot().reconnectAttempts).toBe(0);
  });
});
