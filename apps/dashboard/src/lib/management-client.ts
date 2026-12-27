import { QueryClient } from "@tanstack/react-query";
import { APIError, createOpenComputeClient } from "@open-compute/sdk";

/** Build the dashboard QueryClient; 401 expiry is enforced solely by generation-aware fetch wrappers. */
export function createDashboardQueryClient(): QueryClient {
  return new QueryClient({
    defaultOptions: {
      queries: {
        retry(failureCount, error) {
          if (error instanceof APIError) {
            if (error.status === 401 || error.status === 403) return false;
            if (error.status >= 400 && error.status < 500) return false;
          }
          return failureCount < 2;
        },
        staleTime: 15_000,
        refetchOnWindowFocus: false,
      },
      mutations: {
        retry: false,
      },
    },
  });
}

/** Create the browser management client over the capability-scoped SDK. */
export function createManagementClient(
  token: string,
  options?: {
    getGeneration?: () => number;
    onUnauthorized?: (generation?: number) => void;
  },
) {
  const origin =
    typeof window === "undefined"
      ? "http://127.0.0.1:8787"
      : window.location.origin;
  const baseFetch: typeof fetch = (...args) => globalThis.fetch(...args);
  const fetchWithAuthHandling: typeof fetch | undefined =
    options?.onUnauthorized
      ? async (input, init) => {
          const generation = options.getGeneration?.();
          const response = await baseFetch(input, init);
          if (response.status === 401) {
            options.onUnauthorized?.(generation);
          }
          return response;
        }
      : undefined;
  return createOpenComputeClient({
    apiToken: token,
    baseURL: new URL("/client/v4", origin).href,
    maxRetries: 0,
    ...(fetchWithAuthHandling ? { fetch: fetchWithAuthHandling } : {}),
  });
}

export type ManagementClient = ReturnType<typeof createManagementClient>;

/** Build an SDK APIError preserving HTTP status so global 401 session expiry handles it uniformly. */
export function createV4HttpError(
  status: number,
  message: string,
  payload?: unknown,
  headers?: Headers,
): APIError {
  return new APIError(
    status,
    payload && typeof payload === "object" ? payload : undefined,
    message,
    headers,
  );
}

export function formatApiError(
  error: unknown,
  fallback = "The request failed.",
): string {
  if (error instanceof APIError) {
    return error.message || fallback;
  }
  if (error instanceof Error) {
    return error.message || fallback;
  }
  return fallback;
}
