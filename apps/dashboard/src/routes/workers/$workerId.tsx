import {
  IconArrowRight,
  IconCircleCheck,
  IconExternalLink,
  IconPlayerPlay,
  IconPlayerStop,
  IconPlus,
  IconStack2,
  IconTrash,
  IconWorld,
} from "@tabler/icons-react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useMemo, useState, type FormEvent } from "react";
import type { PublicOriginRequest, WorkerEndpoint } from "@open-compute/sdk";
import { ProductIcon } from "../../components/product-icon";
import { Alert } from "../../components/ui/alert";
import { Badge, type BadgeTone } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { Dialog } from "../../components/ui/dialog";
import {
  ErrorState,
  PageHeader,
  Section,
} from "../../components/ui/empty-state";
import { Input, SearchInput } from "../../components/ui/input";
import { Select } from "../../components/ui/select";
import { LoadingState } from "../../components/ui/spinner";
import { Switch } from "../../components/ui/switch";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { Tabs } from "../../components/ui/tabs";
import { WorkerBindingEditor } from "../../components/workers/binding-editor";
import { WorkerQueueTriggers } from "../../components/workers/queue-triggers";
import { WorkerVariableEditor } from "../../components/workers/variable-editor";
import { WorkerVersionHistory } from "../../components/workers/version-history";
import { currentEpochMs, normalizeRfc3339 } from "../../lib/format";
import {
  clearLiveTailRows,
  selectLiveTailWorker,
  startLiveTail,
  stopLiveTail,
  useLiveTail,
  type LiveLogRow,
  type LiveTailStatus,
} from "../../lib/live-tail-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys, workerDeploymentsQuery } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { selectPrimaryEndpointUrl } from "../../lib/worker-bindings";

type WorkerDetailTab =
  "overview" | "deployments" | "observability" | "settings";
type DeleteTarget = { kind: "worker" | "deployment" | "secret"; id: string };
type PublicTransport = PublicOriginRequest["transport"];

export const Route = createFileRoute("/workers/$workerId")({
  validateSearch: (
    search: Record<string, unknown>,
  ): { tab?: WorkerDetailTab } =>
    search.tab === "deployments" ||
    search.tab === "observability" ||
    search.tab === "settings"
      ? { tab: search.tab }
      : {},
  loader: ({ context, params }) => {
    const { client, instanceId } = context.auth;
    if (!client || !instanceId) return;
    return context.queryClient.ensureQueryData(
      workerDeploymentsQuery(client, instanceId, params.workerId),
    );
  },
  component: WorkerDetailPage,
});

function endpointTitle(endpoint: WorkerEndpoint): string {
  if (endpoint.kind === "local_origin") return "Local origin";
  return endpoint.transport === "external_proxy"
    ? "Public origin (external proxy)"
    : "Public origin";
}

const liveTailTone: Record<LiveTailStatus, BadgeTone> = {
  idle: "neutral",
  connecting: "info",
  live: "success",
  reconnecting: "warning",
  disconnected: "warning",
  error: "danger",
};

const transportLabels: Record<PublicTransport, string> = {
  managed_gateway: "Managed Gateway",
  external_proxy: "External proxy / operator-managed TLS",
};

