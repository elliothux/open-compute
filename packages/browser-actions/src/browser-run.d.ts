import type * as Workers from "@cloudflare/workers-types";

declare global {
  type BrowserRun = Workers.BrowserRun;
  type BrowserRunAcquireGuardrails = Workers.BrowserRunAcquireGuardrails;
  type BrowserRunAcquireOptions = Workers.BrowserRunAcquireOptions;
  type BrowserRunAcquireResult = Workers.BrowserRunAcquireResult;
  type BrowserRunLimits = Workers.BrowserRunLimits;
  type BrowserRunSession = Workers.BrowserRunSession;
}
