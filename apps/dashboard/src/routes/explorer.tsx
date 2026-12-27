import { IconPlayerPlay, IconShieldLock } from "@tabler/icons-react";
import { useQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useMemo, useRef, useState } from "react";
import { openApiOperations, openApiVersion } from "virtual:openapi-catalog";
import { Alert } from "../components/ui/alert";
import { Badge, type BadgeTone } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../components/ui/card";
import { cn } from "../components/ui/cn";
import { CodeViewer } from "../components/ui/code-viewer";
import { ConfirmDialog } from "../components/ui/confirm-dialog";
import {
  EmptyState,
  ErrorState,
  PageHeader,
} from "../components/ui/empty-state";
import { Input, SearchInput, Textarea } from "../components/ui/input";
import { Select } from "../components/ui/select";
import {
  buildExplorerRequestUrl,
  enrichOpenApiOperations,
  isExecutableSupportStatus,
  isJsonExecutableOperation,
  nonJsonBodyReason,
  redactSensitiveValues,
  type ExplorerOperation,
  type ExplorerProductGroup,
} from "../lib/openapi-catalog";
import {
  createAuthHeaders,
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  notifyUnauthorized,
  useAuth,
} from "../lib/operator-auth";
import { capabilityQuery } from "../lib/query-keys";

export const Route = createFileRoute("/explorer")({
  component: OpenApiExplorerPage,
});

const methodTone: Record<string, BadgeTone> = {
  GET: "info",
  HEAD: "neutral",
  POST: "success",
  PUT: "warning",
  PATCH: "warning",
  DELETE: "danger",
};

const groupOrder: readonly ("All" | ExplorerProductGroup)[] = [
  "All",
  "Containers",
  "Artifacts",
  "Workers",
  "KV",
  "D1",
  "R2",
  "Queues",
  "Workflows",
  "Vectorize",
  "AI Search",
  "Platform",
  "Accounts",
];

interface ExecutionResult {
  status: number;
  ok: boolean;
  durationMs: number;
  url: string;
  body: string;
}

