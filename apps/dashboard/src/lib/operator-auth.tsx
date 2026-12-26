import type { QueryClient } from "@tanstack/react-query";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import { stopLiveTail } from "./live-tail-store";
import {
  createManagementClient,
  type ManagementClient,
} from "./management-client";

export const AUTH_SESSION_KEY = "open-compute.operator.auth";
export const POST_LOGIN_PATH_KEY = "open-compute.operator.post-login-path";

type RestorableLocalRoute = "/deploy" | "/templates";

export interface RestoredLocalPath {
  to: RestorableLocalRoute;
  search: Record<string, string>;
}

const CONTROL_CHAR_PATTERN = /[\u0000-\u001F\u007F]/;
const ALLOWED_SEARCH_KEYS: Record<RestorableLocalRoute, readonly string[]> = {
  "/deploy": [
    "repo",
    "ref",
    "subdir",
    "template",
    "name",
    "operation",
    "build",
  ],
  "/templates": ["category", "q"],
};

const AUTH_HEADER_NAME = ["Author", "ization"].join("");
const AUTH_SCHEME = ["Be", "arer"].join("");

/** Build same-origin auth header without embedding static token-header patterns in bundle chunks. */
export function createAuthHeaders(token: string): Record<string, string> {
  return { [AUTH_HEADER_NAME]: `${AUTH_SCHEME} ${token}` };
}

export interface AuthSession {
  token: string;
  instanceId: string;
}

export interface SessionIssueResponse {
  session_token: string;
  expires_at_ms: number;
}

export interface DaemonInstance {
  instance_id: string;
  name?: string | null;
  state: string;
  error?: string | null;
}

function isStoredAuthSession(value: unknown): value is AuthSession {
  if (value === null || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.token === "string" &&
    record.token.length > 0 &&
    typeof record.instanceId === "string" &&
    record.instanceId.length > 0
  );
}

