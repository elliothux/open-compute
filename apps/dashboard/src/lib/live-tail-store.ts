import { useSyncExternalStore } from "react";
import { normalizeRfc3339 } from "./format";
import type { ManagementClient } from "./management-client";

export const MAX_LIVE_TAIL_ROWS = 100;
const HEARTBEAT_INTERVAL_MS = 15_000;
const MAX_RECONNECT_ATTEMPTS = 3;

export interface LiveLogRow {
  id: string;
  timestamp: string;
  level: string;
  source: string;
}

export type LiveTailStatus =
  "idle" | "connecting" | "live" | "reconnecting" | "disconnected" | "error";

export interface LiveTailState {
  instanceId: string | null;
  workerId: string | null;
  enabled: boolean;
  status: LiveTailStatus;
  error: string | null;
  reconnectAttempts: number;
  rows: readonly LiveLogRow[];
}

function createInitialState(
  instanceId: string | null = null,
  workerId: string | null = null,
): LiveTailState {
  return {
    instanceId,
    workerId,
    enabled: false,
    status: "idle",
    error: null,
    reconnectAttempts: 0,
    rows: [],
  };
}

let state: LiveTailState = createInitialState();
const listeners = new Set<() => void>();

const VALID_CLOSE_CODE = (code: number) =>
  code === 1000 || (code >= 3000 && code <= 4999);
const LIVE_TAIL_ERROR_CLOSE_CODE = 4000;

let activeAbort: AbortController | null = null;
let activeSocket: WebSocket | null = null;
let activeSocketCleanup: (() => void) | null = null;
let activeHeartbeat: ReturnType<typeof setInterval> | null = null;
let activeReconnectTimer: ReturnType<typeof setTimeout> | null = null;
let activeSessionId = 0;

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
}

function setState(next: LiveTailState): void {
  state = next;
  emit();
}

function teardownTransport(code = 1000, reason = "Live Tail stopped"): void {
  activeAbort?.abort();
  activeAbort = null;
  if (activeHeartbeat !== null) {
    clearInterval(activeHeartbeat);
    activeHeartbeat = null;
  }
  if (activeReconnectTimer !== null) {
    clearTimeout(activeReconnectTimer);
    activeReconnectTimer = null;
  }
  if (activeSocketCleanup !== null) {
    const cleanup = activeSocketCleanup;
    activeSocketCleanup = null;
    cleanup();
  }
  if (activeSocket !== null) {
    const socket = activeSocket;
    activeSocket = null;
    const safeCode = VALID_CLOSE_CODE(code) ? code : LIVE_TAIL_ERROR_CLOSE_CODE;
    try {
      socket.close(safeCode, reason.slice(0, 120));
    } catch {
      // Ignore already-closed socket errors.
    }
  }
}

function asRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

export function parseLiveTailEvent(raw: unknown): LiveLogRow | undefined {
  if (!asRecord(raw) || typeof raw.timestamp !== "number") return undefined;
  const metadata = asRecord(raw.$metadata) ? raw.$metadata : {};
  return {
    id: typeof metadata.id === "string" ? metadata.id : crypto.randomUUID(),
    timestamp: normalizeRfc3339(raw.timestamp) ?? "—",
    level:
      typeof metadata.level === "string"
        ? metadata.level
        : typeof metadata.type === "string"
          ? metadata.type
          : "event",
    source:
      typeof raw.source === "string"
        ? raw.source
        : (JSON.stringify(raw.source) ?? "null"),
  };
}

export const liveTailStore = {
  getSnapshot(): LiveTailState {
    return state;
  },

  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },

  selectTarget(instanceId: string | null, workerId: string | null): void {
    if (state.instanceId === instanceId && state.workerId === workerId) return;
    activeSessionId += 1;
    teardownTransport(1000, "Worker or instance switched");
    setState(createInitialState(instanceId, workerId));
  },

  prependRow(row: LiveLogRow): void {
    setState({
      ...state,
      rows: [row, ...state.rows].slice(0, MAX_LIVE_TAIL_ROWS),
    });
  },

  clearRows(): void {
    setState({ ...state, rows: [] });
  },

  setStatus(status: LiveTailStatus): void {
    setState({ ...state, status });
  },

  fail(error: string, status: "error" | "disconnected" = "error"): void {
    setState({
      ...state,
      enabled: false,
      status,
      error,
    });
  },

  stop(): void {
    activeSessionId += 1;
    teardownTransport(1000, "Live Tail stopped");
    setState({
      ...state,
      enabled: false,
      status: "idle",
      reconnectAttempts: 0,
    });
  },

  reset(): void {
    activeSessionId += 1;
    teardownTransport(1000, "Live Tail reset");
    setState(createInitialState());
  },
};