function OpenApiExplorerPage() {
  const { token, client, instanceId } = useAuth();
  const capabilities = useQuery(capabilityQuery(client, instanceId));
  const requestAbortRef = useRef<AbortController | null>(null);

  const [group, setGroup] = useState<"All" | ExplorerProductGroup>(
    "Containers",
  );
  const [search, setSearch] = useState("");
  const [showUnsupported, setShowUnsupported] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [paramValues, setParamValues] = useState<Record<string, string>>({});
  const [queryValues, setQueryValues] = useState<Record<string, string>>({});
  const [bodyDraft, setBodyDraft] = useState("{\n  \n}");
  const [running, setRunning] = useState(false);
  const [execError, setExecError] = useState<string | null>(null);
  const [result, setResult] = useState<ExecutionResult | null>(null);
  const [confirmWriteOpen, setConfirmWriteOpen] = useState(false);

  const operations = useMemo(
    () => enrichOpenApiOperations(openApiOperations, capabilities.data),
    [capabilities.data],
  );

  const filtered = useMemo(() => {
    const needle = search.trim().toLowerCase();
    return operations.filter((op) => {
      if (!showUnsupported && op.support === "unsupported") return false;
      if (group !== "All" && op.group !== group) return false;
      if (!needle) return true;
      return (
        op.path.toLowerCase().includes(needle) ||
        op.method.toLowerCase().includes(needle) ||
        op.summary.toLowerCase().includes(needle) ||
        op.id.toLowerCase().includes(needle)
      );
    });
  }, [group, operations, search, showUnsupported]);

  const activeOp: ExplorerOperation | undefined =
    filtered.find((op) => op.id === selectedId) ?? filtered[0];

  const effectivePathParams = useMemo(() => {
    const map: Record<string, string> = {};
    for (const param of activeOp?.pathParams ?? []) {
      map[param] =
        paramValues[param] ??
        (param === "account_id" && instanceId ? instanceId : "");
    }
    return map;
  }, [activeOp, instanceId, paramValues]);

  const resolvedUrl = activeOp
    ? buildExplorerRequestUrl(activeOp.path, effectivePathParams, queryValues)
    : "";

  useEffect(() => {
    return () => {
      requestAbortRef.current?.abort();
      requestAbortRef.current = null;
    };
  }, [instanceId]);

  const missingPathParams = (activeOp?.pathParams ?? []).filter(
    (name) => !effectivePathParams[name]?.trim(),
  );
  const bodyFormatReason = activeOp ? nonJsonBodyReason(activeOp) : null;
  const jsonExecutable = activeOp ? isJsonExecutableOperation(activeOp) : false;
  const supportExecutable = activeOp
    ? isExecutableSupportStatus(activeOp.support)
    : false;

  const browserSessions =
    capabilities.data?.limits["browser.max_sessions"] ?? 0;

  async function executeRequest() {
    if (!activeOp || !token || !jsonExecutable || !supportExecutable) return;
    requestAbortRef.current?.abort();
    const controller = new AbortController();
    requestAbortRef.current = controller;
    const generation = getInstanceGeneration();
    setRunning(true);
    setExecError(null);
    setResult(null);
    const started = performance.now();
    try {
      let body: string | undefined;
      if (activeOp.hasBody && bodyDraft.trim()) {
        const parsed: unknown = JSON.parse(bodyDraft);
        body = JSON.stringify(parsed);
      }
      const response = await fetch(resolvedUrl, {
        method: activeOp.method,
        credentials: "same-origin",
        signal: controller.signal,
        headers: {
          ...createAuthHeaders(token),
          ...(body !== undefined ? { "content-type": "application/json" } : {}),
        },
        ...(body !== undefined ? { body } : {}),
      });
      if (
        !isCurrentInstanceGeneration(generation) ||
        controller.signal.aborted
      ) {
        return;
      }
      if (response.status === 401) {
        notifyUnauthorized(generation);
        return;
      }
      const text = await response.text();
      if (
        !isCurrentInstanceGeneration(generation) ||
        controller.signal.aborted
      ) {
        return;
      }
      let formatted = text;
      try {
        const parsed: unknown = JSON.parse(text);
        formatted = JSON.stringify(redactSensitiveValues(parsed), null, 2);
      } catch {
        // Leave non-JSON response text as-is.
      }
      setResult({
        status: response.status,
        ok: response.ok,
        durationMs: Math.round(performance.now() - started),
        url: resolvedUrl,
        body: formatted || "(empty response)",
      });
    } catch (caught) {
      if (
        (caught instanceof DOMException && caught.name === "AbortError") ||
        !isCurrentInstanceGeneration(generation)
      ) {
        return;
      }
      setExecError(
        caught instanceof Error ? caught.message : "Request execution failed.",
      );
    } finally {
      if (requestAbortRef.current === controller) {
        requestAbortRef.current = null;
        setRunning(false);
      }
    }
  }

  return (
    <div className="grid gap-6">
      <PageHeader
        title="API Explorer"
        description={`Capability-scoped OpenAPI Explorer generated from open-compute-sdk.json (${openApiVersion || "v4"}). Covers Containers, Artifacts, Browser Run status, and management routes.`}
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Badge tone={browserSessions > 0 ? "success" : "neutral"}>
              Browser Run:{" "}
              {browserSessions > 0
                ? `${browserSessions} max sessions`
                : "Disabled"}
            </Badge>
            <Badge tone="accent">{operations.length} operations</Badge>
          </div>
        }
      />

      {capabilities.error ? <ErrorState error={capabilities.error} /> : null}

      <Alert tone="info" title="Same-origin capability-scoped execution">
        Requests execute against the active instance (
        <code className="font-mono text-xs">{instanceId ?? "—"}</code>).
        Sensitive response keys (secrets, tokens, credentials) are redacted
        automatically, and write operations require explicit confirmation.
      </Alert>

      <div className="grid gap-4 lg:grid-cols-[minmax(0,340px)_minmax(0,1fr)]">
        <Card className="flex max-h-[72vh] flex-col overflow-hidden">
          <div className="border-line grid gap-2.5 border-b p-3">
            <Select
              aria-label="Product area"
              value={group}
              options={groupOrder.map((name) => ({
                label: name,
                value: name,
              }))}
              onValueChange={(value) => {
                setGroup(value as "All" | ExplorerProductGroup);
                setSelectedId(null);
                setResult(null);
              }}
            />
            <SearchInput
              aria-label="Filter operations"
              placeholder="Filter path, method, or summary"
              value={search}
              onChange={setSearch}
            />
            <label className="text-fg-muted flex items-center gap-2 text-xs">
              <input
                type="checkbox"
                checked={showUnsupported}
                onChange={(event) => setShowUnsupported(event.target.checked)}
              />
              Show unsupported endpoints
            </label>
          </div>

          <div
            role="listbox"
            aria-label="OpenAPI operations"
            className="divide-line min-h-0 flex-1 divide-y overflow-y-auto"
          >
            {filtered.length > 0 ? (
              filtered.map((op) => {
                const selected = op.id === activeOp?.id;
                return (
                  <button
                    key={op.id}
                    type="button"
                    role="option"
                    aria-selected={selected}
                    onClick={() => {
                      requestAbortRef.current?.abort();
                      setSelectedId(op.id);
                      setResult(null);
                      setExecError(null);
                    }}
                    className={cn(
                      "hover:bg-subtle grid w-full cursor-pointer gap-1 px-3 py-2.5 text-left transition-colors",
                      selected && "bg-accent-soft/70",
                    )}
                  >
                    <div className="flex items-center gap-2">
                      <Badge tone={methodTone[op.method] ?? "neutral"}>
                        {op.method}
                      </Badge>
                      <span className="text-fg truncate font-mono text-xs">
                        {op.path}
                      </span>
                    </div>
                    {op.summary ? (
                      <p className="text-fg-muted truncate text-xs">
                        {op.summary}
                      </p>
                    ) : null}
                  </button>
                );
              })
            ) : (
              <p className="text-fg-muted p-6 text-center text-xs">
                No operations match this filter.
              </p>
            )}
          </div>
        </Card>

        {activeOp ? (
          <Card className="min-w-0">
            <CardHeader>
              <div className="flex min-w-0 flex-wrap items-center gap-2">
                <Badge tone={methodTone[activeOp.method] ?? "neutral"}>
                  {activeOp.method}
                </Badge>
                <CardTitle className="font-mono text-xs break-all sm:text-sm">
                  {activeOp.path}
                </CardTitle>
              </div>
              <Badge
                tone={
                  activeOp.support === "supported"
                    ? "success"
                    : activeOp.support === "supported_with_deviation"
                      ? "warning"
                      : activeOp.support === "unknown"
                        ? "neutral"
                        : "danger"
                }
              >
                {activeOp.support}
              </Badge>
            </CardHeader>

            <CardContent className="grid gap-5">
              {activeOp.summary ? (
                <p className="text-fg-secondary text-sm">{activeOp.summary}</p>
              ) : null}

              {activeOp.dependencies.length > 0 ? (
                <div className="flex flex-wrap gap-2">
                  {activeOp.dependencies.map((dep) => (
                    <Badge key={dep} tone="warning">
                      {dep}
                    </Badge>
                  ))}
                </div>
              ) : null}

              <div className="grid gap-1">
                <span className="text-fg-muted text-xs font-medium">
                  Resolved same-origin endpoint
                </span>
                <CodeViewer code={`${activeOp.method} ${resolvedUrl}`} copy />
              </div>

              {activeOp.pathParams.length > 0 ? (
                <div className="grid gap-3 sm:grid-cols-2">
                  {activeOp.pathParams.map((param) => (
                    <Input
                      key={param}
                      label={`Path: ${param}`}
                      value={effectivePathParams[param] ?? ""}
                      onChange={(event) =>
                        setParamValues((current) => ({
                          ...current,
                          [param]: event.target.value,
                        }))
                      }
                      placeholder={param}
                    />
                  ))}
                </div>
              ) : null}

              {activeOp.queryParams.length > 0 ? (
                <div className="grid gap-3 sm:grid-cols-2">
                  {activeOp.queryParams.map((param) => (
                    <Input
                      key={param.name}
                      label={`Query: ${param.name}${param.required ? " *" : ""}`}
                      value={queryValues[param.name] ?? ""}
                      onChange={(event) =>
                        setQueryValues((current) => ({
                          ...current,
                          [param.name]: event.target.value,
                        }))
                      }
                      placeholder={param.name}
                    />
                  ))}
                </div>
              ) : null}

              {activeOp.hasBody ? (
                bodyFormatReason ? (
                  <Alert tone="warning" title="Non-JSON request body">
                    {bodyFormatReason}
                  </Alert>
                ) : (
                  <Textarea
                    label="JSON request body"
                    value={bodyDraft}
                    onChange={(event) => setBodyDraft(event.target.value)}
                    className="min-h-36 font-mono text-xs"
                  />
                )
              ) : null}

              <div className="flex flex-wrap items-center justify-between gap-3">
                <span className="text-fg-muted inline-flex items-center gap-1.5 text-xs">
                  <IconShieldLock size={14} />
                  Sensitive fields redacted in output
                </span>
                <Button
                  variant={activeOp.isWrite ? "danger" : "primary"}
                  disabled={
                    running ||
                    !supportExecutable ||
                    !jsonExecutable ||
                    missingPathParams.length > 0
                  }
                  onClick={() => {
                    if (activeOp.isWrite) setConfirmWriteOpen(true);
                    else void executeRequest();
                  }}
                >
                  <IconPlayerPlay size={15} />
                  {running
                    ? "Running…"
                    : activeOp.isWrite
                      ? `Run ${activeOp.method} (confirm)`
                      : `Send ${activeOp.method}`}
                </Button>
              </div>

              {execError ? <Alert tone="danger">{execError}</Alert> : null}

              {result ? (
                <div className="grid gap-2">
                  <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                    <div className="flex items-center gap-2">
                      <Badge tone={result.ok ? "success" : "danger"}>
                        HTTP {result.status}
                      </Badge>
                      <span className="text-fg-muted">
                        {result.durationMs} ms
                      </span>
                    </div>
                    <code className="text-fg-muted font-mono">
                      {result.url}
                    </code>
                  </div>
                  <CodeViewer
                    code={result.body}
                    language="json"
                    copy
                    maxHeightClassName="max-h-96"
                  />
                </div>
              ) : null}
            </CardContent>
          </Card>
        ) : (
          <EmptyState
            title="Select an operation"
            description="Choose an endpoint from the left list to inspect parameters and execute requests."
          />
        )}
      </div>

      <ConfirmDialog
        open={confirmWriteOpen}
        onOpenChange={setConfirmWriteOpen}
        tone="danger"
        title={`Confirm ${activeOp?.method ?? "write"} request`}
        description={
          <span>
            Execute <strong>{activeOp?.method}</strong>{" "}
            <code className="font-mono text-xs">{resolvedUrl}</code> against
            instance <code className="font-mono text-xs">{instanceId}</code>?
          </span>
        }
        confirmLabel={`Execute ${activeOp?.method ?? ""}`}
        onConfirm={executeRequest}
      />
    </div>
  );
}