function WorkerDetailPage() {
  const { workerId } = Route.useParams();
  const { tab = "overview" } = Route.useSearch();
  const navigate = useNavigate();
  const { client, instanceId } = useAuth();
  const feedback = useMutationFeedback();
  const liveTail = useLiveTail();
  const enabled = client !== null && instanceId !== null;

  const [liveFilter, setLiveFilter] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<DeleteTarget | null>(null);
  const [cronDialogOpen, setCronDialogOpen] = useState(false);
  const [cronDraft, setCronDraft] = useState("");
  const [publicTransport, setPublicTransport] =
    useState<PublicTransport>("managed_gateway");
  const [publicDraft, setPublicDraft] = useState(workerId);

  const setTab = (next: WorkerDetailTab) =>
    void navigate({
      to: "/workers/$workerId",
      params: { workerId },
      search: next === "overview" ? {} : { tab: next },
    });

  useEffect(() => {
    selectLiveTailWorker(instanceId, workerId);
    return () => {
      stopLiveTail();
    };
  }, [instanceId, workerId]);

  const deployments = useQuery(
    workerDeploymentsQuery(client, instanceId, workerId),
  );
  const versions = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "versions"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.versions.list(
        workerId,
        { account_id: instanceId!, deployable: true },
        { signal },
      ),
    enabled: enabled && tab === "deployments",
    staleTime: 0,
  });
  const endpoints = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "endpoints"),
    queryFn: ({ signal }) =>
      client!.openCompute.workers.endpoints(instanceId!, workerId, { signal }),
    enabled,
  });
  const publicOrigin = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "public-origin"),
    queryFn: ({ signal }) =>
      client!.openCompute.workers.publicOrigin.get(instanceId!, workerId, {
        signal,
      }),
    enabled,
  });
  const queueConsumers = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "queue-consumers"),
    queryFn: ({ signal }) =>
      client!.openCompute.workers.queueConsumers(instanceId!, workerId, {
        signal,
      }),
    enabled,
  });
  const versionSettings = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "version-settings"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.scriptAndVersionSettings.get(
        workerId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled,
  });
  const settings = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "settings"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.settings.get(
        workerId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && (tab === "overview" || tab === "settings"),
  });
  const secrets = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "secrets"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.secrets.list(
        workerId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && tab === "settings",
  });
  const schedules = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "schedules"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.schedules.get(
        workerId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && tab === "settings",
  });
  const logs = useQuery({
    queryKey: queryKeys.workers(instanceId, workerId, "logs"),
    queryFn: ({ signal }) => {
      const to = currentEpochMs();
      return client!.workers.observability.telemetry.query(
        {
          account_id: instanceId!,
          queryId: `dashboard-${workerId}`,
          timeframe: { from: to - 3_600_000, to },
          view: "events",
          limit: 100,
          parameters: {
            datasets: ["cloudflare-workers"],
            filters: [
              {
                kind: "filter",
                key: "$workers.scriptName",
                operation: "eq",
                type: "string",
                value: workerId,
              },
            ],
          },
        },
        { signal },
      );
    },
    enabled: enabled && tab === "observability",
    refetchInterval: 10_000,
  });

  const promote = useMutation({
    mutationFn: ({
      versionId,
      message,
    }: {
      versionId: string;
      message: string;
    }) =>
      client!.workers.scripts.deployments.create(workerId, {
        account_id: instanceId!,
        strategy: "percentage",
        versions: [{ version_id: versionId, percentage: 100 }],
        ...(message.trim()
          ? { annotations: { "workers/message": message.trim() } }
          : {}),
      }),
    onSuccess: async () => {
      await Promise.all([deployments.refetch(), versions.refetch()]);
      feedback.success("Version promoted.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to promote the version."),
  });

  const saveOrigin = useMutation({
    mutationFn: (input: PublicOriginRequest | null) =>
      input === null
        ? client!.openCompute.workers.publicOrigin.delete(instanceId!, workerId)
        : client!.openCompute.workers.publicOrigin.set(
            instanceId!,
            workerId,
            input,
          ),
    onSuccess: async () => {
      await Promise.all([publicOrigin.refetch(), endpoints.refetch()]);
      feedback.success("Public origin updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to save public origin."),
  });

  const toggleObservability = useMutation({
    mutationFn: (value: boolean) =>
      client!.workers.scripts.settings.edit(workerId, {
        account_id: instanceId!,
        observability: {
          enabled: value,
          logs: { enabled: value, invocation_logs: value, persist: value },
        },
      }),
    onSuccess: async () => {
      await settings.refetch();
      feedback.success("Observability settings updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update observability."),
  });

  async function saveSecret({ name, value }: { name: string; value: string }) {
    try {
      await client!.workers.scripts.secrets.update(workerId, {
        account_id: instanceId!,
        name,
        text: value,
        type: "secret_text",
      });
    } catch (error) {
      feedback.failure(error, "Unable to save secret.");
      throw error;
    }
    await secrets.refetch();
    feedback.success("Secret saved.");
  }

  async function updateSchedules(items: string[]) {
    try {
      await client!.workers.scripts.schedules.update(workerId, {
        account_id: instanceId!,
        body: items.map((cron) => ({ cron })),
      });
    } catch (error) {
      feedback.failure(error, "Unable to update schedules.");
      throw error;
    }
    await schedules.refetch();
    feedback.success("Schedules updated.");
  }

  async function handleAddCron(event: FormEvent) {
    event.preventDefault();
    const trimmed = cronDraft.trim();
    if (!trimmed) return;
    await updateSchedules([
      ...(schedules.data?.schedules.map((item) => item.cron) ?? []),
      trimmed,
    ]);
    setCronDraft("");
    setCronDialogOpen(false);
  }

  const filteredLiveRows = useMemo(() => {
    const query = liveFilter.trim().toLowerCase();
    if (!query) return liveTail.rows;
    return liveTail.rows.filter((row) =>
      `${row.level} ${row.source}`.toLowerCase().includes(query),
    );
  }, [liveFilter, liveTail.rows]);

  const activeDeployment = deployments.data?.deployments[0];
  const primaryUrl = selectPrimaryEndpointUrl(endpoints.data);
  const loading =
    deployments.isLoading ||
    endpoints.isLoading ||
    queueConsumers.isLoading ||
    versionSettings.isLoading ||
    (tab === "overview" && settings.isLoading);
  const loadError =
    deployments.error ??
    endpoints.error ??
    queueConsumers.error ??
    versionSettings.error ??
    (tab === "overview" ? settings.error : null);

  return (
    <div className="grid gap-6">
      <PageHeader
        title={workerId}
        description="Worker service"
        actions={
          <>
            <Button
              variant="secondary"
              disabled={!primaryUrl}
              onClick={() =>
                primaryUrl &&
                window.open(primaryUrl, "_blank", "noopener,noreferrer")
              }
            >
              <IconExternalLink size={15} />
              Visit
            </Button>
            <Button
              variant="danger"
              onClick={() => setDeleteTarget({ kind: "worker", id: workerId })}
            >
              <IconTrash size={15} />
              Delete
            </Button>
          </>
        }
      />

      <Tabs
        items={[
          { value: "overview", label: "Overview" },
          { value: "deployments", label: "Deployments" },
          { value: "observability", label: "Observability" },
          { value: "settings", label: "Settings" },
        ]}
        value={tab}
        onValueChange={(next) => setTab(next as WorkerDetailTab)}
      />

      {loading ? (
        <LoadingState rows={4} />
      ) : loadError ? (
        <ErrorState error={loadError} />
      ) : tab === "overview" ? (
        <div className="grid gap-5">
          <Card>
            <CardContent className="flex flex-wrap items-center justify-between gap-3 py-3.5">
              <div className="flex min-w-0 items-center gap-2">
                <IconWorld size={17} className="text-fg-muted shrink-0" />
                {primaryUrl ? (
                  <a
                    href={primaryUrl}
                    target="_blank"
                    rel="noreferrer"
                    className="text-link truncate font-medium hover:underline"
                  >
                    {primaryUrl}
                  </a>
                ) : (
                  <span className="text-fg-muted">No reachable endpoint</span>
                )}
              </div>
              <Badge tone={activeDeployment ? "success" : "neutral"}>
                {activeDeployment
                  ? `Active deployment ${activeDeployment.id.slice(0, 8)}`
                  : "Not deployed"}
              </Badge>
            </CardContent>
          </Card>

          <div className="border-line bg-subtle/60 grid items-center gap-4 rounded-xl border p-5 lg:grid-cols-5">
            <div className="grid gap-2">
              <div className="border-line bg-surface flex items-center justify-between rounded-lg border px-3.5 py-2.5">
                <span className="text-fg flex items-center gap-2 text-sm">
                  <IconWorld size={15} className="text-fg-muted" /> Endpoints
                </span>
                <Badge>{endpoints.data?.length ?? 0}</Badge>
              </div>
              <div className="border-line bg-surface flex items-center justify-between rounded-lg border px-3.5 py-2.5">
                <span className="text-fg flex items-center gap-2 text-sm">
                  <ProductIcon
                    product="Queues"
                    size={15}
                    className="text-fg-muted"
                  />{" "}
                  Queues
                </span>
                <Badge>{queueConsumers.data?.length ?? 0}</Badge>
              </div>
            </div>

            <IconArrowRight
              size={18}
              className="text-fg-muted mx-auto hidden lg:block"
            />

            <Card>
              <CardContent className="grid gap-3">
                <div className="text-fg flex items-center gap-2 font-semibold">
                  <ProductIcon product="Workers" size={17} />
                  <span className="truncate">{workerId}</span>
                  <span
                    className={`ml-auto size-2 shrink-0 rounded-full ${activeDeployment ? "bg-success" : "bg-fg-muted"}`}
                    title={activeDeployment ? "Deployed" : "Not deployed"}
                  />
                </div>
                <div className="grid gap-1.5 text-xs">
                  <div className="flex items-center justify-between">
                    <span className="text-fg-muted">Workers Logs</span>
                    <span className="text-fg inline-flex items-center gap-1">
                      {settings.data?.observability?.logs?.enabled ? (
                        <IconCircleCheck size={13} className="text-success" />
                      ) : null}
                      {settings.data?.observability?.logs?.enabled === undefined
                        ? "Not configured"
                        : settings.data.observability.logs.enabled
                          ? "Enabled"
                          : "Disabled"}
                    </span>
                  </div>
                  <div className="flex items-center justify-between">
                    <span className="text-fg-muted">Bindings</span>
                    <button
                      type="button"
                      onClick={() => setTab("settings")}
                      className="text-link cursor-pointer hover:underline"
                    >
                      View {versionSettings.data?.bindings?.length ?? 0}
                    </button>
                  </div>
                </div>
              </CardContent>
            </Card>

            <IconArrowRight
              size={18}
              className="text-fg-muted mx-auto hidden lg:block"
            />

            <Card className="overflow-hidden">
              <div className="border-line text-fg flex items-center justify-between border-b px-3.5 py-2.5 text-xs font-semibold">
                <span className="inline-flex items-center gap-1.5">
                  <IconStack2 size={14} /> Bindings
                </span>
                <Badge>{versionSettings.data?.bindings?.length ?? 0}</Badge>
              </div>
              {(versionSettings.data?.bindings?.length ?? 0) > 0 ? (
                <div className="divide-line divide-y text-xs">
                  {(versionSettings.data?.bindings ?? [])
                    .slice(0, 3)
                    .map((binding, index) => (
                      <div
                        key={`${binding.name}-${index}`}
                        className="flex justify-between gap-2 px-3.5 py-2"
                      >
                        <span className="text-fg truncate font-mono">
                          {binding.name ?? binding.type}
                        </span>
                        <span className="text-fg-muted truncate">
                          {binding.type}
                        </span>
                      </div>
                    ))}
                  {(versionSettings.data?.bindings?.length ?? 0) > 3 ? (
                    <button
                      type="button"
                      onClick={() => setTab("settings")}
                      className="text-link w-full cursor-pointer px-3.5 py-2 text-left hover:underline"
                    >
                      View all bindings
                    </button>
                  ) : null}
                </div>
              ) : (
                <p className="text-fg-muted px-3.5 py-4 text-xs">
                  No bindings configured.
                </p>
              )}
            </Card>
          </div>

          <div className="grid items-start gap-5 xl:grid-cols-3">
            <div className="grid gap-5 xl:col-span-2">
              <Section title="Deployments">
                <Card className="divide-line divide-y">
                  {(deployments.data?.deployments ?? []).length > 0 ? (
                    (deployments.data?.deployments ?? [])
                      .slice(0, 1)
                      .map((item) => (
                        <div
                          key={item.id}
                          className="flex flex-wrap items-center justify-between gap-3 px-4 py-3"
                        >
                          <div>
                            <code className="text-fg font-mono text-xs">
                              {item.id.slice(0, 8)}
                            </code>
                            <p className="text-fg-muted mt-0.5 text-xs">
                              {item.created_on}
                            </p>
                          </div>
                          <Button
                            variant="secondary"
                            size="sm"
                            onClick={() => setTab("deployments")}
                          >
                            View all
                          </Button>
                        </div>
                      ))
                  ) : (
                    <p className="text-fg-muted px-4 py-4 text-sm">
                      No deployments found.
                    </p>
                  )}
                </Card>
              </Section>

              <Section title="Queue consumers">
                <Card className="divide-line divide-y">
                  {(queueConsumers.data ?? []).length > 0 ? (
                    (queueConsumers.data ?? []).map((consumer) => (
                      <div
                        key={consumer.consumer_id}
                        className="px-4 py-3 text-sm"
                      >
                        <div className="text-fg font-medium">
                          {consumer.queue_name}
                        </div>
                        <p className="text-fg-muted mt-0.5 text-xs">
                          Batch {consumer.settings.batch_size} ·{" "}
                          {consumer.settings.max_retries} retries
                        </p>
                      </div>
                    ))
                  ) : (
                    <p className="text-fg-muted px-4 py-4 text-sm">
                      No Queues currently deliver to this Worker.
                    </p>
                  )}
                </Card>
              </Section>
            </div>

            <Section title="Domains and routes">
              <Card className="divide-line divide-y">
                {(endpoints.data ?? []).length > 0 ? (
                  (endpoints.data ?? []).map((endpoint) => (
                    <div key={endpoint.id} className="px-4 py-3 text-sm">
                      <div className="text-fg font-medium">
                        {endpointTitle(endpoint)}
                      </div>
                      <a
                        href={endpoint.url}
                        target="_blank"
                        rel="noreferrer"
                        className="text-link mt-0.5 block text-xs break-all hover:underline"
                      >
                        {endpoint.url}
                      </a>
                    </div>
                  ))
                ) : (
                  <p className="text-fg-muted px-4 py-4 text-sm">
                    No Worker endpoints are reachable.
                  </p>
                )}
              </Card>
            </Section>
          </div>
        </div>
      ) : tab === "deployments" ? (
        <div className="grid gap-6">
          <Section
            title="Deployments"
            description="The first deployment is actively serving traffic."
          >
            <Card className="divide-line divide-y">
              {(deployments.data?.deployments ?? []).length > 0 ? (
                (deployments.data?.deployments ?? []).map((item, index) => (
                  <div
                    key={item.id}
                    className="flex flex-wrap items-center justify-between gap-3 px-4 py-3"
                  >
                    <div className="min-w-0">
                      <code className="text-fg font-mono text-xs">
                        {item.id}
                      </code>
                      <p className="text-fg-muted mt-0.5 text-xs">
                        {item.created_on} ·{" "}
                        {item.versions
                          .map(
                            (version) =>
                              `${version.percentage}% ${version.version_id.slice(0, 8)}`,
                          )
                          .join(", ")}
                      </p>
                    </div>
                    <div className="flex items-center gap-2">
                      {index === 0 ? (
                        <Badge tone="success">Active</Badge>
                      ) : (
                        <>
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={promote.isPending}
                            onClick={() => {
                              const versionId = item.versions[0]?.version_id;
                              if (versionId) {
                                promote.mutate({
                                  versionId,
                                  message: `Promote ${versionId.slice(0, 8)}`,
                                });
                              }
                            }}
                          >
                            <IconPlayerPlay size={14} /> Promote
                          </Button>
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Delete deployment ${item.id}`}
                            onClick={() =>
                              setDeleteTarget({
                                kind: "deployment",
                                id: item.id,
                              })
                            }
                          >
                            <IconTrash size={15} />
                          </Button>
                        </>
                      )}
                    </div>
                  </div>
                ))
              ) : (
                <p className="text-fg-muted px-4 py-4 text-sm">
                  No deployments found.
                </p>
              )}
            </Card>
          </Section>

          {versions.isLoading ? (
            <LoadingState rows={3} />
          ) : versions.error ? (
            <ErrorState error={versions.error} />
          ) : (
            <WorkerVersionHistory
              versions={(versions.data?.result.items ?? [])
                .filter((version) => Boolean(version.id))
                .map((version, index) => ({
                  id: version.id!,
                  createdOn: version.metadata?.created_on ?? "",
                  ...(index === 0 &&
                  versionSettings.data?.annotations?.["workers/message"]
                    ? {
                        message:
                          versionSettings.data.annotations["workers/message"],
                      }
                    : {}),
                }))}
              activeVersionId={
                activeDeployment?.versions[0]?.version_id ?? null
              }
              pending={promote.isPending}
              onPromote={(versionId, message) =>
                promote.mutateAsync({ versionId, message }).then(() => {})
              }
            />
          )}
        </div>
      ) : tab === "observability" ? (
        <div className="grid gap-6">
          <Section
            title="Live Tail"
            description="Stream real-time Worker events over WebSocket (bounded to the latest 100 events)."
          >
            <Card>
              <CardContent className="grid gap-4">
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <div className="flex items-center gap-2">
                    <span className="text-fg text-sm font-medium">Status:</span>
                    <Badge tone={liveTailTone[liveTail.status]}>
                      {liveTail.status}
                    </Badge>
                    <span className="text-fg-muted text-xs">
                      ({liveTail.rows.length}/100 rows)
                    </span>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <SearchInput
                      aria-label="Filter Live Tail events"
                      placeholder="Filter live events"
                      value={liveFilter}
                      onChange={setLiveFilter}
                      className="w-52"
                    />
                    {liveTail.rows.length > 0 ? (
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={clearLiveTailRows}
                      >
                        Clear
                      </Button>
                    ) : null}
                    <Button
                      variant={liveTail.enabled ? "secondary" : "primary"}
                      onClick={() => {
                        if (liveTail.enabled) {
                          stopLiveTail();
                        } else if (client && instanceId) {
                          startLiveTail(client, instanceId, workerId);
                        }
                      }}
                    >
                      {liveTail.enabled ? (
                        <>
                          <IconPlayerStop size={15} /> Stop Live Tail
                        </>
                      ) : (
                        <>
                          <IconPlayerPlay size={15} /> Start Live Tail
                        </>
                      )}
                    </Button>
                  </div>
                </div>

                {liveTail.error ? (
                  <Alert
                    tone={
                      liveTail.status === "reconnecting" ? "warning" : "danger"
                    }
                  >
                    {liveTail.error}
                  </Alert>
                ) : null}

                <LogEventTable
                  rows={filteredLiveRows}
                  empty={
                    liveFilter
                      ? "No live events match this filter."
                      : "Start Live Tail to stream events."
                  }
                />
              </CardContent>
            </Card>
          </Section>

          <Section
            title="Workers Logs"
            description="Persisted events from the last hour."
          >
            {logs.isLoading ? (
              <LoadingState rows={3} />
            ) : logs.error ? (
              <ErrorState error={logs.error} />
            ) : (
              <Card>
                <CardContent>
                  <LogEventTable
                    rows={(logs.data?.events?.events ?? []).map(
                      (event, index) => ({
                        id: event.$metadata.id ?? `${event.timestamp}-${index}`,
                        timestamp: normalizeRfc3339(event.timestamp) ?? "—",
                        level:
                          event.$metadata.level ??
                          event.$metadata.type ??
                          "event",
                        source:
                          typeof event.source === "string"
                            ? event.source
                            : (JSON.stringify(event.source) ?? "null"),
                      }),
                    )}
                    empty="No events in this time range."
                  />
                </CardContent>
              </Card>
            )}
          </Section>
        </div>
      ) : (
        <div className="grid gap-8">
          <Section title="Runtime variables and secrets">
            {secrets.isLoading ? (
              <LoadingState rows={2} />
            ) : secrets.error ? (
              <ErrorState error={secrets.error} />
            ) : (
              <WorkerVariableEditor
                workerId={workerId}
                bindings={versionSettings.data?.bindings ?? []}
                secrets={secrets.data?.result ?? []}
                onSaveSecret={saveSecret}
                onDeleteSecret={(name) =>
                  setDeleteTarget({ kind: "secret", id: name })
                }
              />
            )}
          </Section>

          <Section title="Bindings">
            <WorkerBindingEditor
              workerId={workerId}
              bindings={versionSettings.data?.bindings ?? []}
              secretNames={(secrets.data?.result ?? []).map(
                (item) => item.name,
              )}
            />
          </Section>

          <Section title="Observability">
            <Card>
              <CardContent className="flex items-center justify-between py-3.5">
                <span className="text-fg font-medium">Workers Logs</span>
                <Switch
                  aria-label="Workers Logs"
                  checked={settings.data?.observability?.enabled !== false}
                  disabled={settings.isLoading || toggleObservability.isPending}
                  onCheckedChange={(value) => toggleObservability.mutate(value)}
                />
              </CardContent>
            </Card>
          </Section>

          <Section title="Runtime">
            <Card className="divide-line divide-y">
              <div className="flex items-center justify-between px-4 py-3">
                <span className="text-fg font-medium">Compatibility date</span>
                <span className="text-fg-muted text-sm">
                  {versionSettings.data?.compatibility_date ?? "—"}
                </span>
              </div>
              <div className="flex items-center justify-between px-4 py-3">
                <span className="text-fg font-medium">Compatibility flags</span>
                <span className="text-fg-muted text-sm">
                  {versionSettings.data?.compatibility_flags?.length
                    ? versionSettings.data.compatibility_flags.join(", ")
                    : "None"}
                </span>
              </div>
            </Card>
          </Section>

          <Section title="Trigger events">
            <Card className="overflow-hidden">
              <CardHeader>
                <CardTitle>Cron triggers</CardTitle>
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => {
                    setCronDraft("");
                    setCronDialogOpen(true);
                  }}
                >
                  <IconPlus size={14} /> Add
                </Button>
              </CardHeader>
              <CardContent className="grid gap-2">
                {(schedules.data?.schedules ?? []).length > 0 ? (
                  (schedules.data?.schedules ?? []).map((item) => (
                    <div
                      key={item.cron}
                      className="bg-subtle flex items-center justify-between rounded-lg px-3 py-2"
                    >
                      <code className="text-fg font-mono text-xs">
                        {item.cron}
                      </code>
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Delete ${item.cron}`}
                        onClick={() =>
                          void updateSchedules(
                            (schedules.data?.schedules ?? [])
                              .filter((entry) => entry.cron !== item.cron)
                              .map((entry) => entry.cron),
                          )
                        }
                      >
                        <IconTrash size={15} />
                      </Button>
                    </div>
                  ))
                ) : (
                  <p className="text-fg-muted text-sm">
                    No cron triggers configured.
                  </p>
                )}
              </CardContent>
            </Card>

            <WorkerQueueTriggers
              workerId={workerId}
              consumers={queueConsumers.data ?? []}
            />
          </Section>

          <Section title="General">
            <Card className="divide-line divide-y">
              <div className="flex items-center justify-between px-4 py-3">
                <span className="text-fg font-medium">Name</span>
                <code className="text-fg font-mono text-xs">{workerId}</code>
              </div>
              <div className="flex items-center justify-between px-4 py-3">
                <span className="text-fg font-medium">CPU time limit</span>
                <span className="text-fg-muted text-sm">
                  {versionSettings.data?.limits?.cpu_ms === undefined
                    ? "—"
                    : `${versionSettings.data.limits.cpu_ms} ms`}
                </span>
              </div>
            </Card>

            <Card className="overflow-hidden">
              <CardHeader>
                <CardTitle>Public origin</CardTitle>
              </CardHeader>
              {publicOrigin.data ? (
                <div className="border-line space-y-1 border-b px-4 py-3">
                  <a
                    href={`${publicOrigin.data.origin}/`}
                    target="_blank"
                    rel="noreferrer"
                    className="text-link font-medium break-all hover:underline"
                  >
                    {publicOrigin.data.origin}
                  </a>
                  <p className="text-fg-muted text-xs">
                    {transportLabels[publicOrigin.data.transport]} ·{" "}
                    {publicOrigin.data.ingress_available
                      ? "OCD ingress available"
                      : "OCD ingress unavailable"}
                  </p>
                </div>
              ) : null}
              <CardContent className="grid gap-3">
                <div className="flex flex-wrap items-end gap-2">
                  <Select
                    label="Transport"
                    value={publicTransport}
                    options={[
                      { label: "Managed Gateway", value: "managed_gateway" },
                      { label: "External proxy", value: "external_proxy" },
                    ]}
                    onValueChange={(value) => {
                      const next = value as PublicTransport;
                      setPublicTransport(next);
                      setPublicDraft(
                        next === "managed_gateway" ? workerId : "https://",
                      );
                    }}
                  />
                  <div className="min-w-48 flex-1">
                    <Input
                      label={
                        publicTransport === "managed_gateway"
                          ? "Public name"
                          : "Origin"
                      }
                      placeholder={
                        publicTransport === "managed_gateway"
                          ? workerId
                          : "https://app.example.com"
                      }
                      value={publicDraft}
                      onChange={(event) => setPublicDraft(event.target.value)}
                    />
                  </div>
                  <Button
                    variant="primary"
                    disabled={!publicDraft.trim() || saveOrigin.isPending}
                    onClick={() =>
                      saveOrigin.mutate(
                        publicTransport === "managed_gateway"
                          ? {
                              transport: publicTransport,
                              name: publicDraft.trim(),
                            }
                          : {
                              transport: publicTransport,
                              origin: publicDraft.trim(),
                            },
                      )
                    }
                  >
                    Save
                  </Button>
                  {publicOrigin.data ? (
                    <Button
                      variant="secondary"
                      disabled={saveOrigin.isPending}
                      onClick={() => saveOrigin.mutate(null)}
                    >
                      Disable
                    </Button>
                  ) : null}
                </div>
                {publicTransport === "external_proxy" ? (
                  <p className="text-fg-muted text-xs">
                    The operator must authorize this exact hostname for the
                    instance. The operator proxy owns TLS and certificates, and
                    the Worker sees the proxy address as the client IP.
                  </p>
                ) : null}
              </CardContent>
            </Card>
          </Section>

          <Section title="Danger zone">
            <Card>
              <CardContent className="flex items-center justify-between py-3.5">
                <span className="text-fg font-medium">Delete Worker</span>
                <Button
                  variant="danger"
                  onClick={() =>
                    setDeleteTarget({ kind: "worker", id: workerId })
                  }
                >
                  <IconTrash size={15} /> Delete
                </Button>
              </CardContent>
            </Card>
          </Section>
        </div>
      )}

      <Dialog
        open={cronDialogOpen}
        onOpenChange={setCronDialogOpen}
        size="sm"
        title="Add schedule"
        description="Enter a five-field cron expression."
      >
        <form className="grid gap-4" onSubmit={(e) => void handleAddCron(e)}>
          <Input
            label="Cron expression"
            placeholder="0 * * * *"
            value={cronDraft}
            onChange={(event) => setCronDraft(event.target.value)}
            autoFocus
            required
          />
          <div className="flex justify-end gap-2">
            <Button
              variant="secondary"
              onClick={() => setCronDialogOpen(false)}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              variant="primary"
              disabled={!cronDraft.trim()}
            >
              Add schedule
            </Button>
          </div>
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        tone="danger"
        title={`Delete ${deleteTarget?.id ?? ""}?`}
        description="This action cannot be undone."
        requireMatch={deleteTarget?.id ?? ""}
        requireMatchLabel="Resource name"
        confirmLabel="Delete"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            if (deleteTarget.kind === "worker") {
              await client.workers.scripts.delete(workerId, {
                account_id: instanceId,
              });
            } else if (deleteTarget.kind === "deployment") {
              await client.workers.scripts.deployments.delete(deleteTarget.id, {
                account_id: instanceId,
                script_name: workerId,
              });
            } else {
              await client.workers.scripts.secrets.delete(deleteTarget.id, {
                account_id: instanceId,
                script_name: workerId,
              });
            }
          } catch (error) {
            feedback.failure(error, "Unable to delete the resource.");
            throw error;
          }
          if (deleteTarget.kind === "worker") {
            feedback.success("Worker deleted.");
            await navigate({ to: "/workers" });
            return;
          }
          await (deleteTarget.kind === "deployment"
            ? deployments.refetch()
            : secrets.refetch());
          feedback.success(
            deleteTarget.kind === "secret"
              ? "Secret deleted."
              : "Deployment deleted.",
          );
        }}
      />
    </div>
  );
}

function LogEventTable({
  rows,
  empty,
}: {
  rows: readonly LiveLogRow[];
  empty: string;
}) {
  if (rows.length === 0) {
    return <p className="text-fg-muted py-6 text-center text-sm">{empty}</p>;
  }
  return (
    <div className="max-h-128 overflow-auto">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Timestamp</TableHead>
            <TableHead>Level</TableHead>
            <TableHead>Event</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.map((row) => (
            <TableRow key={row.id}>
              <TableCell className="text-fg-muted font-mono text-xs whitespace-nowrap">
                {row.timestamp}
              </TableCell>
              <TableCell>
                <Badge
                  tone={
                    row.level === "error"
                      ? "danger"
                      : row.level === "warn"
                        ? "warning"
                        : "info"
                  }
                >
                  {row.level}
                </Badge>
              </TableCell>
              <TableCell className="font-mono text-xs break-all">
                {row.source}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}
