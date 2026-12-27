import {
  IconAlertTriangle,
  IconCloudDownload,
  IconDatabase,
  IconExternalLink,
  IconRocket,
  IconShieldCheck,
  IconTemplate,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { Alert } from "../components/ui/alert";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "../components/ui/card";
import { CodeViewer } from "../components/ui/code-viewer";
import { Dialog } from "../components/ui/dialog";
import {
  CatalogToolbar,
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
} from "../components/ui/empty-state";
import { LoadingState } from "../components/ui/spinner";
import { Switch } from "../components/ui/switch";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { formatDateTime, shortId } from "../lib/format";
import { useI18n } from "../lib/i18n-store";
import { createV4HttpError } from "../lib/management-client";
import {
  createAuthHeaders,
  getInstanceGeneration,
  notifyUnauthorized,
  useAuth,
} from "../lib/operator-auth";
import { queryKeys } from "../lib/query-keys";
import { useMutationFeedback } from "../lib/toast-store";
import { buildFallbackCliCommand, type DeployBuildMode } from "./deploy";

interface TemplateBindingSpec {
  name: string;
  kind: string;
}

interface TemplateVariableSpec {
  name: string;
  kind: "plain_text" | "secret_text";
  required: boolean;
  description: string;
}

export interface TemplateEntryView {
  id: string;
  name: string;
  summary_en: string;
  summary_zh: string;
  category: string;
  license: string;
  source_url: string;
  commit_oid: string;
  subdir: string;
  min_ocd_version: string;
  language: string;
  build_mode: DeployBuildMode;
  required_capabilities: string[];
  bindings: TemplateBindingSpec[];
  variables: TemplateVariableSpec[];
  has_d1_migrations: boolean;
  compatible: boolean;
  missing_capabilities: string[];
}

export interface TemplateCatalogResponse {
  catalog_version: number;
  generated_at: string;
  source: "embedded" | "synced";
  signature_verified: boolean;
  templates: TemplateEntryView[];
}

export interface TemplateSyncResponse {
  synced: boolean;
  source: "embedded" | "synced";
  catalog_version: number;
  etag: string | null;
  fallback_reason: string | null;
}

interface CloudflareV4Envelope<T> {
  success: boolean;
  errors?: Array<{ code?: number; message?: string }>;
  result?: T;
}

export interface TemplateSearchParams {
  category?: string | undefined;
  q?: string | undefined;
}

function readCleanParam(raw: unknown): string | undefined {
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  return trimmed.length > 0 && trimmed.length <= 128 ? trimmed : undefined;
}

/** Client-side filter for signed template catalog entries by category, search query, and instance compatibility. */
export function filterTemplates(
  templates: readonly TemplateEntryView[],
  filters: { category: string; query: string; compatibleOnly: boolean },
): TemplateEntryView[] {
  const needle = filters.query.trim().toLowerCase();
  const category = filters.category.trim().toLowerCase();
  return templates.filter((item) => {
    if (filters.compatibleOnly && !item.compatible) return false;
    if (
      category &&
      category !== "all" &&
      item.category.toLowerCase() !== category
    ) {
      return false;
    }
    if (!needle) return true;
    const haystack = [
      item.id,
      item.name,
      item.summary_en,
      item.summary_zh,
      item.category,
      item.language,
      ...item.bindings.map((binding) => `${binding.kind} ${binding.name}`),
      ...item.required_capabilities,
    ]
      .join(" ")
      .toLowerCase();
    return haystack.includes(needle);
  });
}

async function requestCatalogV4<T>(
  token: string,
  path: string,
  init: { method: "GET" | "POST"; body?: unknown; signal?: AbortSignal },
): Promise<T> {
  const headers: Record<string, string> = {
    ...createAuthHeaders(token),
  };
  const requestInit: RequestInit = {
    method: init.method,
    credentials: "same-origin",
    headers,
    ...(init.signal ? { signal: init.signal } : {}),
  };
  if (init.body !== undefined) {
    headers["content-type"] = "application/json";
    requestInit.body = JSON.stringify(init.body);
  }
  const generation = getInstanceGeneration();
  const response = await fetch(path, requestInit);
  if (response.status === 401) {
    notifyUnauthorized(generation);
  }
  const raw = await response.text();
  let parsed: CloudflareV4Envelope<T> | null = null;
  if (raw.trim().length > 0) {
    try {
      parsed = JSON.parse(raw) as CloudflareV4Envelope<T>;
    } catch {
      parsed = null;
    }
  }
  if (!response.ok || !parsed?.success || parsed.result === undefined) {
    const apiMessage = parsed?.errors
      ?.map((item) => item.message)
      .filter((msg): msg is string => Boolean(msg && msg.trim()))
      .join("; ");
    throw createV4HttpError(
      response.status,
      apiMessage || `Catalog request failed with HTTP ${response.status}.`,
      parsed ?? undefined,
      response.headers,
    );
  }
  return parsed.result;
}

export async function fetchTemplateCatalog(
  token: string,
  instanceId: string,
  signal?: AbortSignal,
): Promise<TemplateCatalogResponse> {
  return requestCatalogV4<TemplateCatalogResponse>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/templates`,
    { method: "GET", ...(signal ? { signal } : {}) },
  );
}

export async function syncTemplateCatalog(
  token: string,
  instanceId: string,
): Promise<TemplateSyncResponse> {
  return requestCatalogV4<TemplateSyncResponse>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/templates/sync`,
    { method: "POST", body: {} },
  );
}