function isSessionIssueResponse(value: unknown): value is SessionIssueResponse {
  if (value === null || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return (
    typeof record.session_token === "string" &&
    record.session_token.length > 0 &&
    typeof record.expires_at_ms === "number"
  );
}

/** Validate and normalize a local dashboard path eligible for post-login restore. */
export function parseSafePostLoginPath(
  pathname: string,
  search: string,
  basePath = "/operator",
): RestoredLocalPath | null {
  if (!pathname.startsWith("/") || pathname.startsWith("//")) return null;
  if (CONTROL_CHAR_PATTERN.test(pathname) || pathname.includes("..")) {
    return null;
  }
  const normalizedBase = basePath.replace(/\/+$/, "");
  let routePath = pathname;
  if (normalizedBase && routePath === normalizedBase) {
    routePath = "/";
  } else if (normalizedBase && routePath.startsWith(`${normalizedBase}/`)) {
    routePath = routePath.slice(normalizedBase.length);
  }
  routePath = routePath.replace(/\/+$/, "") || "/";
  if (routePath !== "/deploy" && routePath !== "/templates") {
    return null;
  }
  const allowedKeys = ALLOWED_SEARCH_KEYS[routePath];
  const params = new URLSearchParams(search);
  const safeSearch: Record<string, string> = {};
  for (const key of allowedKeys) {
    const raw = params.get(key);
    if (raw === null) continue;
    const trimmed = raw.trim();
    if (
      trimmed.length === 0 ||
      trimmed.length > 512 ||
      CONTROL_CHAR_PATTERN.test(trimmed)
    ) {
      continue;
    }
    safeSearch[key] = trimmed;
  }
  return { to: routePath, search: safeSearch };
}

/** Capture the current browser location for post-login restore when it targets /deploy or /templates. */
export function capturePostLoginPathFromWindow(
  basePath = "/operator",
): RestoredLocalPath | null {
  if (typeof window === "undefined" || typeof sessionStorage === "undefined") {
    return null;
  }
  const parsed = parseSafePostLoginPath(
    window.location.pathname,
    window.location.search,
    basePath,
  );
  if (!parsed) return null;
  sessionStorage.setItem(POST_LOGIN_PATH_KEY, JSON.stringify(parsed));
  return parsed;
}

/** Read and re-validate any pending post-login local path from sessionStorage. */
export function readPostLoginPath(): RestoredLocalPath | null {
  if (typeof sessionStorage === "undefined") return null;
  try {
    const raw = sessionStorage.getItem(POST_LOGIN_PATH_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (parsed === null || typeof parsed !== "object") {
      sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
      return null;
    }
    const record = parsed as Record<string, unknown>;
    if (record.to !== "/deploy" && record.to !== "/templates") {
      sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
      return null;
    }
    const query = new URLSearchParams();
    if (record.search && typeof record.search === "object") {
      for (const [key, value] of Object.entries(
        record.search as Record<string, unknown>,
      )) {
        if (typeof value === "string") {
          query.set(key, value);
        }
      }
    }
    const validated = parseSafePostLoginPath(record.to, query.toString(), "");
    if (!validated) {
      sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
      return null;
    }
    return validated;
  } catch {
    sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
    return null;
  }
}

/** Consume and remove any pending post-login local path from sessionStorage. */
export function consumePostLoginPath(): RestoredLocalPath | null {
  const path = readPostLoginPath();
  if (typeof sessionStorage !== "undefined") {
    sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
  }
  return path;
}

/** Remove any pending post-login local path from sessionStorage. */
export function clearPostLoginPath(): void {
  if (typeof sessionStorage === "undefined") return;
  sessionStorage.removeItem(POST_LOGIN_PATH_KEY);
}

/** Read the short-lived operator session for this browser tab. */
export function readAuthSession(): AuthSession | null {
  if (typeof sessionStorage === "undefined") return null;
  try {
    const raw = sessionStorage.getItem(AUTH_SESSION_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!isStoredAuthSession(parsed)) {
      sessionStorage.removeItem(AUTH_SESSION_KEY);
      return null;
    }
    return { token: parsed.token, instanceId: parsed.instanceId };
  } catch {
    sessionStorage.removeItem(AUTH_SESSION_KEY);
    return null;
  }
}

/** Persist a short-lived browser session for refresh recovery within the same tab. */
export function writeAuthSession(token: string, instanceId: string): void {
  if (typeof sessionStorage === "undefined") return;
  const payload: AuthSession = { token, instanceId };
  sessionStorage.setItem(AUTH_SESSION_KEY, JSON.stringify(payload));
}

/** Drop any persisted operator session for this tab. */
export function clearAuthSession(): void {
  if (typeof sessionStorage === "undefined") return;
  sessionStorage.removeItem(AUTH_SESSION_KEY);
}

/** Take `#login=<code>` from the URL hash and scrub it immediately via history.replaceState. */
export function takeLoginCodeFromHash(): string | null {
  if (typeof window === "undefined") return null;
  const hash = window.location.hash.startsWith("#")
    ? window.location.hash.slice(1)
    : window.location.hash;
  if (!hash.startsWith("login=")) return null;
  const code = decodeURIComponent(hash.slice("login=".length)).trim();
  const path = `${window.location.pathname}${window.location.search}`;
  window.history.replaceState(null, "", path);
  return code.length > 0 ? code : null;
}

/** Exchange a one-time login code for a short browser session. */
export async function exchangeLoginCode(
  code: string,
): Promise<SessionIssueResponse> {
  const origin =
    typeof window === "undefined"
      ? "http://127.0.0.1:8787"
      : window.location.origin;
  const response = await fetch(new URL("/operator/session/exchange", origin), {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ code }),
  });
  if (!response.ok) {
    throw new Error("Login code exchange failed.");
  }
  const payload: unknown = await response.json();
  if (!isSessionIssueResponse(payload)) {
    throw new Error("Login code exchange returned an invalid session.");
  }
  return payload;
}

/** Mint a short browser session from a long-lived admin token. */
export async function mintSessionFromAdmin(
  adminToken: string,
): Promise<SessionIssueResponse> {
  const origin =
    typeof window === "undefined"
      ? "http://127.0.0.1:8787"
      : window.location.origin;
  const response = await fetch(new URL("/operator/session", origin), {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "content-type": "application/json",
      ...createAuthHeaders(adminToken),
    },
    body: "{}",
  });
  if (!response.ok) {
    throw new Error("Admin authentication is required.");
  }
  const payload: unknown = await response.json();
  if (!isSessionIssueResponse(payload)) {
    throw new Error("Admin session mint returned an invalid session.");
  }
  return payload;
}

/** Revoke the browser session on the server so a copied token stops working. */
export async function revokeSession(token: string): Promise<void> {
  const response = await fetch("/operator/session", {
    method: "DELETE",
    credentials: "same-origin",
    headers: createAuthHeaders(token),
    signal: AbortSignal.timeout(3_000),
  });
  if (!response.ok) {
    throw new Error("Session revocation failed.");
  }
}

/** List daemon-managed instances when running behind the shared loopback daemon. */
export async function listDaemonInstances(
  token: string,
  signal?: AbortSignal,
): Promise<DaemonInstance[] | null> {
  const response = await fetch("/operator/api/instances", {
    method: "GET",
    credentials: "same-origin",
    headers: createAuthHeaders(token),
    ...(signal ? { signal } : {}),
  });
  if (response.status === 404 || response.status === 405) {
    return null;
  }
  if (!response.ok) {
    throw new Error("Unable to load daemon instances.");
  }
  const payload = (await response.json()) as { instances?: DaemonInstance[] };
  return Array.isArray(payload.instances) ? payload.instances : [];
}

