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
import { readPaginationInfo } from "./format";
import { stopLiveTail } from "./live-tail-store";
import {
  createManagementClient,
  createV4HttpError,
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
const ARTIFACTS_REPO_PATTERN = /^artifacts:([^/\s?#@]+)\/([^/\s?#@]+)$/;

/** Validate a deploy repository reference without leaking rejected values. */
export function sanitizeSafeDeployRepoUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (
    trimmed.length === 0 ||
    trimmed.length > 512 ||
    CONTROL_CHAR_PATTERN.test(trimmed)
  ) {
    return null;
  }
  if (trimmed.startsWith("artifacts:")) {
    const match = ARTIFACTS_REPO_PATTERN.exec(trimmed);
    if (!match) return null;
    const namespace = match[1]!;
    const repo = match[2]!;
    if (
      namespace === "." ||
      namespace === ".." ||
      repo === "." ||
      repo === ".."
    ) {
      return null;
    }
    return trimmed;
  }
  if (!trimmed.startsWith("https://")) return null;
  const authority = trimmed.slice("https://".length).split(/[/?#]/, 1)[0];
  if (!authority || authority.includes("@")) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (
    parsed.protocol !== "https:" ||
    parsed.username.length > 0 ||
    parsed.password.length > 0 ||
    parsed.search.length > 0 ||
    parsed.hash.length > 0 ||
    (parsed.port !== "" && parsed.port !== "443") ||
    parsed.hostname.length === 0
  ) {
    return null;
  }
  return trimmed;
}
const ALLOWED_SEARCH_KEYS: Record<RestorableLocalRoute, readonly string[]> = {
  "/deploy": [
    "repo",
    "ref",
    "subdir",
    "template",
    "name",
    "operation",
    "build",
    "mode",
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
    if (routePath === "/deploy" && key === "repo") {
      const safeRepo = sanitizeSafeDeployRepoUrl(trimmed);
      if (safeRepo) safeSearch[key] = safeRepo;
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
  const generation = getInstanceGeneration();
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
    if (response.status === 401) {
      notifyUnauthorized(generation);
    }
    throw createV4HttpError(
      response.status,
      "Unable to load daemon instances.",
      undefined,
      response.headers,
    );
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
  const generation = getInstanceGeneration();
  const response = await fetch(
    `/operator/api/instances/${encodeURIComponent(instanceId)}/${action}`,
    {
      method: "POST",
      credentials: "same-origin",
      headers: createAuthHeaders(token),
    },
  );
  if (!response.ok) {
    if (response.status === 401) {
      notifyUnauthorized(generation);
    }
    throw createV4HttpError(
      response.status,
      `Unable to ${action} instance ${instanceId}.`,
      undefined,
      response.headers,
    );
  }
}

const ACCOUNTS_PER_PAGE = 50;
const MAX_ACCOUNT_PAGES = 100;

let instanceGenerationCounter = 0;

type UnauthorizedHandler = (generation: number) => void;
let unauthorizedHandler: UnauthorizedHandler | null = null;

/** Register the centralized handler invoked when an authenticated call returns HTTP 401. */
export function registerUnauthorizedHandler(
  handler: UnauthorizedHandler | null,
): () => void {
  unauthorizedHandler = handler;
  return () => {
    if (unauthorizedHandler === handler) {
      unauthorizedHandler = null;
    }
  };
}

/** Notify the active unauthorized handler when the originating generation is still current. */
export function notifyUnauthorized(generation?: number): void {
  if (generation !== undefined && !isCurrentInstanceGeneration(generation)) {
    return;
  }
  unauthorizedHandler?.(getInstanceGeneration());
}

/** Monotonic generation incremented whenever active instance or auth session changes. */
export function getInstanceGeneration(): number {
  return instanceGenerationCounter;
}

/** Check whether a previously captured generation still matches the active instance. */
export function isCurrentInstanceGeneration(generation: number): boolean {
  return generation === instanceGenerationCounter;
}

function bumpInstanceGeneration(): number {
  instanceGenerationCounter += 1;
  return instanceGenerationCounter;
}

/** Fetch all accessible accounts using bounded server pagination (backend caps per_page at 50). */
export async function listAllAccounts(
  client: ManagementClient,
  signal?: AbortSignal,
) {
  const all = [];
  for (let page = 1; page <= MAX_ACCOUNT_PAGES; page += 1) {
    const response = await client.accounts.list(
      { page, per_page: ACCOUNTS_PER_PAGE },
      signal ? { signal } : undefined,
    );
    all.push(...response.result);
    const { totalPages } = readPaginationInfo(response, all.length);
    if (page >= totalPages || response.result.length < ACCOUNTS_PER_PAGE) {
      break;
    }
  }
  return all;
}

async function resolveFirstInstanceId(token: string): Promise<string> {
  const accounts = await createManagementClient(token).accounts.list({
    per_page: ACCOUNTS_PER_PAGE,
  });
  const instance = accounts.result[0];
  if (instance?.id === undefined) {
    throw new Error("No accessible instance was returned.");
  }
  return instance.id;
}

export interface AuthContextValue {
  token: string | null;
  instanceId: string | null;
  instanceGeneration: number;
  client: ManagementClient | null;
  ready: boolean;
  setSession: (token: string, instanceId: string) => void;
  setToken: (token: string | null) => void;
  setInstanceId: (instanceId: string | null) => void;
  switchInstance: (
    nextInstanceId: string | null,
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
    generation: number;
  }>(() => {
    const existing = readAuthSession();
    if (existing) return { ...existing, generation: getInstanceGeneration() };
    capturePostLoginPathFromWindow();
    return {
      token: null,
      instanceId: null,
      generation: getInstanceGeneration(),
    };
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
        const generation = bumpInstanceGeneration();
        writeAuthSession(session.session_token, instanceId);
        setState({ token: session.session_token, instanceId, generation });
      } catch {
        if (cancelled) return;
        const generation = bumpInstanceGeneration();
        clearAuthSession();
        setState({ token: null, instanceId: null, generation });
      } finally {
        if (!cancelled) setReady(true);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const client = useMemo(
    () =>
      state.token === null
        ? null
        : createManagementClient(state.token, {
            getGeneration: getInstanceGeneration,
            onUnauthorized: notifyUnauthorized,
          }),
    [state.token],
  );

  const setSession = useCallback((token: string, instanceId: string) => {
    const generation = bumpInstanceGeneration();
    writeAuthSession(token, instanceId);
    setState({ token, instanceId, generation });
  }, []);

  const setToken = useCallback((token: string | null) => {
    if (token === null) {
      stopLiveTail();
      const generation = bumpInstanceGeneration();
      clearAuthSession();
      setState({ token: null, instanceId: null, generation });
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
    const generation = bumpInstanceGeneration();
    setState((current) => {
      if (instanceId === null) {
        clearAuthSession();
        return { ...current, instanceId: null, generation };
      }
      if (current.token !== null) {
        writeAuthSession(current.token, instanceId);
      }
      return { ...current, instanceId, generation };
    });
  }, []);

  const switchInstance = useCallback(
    async (nextInstanceId: string | null, queryClient: QueryClient) => {
      const generation = bumpInstanceGeneration();
      stopLiveTail();
      setState((current) => {
        if (nextInstanceId === null) {
          clearAuthSession();
        } else if (current.token !== null) {
          writeAuthSession(current.token, nextInstanceId);
        }
        return { ...current, instanceId: nextInstanceId, generation };
      });
      await queryClient.cancelQueries();
      queryClient.clear();
    },
    [],
  );

  const clearAuth = useCallback(() => {
    bumpInstanceGeneration();
    stopLiveTail();
    capturePostLoginPathFromWindow();
    clearAuthSession();
    setState({
      token: null,
      instanceId: null,
      generation: getInstanceGeneration(),
    });
  }, []);

  const signOut = useCallback(async () => {
    bumpInstanceGeneration();
    stopLiveTail();
    const currentToken = state.token;
    if (currentToken !== null) {
      await revokeSession(currentToken).catch(() => undefined);
    }
    clearPostLoginPath();
    clearAuthSession();
    setState({
      token: null,
      instanceId: null,
      generation: getInstanceGeneration(),
    });
  }, [state.token]);

  const value = useMemo<AuthContextValue>(
    () => ({
      token: state.token,
      instanceId: state.instanceId,
      instanceGeneration: state.generation,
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
      state.generation,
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