export function selectLiveTailWorker(
  instanceId: string | null,
  workerId: string | null,
): void {
  liveTailStore.selectTarget(instanceId, workerId);
}

export function stopLiveTail(): void {
  liveTailStore.stop();
}

export function clearLiveTailRows(): void {
  liveTailStore.clearRows();
}

export function startLiveTail(
  client: ManagementClient,
  instanceId: string,
  workerId: string,
): void {
  activeSessionId += 1;
  const sessionId = activeSessionId;
  teardownTransport(1000, "Live Tail restarting");

  setState({
    instanceId,
    workerId,
    enabled: true,
    status: "connecting",
    error: null,
    reconnectAttempts: 0,
    rows: [],
  });

  const connect = (attempt: number) => {
    if (sessionId !== activeSessionId) return;
    teardownTransport(1000, "Reconnecting");
    const abort = new AbortController();
    activeAbort = abort;

    setState({
      ...state,
      enabled: true,
      status: attempt === 0 ? "connecting" : "reconnecting",
      reconnectAttempts: attempt,
    });

    const handleDisconnect = (message: string, canRetry: boolean) => {
      if (sessionId !== activeSessionId) return;
      teardownTransport(LIVE_TAIL_ERROR_CLOSE_CODE, message);
      if (canRetry && attempt < MAX_RECONNECT_ATTEMPTS) {
        const nextAttempt = attempt + 1;
        setState({
          ...state,
          status: "reconnecting",
          reconnectAttempts: nextAttempt,
          error: `${message} Reconnecting (${nextAttempt}/${MAX_RECONNECT_ATTEMPTS})…`,
        });
        activeReconnectTimer = setTimeout(() => {
          connect(nextAttempt);
        }, nextAttempt * 1_500);
        return;
      }
      liveTailStore.fail(message, canRetry ? "disconnected" : "error");
    };

    const beat = () => {
      const beatAbort = abort;
      return client.workers.observability.telemetry
        .liveTailHeartbeat(
          { account_id: instanceId, scriptId: workerId },
          { signal: beatAbort.signal },
        )
        .catch(() => {
          if (
            sessionId === activeSessionId &&
            activeAbort === beatAbort &&
            !beatAbort.signal.aborted &&
            state.enabled
          ) {
            handleDisconnect("Live Tail heartbeat failed.", true);
          }
        });
    };

    client.workers.observability.telemetry
      .liveTail(
        {
          account_id: instanceId,
          scriptId: workerId,
          filterCombination: "and",
          filters: [
            {
              key: "$workers.preview.slug",
              operation: "is_null",
              type: "string",
            },
          ],
        },
        { signal: abort.signal },
      )
      .then((prepared) => {
        if (sessionId !== activeSessionId || abort.signal.aborted) return;
        const socket = new WebSocket(prepared.wsUrl);
        let detached = false;
        activeSocket = socket;

        const isActiveSocket = () =>
          !detached && sessionId === activeSessionId && activeSocket === socket;

        const onOpen = () => {
          if (!isActiveSocket()) return;
          setState({
            ...state,
            status: "live",
            error: null,
            reconnectAttempts: 0,
          });
          void beat();
          activeHeartbeat = setInterval(() => {
            void beat();
          }, HEARTBEAT_INTERVAL_MS);
        };

        const onMessage = (event: MessageEvent) => {
          if (!isActiveSocket()) return;
          try {
            const row = parseLiveTailEvent(JSON.parse(String(event.data)));
            if (row) liveTailStore.prependRow(row);
          } catch {
            handleDisconnect("Live Tail returned an invalid event.", false);
          }
        };

        const onError = () => {
          if (!isActiveSocket()) return;
          handleDisconnect("Live Tail connection failed.", true);
        };

        const onClose = () => {
          if (!isActiveSocket()) return;
          handleDisconnect("Live Tail connection closed.", true);
        };

        socket.addEventListener("open", onOpen);
        socket.addEventListener("message", onMessage);
        socket.addEventListener("error", onError);
        socket.addEventListener("close", onClose);
        activeSocketCleanup = () => {
          detached = true;
          socket.removeEventListener("open", onOpen);
          socket.removeEventListener("message", onMessage);
          socket.removeEventListener("error", onError);
          socket.removeEventListener("close", onClose);
        };
      })
      .catch(() => {
        if (sessionId !== activeSessionId || abort.signal.aborted) return;
        handleDisconnect("Unable to start Live Tail.", false);
      });
  };

  connect(0);
}

export function useLiveTail(): LiveTailState {
  return useSyncExternalStore(
    liveTailStore.subscribe,
    liveTailStore.getSnapshot,
    liveTailStore.getSnapshot,
  );
}
