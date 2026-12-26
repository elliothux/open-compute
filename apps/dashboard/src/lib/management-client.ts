import { APIError, createOpenComputeClient } from "@open-compute/sdk";

/** Create the browser management client over the capability-scoped SDK. */
export function createManagementClient(token: string) {
  const origin =
    typeof window === "undefined"
      ? "http://127.0.0.1:8787"
      : window.location.origin;
  return createOpenComputeClient({
    apiToken: token,
    baseURL: new URL("/client/v4", origin).href,
    maxRetries: 0,
  });
}

export type ManagementClient = ReturnType<typeof createManagementClient>;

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