export const Route = createFileRoute("/templates")({
  validateSearch: (search: Record<string, unknown>): TemplateSearchParams => {
    const result: TemplateSearchParams = {};
    const category = readCleanParam(search.category);
    const q = readCleanParam(search.q);
    if (category) result.category = category;
    if (q) result.q = q;
    return result;
  },
  component: TemplatesRoute,
});

function TemplatesRoute() {
  const search = Route.useSearch();
  const { instanceId } = useAuth();
  const routeKey = `${instanceId ?? "none"}|${search.category ?? ""}|${search.q ?? ""}`;
  return <TemplatesCatalogPage key={routeKey} initialSearch={search} />;
}

function TemplatesCatalogPage({
  initialSearch,
}: {
  initialSearch: TemplateSearchParams;
}) {
  const { token, instanceId } = useAuth();
  const { locale } = useI18n();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();

  const [query, setQuery] = useState(initialSearch.q ?? "");
  const [category, setCategory] = useState(initialSearch.category ?? "all");
  const [compatibleOnly, setCompatibleOnly] = useState(false);
  const [inspected, setInspected] = useState<TemplateEntryView | null>(null);
  const [lastSync, setLastSync] = useState<TemplateSyncResponse | null>(null);

  const catalogQuery = useQuery({
    queryKey: queryKeys.product(instanceId, "templates", "catalog"),
    queryFn: ({ signal }) => fetchTemplateCatalog(token!, instanceId!, signal),
    enabled: token !== null && instanceId !== null,
  });

  const syncMutation = useMutation({
    mutationFn: () => syncTemplateCatalog(token!, instanceId!),
    onSuccess: async (result) => {
      setLastSync(result);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.product(instanceId, "templates"),
      });
      if (result.synced) {
        feedback.success(
          `Template catalog synced (v${result.catalog_version}).`,
        );
      } else if (result.fallback_reason) {
        feedback.info(
          `Keeping verified ${result.source} catalog v${result.catalog_version}: ${result.fallback_reason}`,
        );
      } else {
        feedback.info(
          `Catalog is already up to date (v${result.catalog_version}).`,
        );
      }
    },
    onError: (error) => {
      feedback.failure(error, "Unable to sync template catalog.");
    },
  });

  const catalog = catalogQuery.data ?? null;
  const categories = useMemo(() => {
    const unique = new Set<string>();
    for (const item of catalog?.templates ?? []) {
      if (item.category.trim()) unique.add(item.category.trim());
    }
    return ["all", ...[...unique].sort((a, b) => a.localeCompare(b))];
  }, [catalog?.templates]);

  const visibleTemplates = useMemo(
    () =>
      filterTemplates(catalog?.templates ?? [], {
        category,
        query,
        compatibleOnly,
      }),
    [catalog?.templates, category, compatibleOnly, query],
  );

  return (
    <div className="grid gap-6">
      <PageHeader
        title="Template catalog"
        description="Signed starter applications verified against open-compute. Browsing works offline using the embedded snapshot; deploying fetches the pinned source commit."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="secondary"
              loading={syncMutation.isPending}
              onClick={() => syncMutation.mutate()}
            >
              <IconCloudDownload size={15} />
              Sync catalog
            </Button>
            <Link
              to="/deploy"
              className="bg-accent hover:bg-accent-hover inline-flex h-9 items-center gap-2 rounded-lg px-3.5 text-sm font-medium text-white shadow-xs"
            >
              <IconRocket size={15} />
              Custom Git deploy
            </Link>
          </div>
        }
      />

      {catalog ? (
        <div className="flex flex-wrap items-center gap-2">
          <Badge tone={catalog.signature_verified ? "success" : "warning"}>
            <IconShieldCheck size={13} />
            {catalog.signature_verified
              ? "Ed25519 signature verified"
              : "Unverified catalog"}
          </Badge>
          <Badge tone={catalog.source === "synced" ? "info" : "neutral"}>
            {catalog.source === "synced"
              ? "Synced snapshot"
              : "Offline embedded snapshot"}
          </Badge>
          <Badge tone="neutral">Catalog v{catalog.catalog_version}</Badge>
          <span className="text-fg-muted text-xs">
            Generated {formatDateTime(catalog.generated_at)}
          </span>
        </div>
      ) : null}

      {lastSync?.fallback_reason ? (
        <Alert tone="info" title="Sync fell back to verified snapshot">
          {lastSync.fallback_reason}
        </Alert>
      ) : null}

      <CatalogToolbar
        value={query}
        onChange={setQuery}
        onRefresh={() => void catalogQuery.refetch()}
        refreshing={catalogQuery.isFetching}
        placeholder="Search templates by name, binding, or language"
        actions={
          <label className="text-fg-secondary flex items-center gap-2 text-xs font-medium">
            <Switch
              checked={compatibleOnly}
              aria-label="Show compatible templates only"
              onCheckedChange={setCompatibleOnly}
            />
            <span>Compatible only</span>
          </label>
        }
      />

      {categories.length > 1 ? (
        <div
          role="tablist"
          aria-label="Template categories"
          className="flex flex-wrap items-center gap-1.5"
        >
          {categories.map((entry) => {
            const active = category.toLowerCase() === entry.toLowerCase();
            return (
              <Button
                key={entry}
                variant={active ? "primary" : "secondary"}
                size="sm"
                role="tab"
                aria-selected={active}
                onClick={() => setCategory(entry)}
              >
                {entry === "all" ? "All categories" : entry}
              </Button>
            );
          })}
        </div>
      ) : null}

      {catalogQuery.isLoading ? (
        <LoadingState rows={4} />
      ) : catalogQuery.error ? (
        <ErrorState
          title="Unable to load template catalog"
          error={catalogQuery.error}
          onRetry={() => void catalogQuery.refetch()}
        />
      ) : visibleTemplates.length === 0 ? (
        <EmptyState
          icon={<IconTemplate size={26} />}
          title="No matching templates"
          description="Try clearing your search query, choosing All categories, or disabling the compatible-only filter."
        />
      ) : (
        <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
          {visibleTemplates.map((template) => {
            const summary =
              locale === "zh" ? template.summary_zh : template.summary_en;
            return (
              <Card key={template.id} className="flex flex-col justify-between">
                <div>
                  <CardHeader>
                    <div className="min-w-0">
                      <CardTitle className="truncate">
                        {template.name}
                      </CardTitle>
                      <CardDescription className="font-mono">
                        {template.id}
                      </CardDescription>
                    </div>
                    <Badge tone={template.compatible ? "success" : "warning"}>
                      {template.compatible ? "Compatible" : "Missing caps"}
                    </Badge>
                  </CardHeader>
                  <CardContent className="grid gap-3">
                    <p className="text-fg-secondary text-sm leading-relaxed">
                      {summary}
                    </p>
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge tone="accent">{template.category}</Badge>
                      <Badge tone="neutral">{template.language}</Badge>
                      <Badge tone="neutral">{template.license}</Badge>
                      {template.has_d1_migrations ? (
                        <Badge tone="warning">
                          <IconDatabase size={12} />
                          D1 migrations
                        </Badge>
                      ) : null}
                    </div>
                    {template.bindings.length > 0 ? (
                      <div className="flex flex-wrap items-center gap-1.5 text-xs">
                        <span className="text-fg-muted">Bindings:</span>
                        {template.bindings.map((binding) => (
                          <code
                            key={`${binding.kind}-${binding.name}`}
                            className="bg-subtle text-fg rounded px-1.5 py-0.5 font-mono text-[0.9em]"
                          >
                            {binding.kind}:{binding.name}
                          </code>
                        ))}
                      </div>
                    ) : null}
                    {!template.compatible &&
                    template.missing_capabilities.length > 0 ? (
                      <div className="text-warning flex items-start gap-1.5 text-xs">
                        <IconAlertTriangle
                          size={14}
                          className="mt-0.5 shrink-0"
                        />
                        <span>
                          Missing: {template.missing_capabilities.join(", ")}
                        </span>
                      </div>
                    ) : null}
                  </CardContent>
                </div>
                <CardFooter>
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => setInspected(template)}
                  >
                    Inspect
                  </Button>
                  <Link
                    to="/deploy"
                    search={{ template: template.id }}
                    className="bg-accent hover:bg-accent-hover inline-flex h-8 items-center gap-1.5 rounded-md px-3 text-xs font-medium text-white shadow-xs"
                  >
                    <IconRocket size={14} />
                    Deploy template
                  </Link>
                </CardFooter>
              </Card>
            );
          })}
        </div>
      )}

      <Dialog
        open={inspected !== null}
        onOpenChange={(open) => {
          if (!open) setInspected(null);
        }}
        size="lg"
        title={inspected?.name ?? "Template details"}
        description={
          inspected
            ? locale === "zh"
              ? inspected.summary_zh
              : inspected.summary_en
            : undefined
        }
        footer={
          inspected ? (
            <>
              <Button variant="secondary" onClick={() => setInspected(null)}>
                Close
              </Button>
              <Link
                to="/deploy"
                search={{ template: inspected.id }}
                className="bg-accent hover:bg-accent-hover inline-flex h-9 items-center gap-2 rounded-lg px-3.5 text-sm font-medium text-white shadow-xs"
              >
                <IconRocket size={15} />
                Open in Deploy wizard
              </Link>
            </>
          ) : undefined
        }
      >
        {inspected ? (
          <div className="grid gap-5">
            <DefinitionList
              items={[
                {
                  label: "Template ID",
                  value: (
                    <code className="font-mono text-[0.9em]">
                      {inspected.id}
                    </code>
                  ),
                },
                {
                  label: "Source repository",
                  value: (
                    <a
                      href={inspected.source_url}
                      target="_blank"
                      rel="noreferrer"
                      className="text-link inline-flex items-center gap-1 hover:underline"
                    >
                      <span className="break-all">{inspected.source_url}</span>
                      <IconExternalLink size={13} className="shrink-0" />
                    </a>
                  ),
                },
                {
                  label: "Pinned commit",
                  value: (
                    <code className="font-mono text-[0.9em]">
                      {shortId(inspected.commit_oid, 10, 6)}
                    </code>
                  ),
                },
                {
                  label: "Subdirectory",
                  value: inspected.subdir || "(repository root)",
                },
                {
                  label: "License / Min ocd",
                  value: `${inspected.license} · ocd ≥ ${inspected.min_ocd_version}`,
                },
                {
                  label: "Build mode",
                  value: inspected.build_mode,
                },
              ]}
            />

            {!inspected.compatible &&
            inspected.missing_capabilities.length > 0 ? (
              <Alert tone="warning" title="Missing instance capabilities">
                This instance is missing:{" "}
                {inspected.missing_capabilities.join(", ")}. You can still open
                the Deploy wizard to review blockers or copy the CLI command.
              </Alert>
            ) : null}

            {inspected.bindings.length > 0 ? (
              <div className="grid gap-2">
                <h3 className="text-fg text-sm font-semibold">
                  Declared bindings
                </h3>
                <Card className="overflow-hidden">
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>Binding name</TableHead>
                        <TableHead>Kind</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {inspected.bindings.map((binding) => (
                        <TableRow key={`${binding.kind}-${binding.name}`}>
                          <TableCell className="font-mono text-xs">
                            {binding.name}
                          </TableCell>
                          <TableCell>
                            <Badge tone="neutral">{binding.kind}</Badge>
                          </TableCell>
                        </TableRow>
                      ))}
                    </TableBody>
                  </Table>
                </Card>
              </div>
            ) : null}

            {inspected.variables.length > 0 ? (
              <div className="grid gap-2">
                <h3 className="text-fg text-sm font-semibold">
                  Variables &amp; secrets
                </h3>
                <Card className="overflow-hidden">
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>Name</TableHead>
                        <TableHead>Type</TableHead>
                        <TableHead>Required</TableHead>
                        <TableHead>Description</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {inspected.variables.map((variable) => (
                        <TableRow key={variable.name}>
                          <TableCell className="font-mono text-xs">
                            {variable.name}
                          </TableCell>
                          <TableCell>
                            <Badge
                              tone={
                                variable.kind === "secret_text"
                                  ? "warning"
                                  : "neutral"
                              }
                            >
                              {variable.kind}
                            </Badge>
                          </TableCell>
                          <TableCell>
                            {variable.required ? "Required" : "Optional"}
                          </TableCell>
                          <TableCell className="text-fg-muted text-xs">
                            {variable.description}
                          </TableCell>
                        </TableRow>
                      ))}
                    </TableBody>
                  </Table>
                </Card>
              </div>
            ) : null}

            <div className="grid gap-1.5">
              <div className="text-fg text-xs font-medium">CLI shortcut</div>
              <CodeViewer
                code={buildFallbackCliCommand({ templateId: inspected.id })}
                language="bash"
                copy
              />
            </div>
          </div>
        ) : null}
      </Dialog>
    </div>
  );
}
