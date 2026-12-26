import type { BindingEnv } from "../bindings/protocol.js";
import { bindingError } from "../loader/shared.js";

/** Send a private authority request with the current host generation. */
export async function serviceControl<T>(
  env: BindingEnv,
  path: string,
  body: unknown,
): Promise<T> {
  const response = await env.BINDING_BACKEND.fetch(
    `http://binding-backend${path}`,
    {
      method: "POST",
      headers: {
        "content-type": "application/json",
      },
      body: JSON.stringify(body),
    },
  );
  if (!response.ok) {
    throw bindingError(
      response.headers.get("x-open-compute-error-code") ||
        "SERVICE_UNAVAILABLE",
    );
  }
  const value: unknown = await response.json();
  return value as T;
}

/** Hold the canonical native WebSocket lease on one private streaming HTTP response. */
export async function holdServiceWebSocketHandoff(
  env: BindingEnv,
  handles: readonly string[],
): Promise<ReadableStream<Uint8Array>> {
  const response = await env.BINDING_BACKEND.fetch(
    "http://binding-backend/internal/services/v1/websocket/handoff",
    {
      method: "POST",
      headers: {
        "content-type": "application/json",
      },
      body: JSON.stringify({ handles }),
    },
  );
  if (
    response.status !== 200 ||
    response.body === null ||
    response.headers.get("content-type") !== "application/octet-stream"
  ) {
    await response.body?.cancel();
    throw bindingError("SERVICE_UNAVAILABLE");
  }
  return response.body;
}

/** Retry one idempotent lifecycle mutation across a transient private-hop failure. */
export async function retryServiceControl<T>(
  env: BindingEnv,
  path: string,
  body: unknown,
): Promise<T> {
  let lastFailure: unknown;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      return await serviceControl(env, path, body);
    } catch (error) {
      lastFailure = error;
      if (attempt < 2) await scheduler.wait(10 * (attempt + 1));
    }
  }
  throw lastFailure;
}