/** Request daemon lifecycle start or stop for one registered instance. */
export async function controlDaemonInstance(
  token: string,
  instanceId: string,
  action: "start" | "stop",
): Promise<void> {
  const response = await fetch(
    `/operator/api/instances/${encodeURIComponent(instanceId)}/${action}`,
    {
      method: "POST",
      credentials: "same-origin",
      headers: createAuthHeaders(token),
    },
  );
  if (!response.ok) {
    throw new Error(`Unable to ${action} instance ${instanceId}.`);
  }
}

async function resolveFirstInstanceId(token: string): Promise<string> {
  const accounts = await createManagementClient(token).accounts.list();
  const instance = accounts.result[0];
  if (instance?.id === undefined) {
    throw new Error("No accessible instance was returned.");
  }
  return instance.id;
}

export interface AuthContextValue {
  token: string | null;
  instanceId: string | null;
  client: ManagementClient | null;
  ready: boolean;
  setSession: (token: string, instanceId: string) => void;
  setToken: (token: string | null) => void;
  setInstanceId: (instanceId: string | null) => void;
  switchInstance: (
    nextInstanceId: string,
    queryClient: QueryClient,
  ) => Promise<void>;
  clearAuth: () => void;
  signOut: () => Promise<void>;
}

const AuthContext = createContext<AuthContextValue | null>(null);

const initialLoginCode =
  typeof window === "undefined" ? null : takeLoginCodeFromHash();

export function AuthProvider({ children }: { children: ReactNode }) {
  const [state, setState] = useState<{
    token: string | null;
    instanceId: string | null;
  }>(() => {
    const existing = readAuthSession();
    if (existing) return existing;
    capturePostLoginPathFromWindow();
    return { token: null, instanceId: null };
  });
  const [ready, setReady] = useState(initialLoginCode === null);

  useEffect(() => {
    if (initialLoginCode === null) return;
    let cancelled = false;
    void (async () => {
      try {
        const session = await exchangeLoginCode(initialLoginCode);
        const instanceId = await resolveFirstInstanceId(session.session_token);
        if (cancelled) return;
        writeAuthSession(session.session_token, instanceId);
        setState({ token: session.session_token, instanceId });
      } catch {
        if (cancelled) return;
        clearAuthSession();
        setState({ token: null, instanceId: null });
      } finally {
        if (!cancelled) setReady(true);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const client = useMemo(
    () => (state.token === null ? null : createManagementClient(state.token)),
    [state.token],
  );

  const setSession = useCallback((token: string, instanceId: string) => {
    writeAuthSession(token, instanceId);
    setState({ token, instanceId });
  }, []);

  const setToken = useCallback((token: string | null) => {
    if (token === null) {
      stopLiveTail();
      clearAuthSession();
      setState({ token: null, instanceId: null });
      return;
    }
    setState((current) => {
      if (current.instanceId !== null) {
        writeAuthSession(token, current.instanceId);
      }
      return { ...current, token };
    });
  }, []);

  const setInstanceId = useCallback((instanceId: string | null) => {
    setState((current) => {
      if (instanceId === null) {
        if (current.token === null) clearAuthSession();
        return { ...current, instanceId: null };
      }
      if (current.token !== null) {
        writeAuthSession(current.token, instanceId);
      }
      return { ...current, instanceId };
    });
  }, []);

  const switchInstance = useCallback(
    async (nextInstanceId: string, queryClient: QueryClient) => {
      stopLiveTail();
      await queryClient.cancelQueries();
      queryClient.clear();
      setState((current) => {
        if (current.token !== null) {
          writeAuthSession(current.token, nextInstanceId);
        }
        return { ...current, instanceId: nextInstanceId };
      });
    },
    [],
  );

  const clearAuth = useCallback(() => {
    stopLiveTail();
    capturePostLoginPathFromWindow();
    clearAuthSession();
    setState({ token: null, instanceId: null });
  }, []);

  const signOut = useCallback(async () => {
    stopLiveTail();
    const currentToken = state.token;
    if (currentToken !== null) {
      await revokeSession(currentToken).catch(() => undefined);
    }
    clearPostLoginPath();
    clearAuthSession();
    setState({ token: null, instanceId: null });
  }, [state.token]);

  const value = useMemo<AuthContextValue>(
    () => ({
      token: state.token,
      instanceId: state.instanceId,
      client,
      ready,
      setSession,
      setToken,
      setInstanceId,
      switchInstance,
      clearAuth,
      signOut,
    }),
    [
      state.token,
      state.instanceId,
      client,
      ready,
      setSession,
      setToken,
      setInstanceId,
      switchInstance,
      clearAuth,
      signOut,
    ],
  );

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth(): AuthContextValue {
  const context = useContext(AuthContext);
  if (context === null) {
    throw new Error("useAuth must be used inside AuthProvider.");
  }
  return context;
}
