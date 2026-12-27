import { IconPlayerPlay, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { AiSearchItemsSection } from "../-items";
import { AiSearchPlayground } from "../-playground";
import { Badge } from "../../../components/ui/badge";
import { Button } from "../../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  StatCard,
} from "../../../components/ui/card";
import { ConfirmDialog } from "../../../components/ui/confirm-dialog";
import { Dialog } from "../../../components/ui/dialog";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../../../components/ui/empty-state";
import { LoadingState } from "../../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../../components/ui/table";
import { Tabs } from "../../../components/ui/tabs";
import { formatDateTime } from "../../../lib/format";
import { createV4HttpError } from "../../../lib/management-client";
import { setDetailBreadcrumb } from "../../../lib/navigation-store";
import {
  createAuthHeaders,
  getInstanceGeneration,
  notifyUnauthorized,
  useAuth,
} from "../../../lib/operator-auth";
import { queryKeys } from "../../../lib/query-keys";
import { useMutationFeedback } from "../../../lib/toast-store";

type InstanceTab = "overview" | "playground" | "jobs" | "items" | "settings";

export const Route = createFileRoute("/ai-search/$namespaceName/$instanceId")({
  validateSearch: (search: Record<string, unknown>): { tab?: InstanceTab } => {
    const raw = search.tab;
    if (
      raw === "overview" ||
      raw === "playground" ||
      raw === "jobs" ||
      raw === "items" ||
      raw === "settings"
    ) {
      return { tab: raw };
    }
    return {};
  },
  component: AiSearchInstanceDetailPage,
});

function formatDuration(start?: string, end?: string): string {
  if (!start || !end) return "—";
  const seconds = Math.max(
    0,
    Math.round((Date.parse(end) - Date.parse(start)) / 1000),
  );
  return Number.isFinite(seconds) ? `~ ${seconds} s` : "—";
}

function AiSearchInstanceDetailPage() {
  const { namespaceName, instanceId } = Route.useParams();
  const { tab: rawTab } = Route.useSearch();
  const tab: InstanceTab = rawTab ?? "overview";

  const { client, token, instanceId: accountId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && accountId !== null;

  const [selectedJobId, setSelectedJobId] = useState<string | null>(null);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [purgeOpen, setPurgeOpen] = useState(false);

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/ai-search/${namespaceName}/${instanceId}`,
      name: instanceId,
    });
    return () => setDetailBreadcrumb(null);
  }, [namespaceName, instanceId]);

  const instance = useQuery({
    queryKey: queryKeys.aiSearch(accountId, namespaceName, instanceId),
    queryFn: ({ signal }) =>
      Promise.all([
        client!.aiSearch.namespaces.instances.read(
          instanceId,
          { account_id: accountId!, namespace: namespaceName },
          { signal },
        ),
        client!.aiSearch.namespaces.instances.stats(
          instanceId,
          { account_id: accountId!, namespace: namespaceName },
          { signal },
        ),
        client!.aiSearch.namespaces.read(
          namespaceName,
          { account_id: accountId! },
          { signal },
        ),
      ]),
    enabled,
  });

  const jobs = useQuery({
    queryKey: queryKeys.aiSearch(accountId, namespaceName, instanceId, "jobs"),
    queryFn: async ({ signal }) =>
      (
        await client!.aiSearch.namespaces.instances.jobs.list(
          instanceId,
          { account_id: accountId!, namespace: namespaceName, per_page: 50 },
          { signal },
        )
      ).result,
    enabled: enabled && tab === "jobs",
  });

  const jobList = jobs.data ?? [];
  const lastJob = jobList[0];
  const activeJobId = selectedJobId ?? lastJob?.id ?? null;

  const jobLogs = useQuery({
    queryKey: queryKeys.aiSearch(
      accountId,
      namespaceName,
      instanceId,
      "job-logs",
      activeJobId,
    ),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.jobs.logs(
        activeJobId!,
        {
          account_id: accountId!,
          namespace: namespaceName,
          id: instanceId,
          per_page: 100,
        },
        { signal },
      ),
    enabled: enabled && tab === "jobs" && activeJobId !== null,
  });

  const createJob = useMutation({
    mutationFn: () =>
      client!.aiSearch.namespaces.instances.jobs.create(instanceId, {
        account_id: accountId!,
        namespace: namespaceName,
        description: "Manual dashboard sync",
      }),
    onSuccess: async () => {
      await jobs.refetch();
      feedback.success("Indexing job started.");
    },
    onError: (error) => feedback.failure(error, "Unable to start indexing."),
  });

  const purgeCache = useMutation({
    mutationFn: async () => {
      if (!token || !accountId) throw new Error("Authentication required.");
      const url = `/client/v4/accounts/${encodeURIComponent(accountId)}/ai-search/namespaces/${encodeURIComponent(namespaceName)}/instances/${encodeURIComponent(instanceId)}/purge_cache`;
      const generation = getInstanceGeneration();
      const response = await fetch(url, {
        method: "POST",
        credentials: "same-origin",
        headers: {
          ...createAuthHeaders(token),
          "content-type": "application/json",
        },
        body: "{}",
      });
      if (!response.ok) {
        if (response.status === 401) {
          notifyUnauthorized(generation);
        }
        let payload: unknown;
        try {
          payload = await response.json();
        } catch {
          payload = undefined;
        }
        throw createV4HttpError(
          response.status,
          `Unable to purge cache (HTTP ${response.status}).`,
          payload,
          response.headers,
        );
      }
    },
    onSuccess: async () => {
      await instance.refetch();
      feedback.success("AI Search cache purged.");
    },
    onError: (error) => feedback.failure(error, "Unable to purge cache."),
  });

  if (instance.isLoading) return <LoadingState />;
  if (instance.error) {
    return (
      <ErrorState
        error={instance.error}
        onRetry={() => void instance.refetch()}
      />
    );
  }

  const data = instance.data?.[0];
  const stats = instance.data?.[1];
  const namespace = instance.data?.[2];
  const customMetadataFields = (data?.custom_metadata ?? []).map(
    (entry) => entry.field_name,
  );
  const selectedJob = jobList.find((job) => job.id === selectedJobId) ?? null;

  return (
    <div className="grid gap-6">
      <PageHeader
        title={instanceId}
        description={`AI Search instance in ${namespaceName}`}
      />

      <Tabs
        value={tab}
        onValueChange={(next) => {
          const nextTab = next as InstanceTab;
          void navigate({
            to: "/ai-search/$namespaceName/$instanceId",
            params: { namespaceName, instanceId },
            search: nextTab === "overview" ? {} : { tab: nextTab },
          });
        }}
        items={[
          { value: "overview", label: "Overview" },
          { value: "playground", label: "Playground" },
          { value: "jobs", label: "Jobs" },
          { value: "items", label: "Items" },
          { value: "settings", label: "Settings" },
        ]}
      />

      {tab === "overview" ? (
        <div className="grid gap-5">
          <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
            <StatCard label="Completed" value={String(stats?.completed ?? 0)} />
            <StatCard label="Queued" value={String(stats?.queued ?? 0)} />
            <StatCard label="Running" value={String(stats?.running ?? 0)} />
            <StatCard label="Errors" value={String(stats?.error ?? 0)} />
          </div>

          <Card>
            <CardHeader>
              <CardTitle>Instance configuration</CardTitle>
            </CardHeader>
            <CardContent>
              <DefinitionList
                items={[
                  { label: "Instance ID", value: instanceId },
                  { label: "Namespace", value: namespaceName },
                  {
                    label: "Source",
                    value:
                      data?.type === "r2"
                        ? `R2 · ${data.source ?? ""}`
                        : "Built-in storage",
                  },
                  {
                    label: "Maximum results",
                    value: String(data?.max_num_results ?? 10),
                  },
                  {
                    label: "Score threshold",
                    value: String(data?.score_threshold ?? 0.4),
                  },
                ]}
              />
            </CardContent>
          </Card>
        </div>
      ) : null}

      {tab === "playground" ? (
        <AiSearchPlayground
          key={`${accountId ?? ""}\0${namespaceName}\0${instanceId}`}
          namespaceName={namespaceName}
          instanceId={instanceId}
          defaultMaxResults={data?.max_num_results ?? 10}
          defaultScoreThreshold={data?.score_threshold ?? 0.4}
          customMetadataFields={customMetadataFields}
        />
      ) : null}

      {tab === "jobs" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>
                <h2 className="text-base font-semibold">Last job</h2>
              </CardTitle>
              <Button
                variant="primary"
                size="sm"
                loading={createJob.isPending}
                onClick={() => createJob.mutate()}
              >
                <IconPlayerPlay size={14} />
                Run indexing job
              </Button>
            </CardHeader>
            <CardContent>
              {lastJob ? (
                <DefinitionList
                  items={[
                    { label: "Job ID", value: lastJob.id },
                    {
                      label: "Source",
                      value:
                        lastJob.source === "schedule" ? "Scheduled" : "Manual",
                    },
                    {
                      label: "Started",
                      value: formatDateTime(lastJob.started_at),
                    },
                    {
                      label: "Duration",
                      value: formatDuration(
                        lastJob.started_at,
                        lastJob.ended_at,
                      ),
                    },
                  ]}
                />
              ) : (
                <p className="text-fg-muted text-sm">
                  No indexing jobs have run yet.
                </p>
              )}
            </CardContent>
          </Card>

          <Section
            title="Jobs"
            description="Run a full scan of all documents to update the index."
          >
            {jobs.isLoading ? (
              <LoadingState rows={3} />
            ) : jobs.error ? (
              <ErrorState
                error={jobs.error}
                onRetry={() => void jobs.refetch()}
              />
            ) : jobList.length === 0 ? (
              <EmptyState
                title="No jobs recorded"
                description="Trigger an indexing job above to inspect job execution and logs."
              />
            ) : (
              <Card className="overflow-hidden">
                <Table className="min-w-xl">
                  <TableHeader>
                    <TableRow>
                      <TableHead>Job ID</TableHead>
                      <TableHead>Source</TableHead>
                      <TableHead>Status</TableHead>
                      <TableHead>Started</TableHead>
                      <TableHead>Duration</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {jobList.map((job) => {
                      const failed =
                        job.end_reason && job.end_reason !== "completed";
                      return (
                        <TableRow key={job.id}>
                          <TableCell>
                            <button
                              type="button"
                              className="text-accent cursor-pointer font-mono text-xs hover:underline"
                              onClick={() => setSelectedJobId(job.id)}
                            >
                              {job.id}
                            </button>
                          </TableCell>
                          <TableCell className="text-fg-muted text-xs">
                            {job.source === "schedule" ? "Scheduled" : "Manual"}
                          </TableCell>
                          <TableCell>
                            <Badge
                              tone={
                                failed
                                  ? "danger"
                                  : job.ended_at
                                    ? "success"
                                    : "warning"
                              }
                            >
                              {failed
                                ? "Error"
                                : job.ended_at
                                  ? "Completed"
                                  : "Running"}
                            </Badge>
                          </TableCell>
                          <TableCell className="text-fg-muted text-xs">
                            {formatDateTime(job.started_at)}
                          </TableCell>
                          <TableCell className="text-fg-muted text-xs">
                            {formatDuration(job.started_at, job.ended_at)}
                          </TableCell>
                        </TableRow>
                      );
                    })}
                  </TableBody>
                </Table>
              </Card>
            )}
          </Section>

          <Dialog
            open={selectedJobId !== null}
            onOpenChange={(open) => {
              if (!open) setSelectedJobId(null);
            }}
            title={`Job ${selectedJobId?.slice(0, 8) ?? ""}`}
            size="xl"
            footer={
              <Button
                variant="secondary"
                onClick={() => setSelectedJobId(null)}
              >
                Close
              </Button>
            }
          >
            <div className="grid gap-4">
              {selectedJob ? (
                <DefinitionList
                  items={[
                    {
                      label: "Source",
                      value:
                        selectedJob.source === "schedule"
                          ? "Scheduled"
                          : "Manual",
                    },
                    {
                      label: "Started",
                      value: formatDateTime(selectedJob.started_at),
                    },
                    {
                      label: "Duration",
                      value: formatDuration(
                        selectedJob.started_at,
                        selectedJob.ended_at,
                      ),
                    },
                    {
                      label: "Last sync",
                      value: formatDateTime(selectedJob.ended_at),
                    },
                  ]}
                />
              ) : null}

              <div className="border-line bg-subtle/60 max-h-72 min-h-40 overflow-y-auto rounded-lg border p-3 font-mono text-xs">
                {jobLogs.isLoading ? (
                  <span>Loading logs…</span>
                ) : jobLogs.data?.length ? (
                  jobLogs.data.map((log) => (
                    <div key={log.id} className="py-0.5">
                      <span className="text-fg-muted">
                        {formatDateTime(log.created_at)}{" "}
                      </span>
                      <span>{log.message}</span>
                    </div>
                  ))
                ) : (
                  <span className="text-fg-muted">No events</span>
                )}
              </div>
            </div>
          </Dialog>
        </div>
      ) : null}

      {tab === "items" ? (
        <AiSearchItemsSection
          namespaceName={namespaceName}
          instanceId={instanceId}
          customMetadataFields={customMetadataFields}
        />
      ) : null}

      {tab === "settings" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>Namespace and endpoint</CardTitle>
            </CardHeader>
            <CardContent>
              <DefinitionList
                items={[
                  { label: "Namespace", value: namespaceName },
                  {
                    label: "Description",
                    value: namespace?.description || "—",
                  },
                  {
                    label: "Public endpoint",
                    value: namespace?.public_endpoint_id || "Disabled",
                  },
                  { label: "Created", value: formatDateTime(data?.created_at) },
                  {
                    label: "Modified",
                    value: formatDateTime(data?.modified_at),
                  },
                ]}
              />
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Cache</CardTitle>
              <Button
                variant="secondary"
                size="sm"
                loading={purgeCache.isPending}
                onClick={() => setPurgeOpen(true)}
              >
                Purge cache
              </Button>
            </CardHeader>
            <CardContent>
              <p className="text-fg-muted text-sm">
                Local search results are not cached. Use purge to clear any
                transient cache entries for this instance.
              </p>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Delete instance</CardTitle>
              <Button
                variant="danger"
                size="sm"
                onClick={() => setDeleteOpen(true)}
              >
                <IconTrash size={14} />
                Delete instance
              </Button>
            </CardHeader>
            <CardContent>
              <p className="text-fg-muted text-sm">
                Permanently remove the instance and all indexed data.
              </p>
            </CardContent>
          </Card>
        </div>
      ) : null}

      <ConfirmDialog
        open={purgeOpen}
        onOpenChange={setPurgeOpen}
        title={`Purge cache for ${instanceId}`}
        description="Send a purge request for this AI Search instance cache."
        confirmLabel="Purge cache"
        tone="primary"
        loading={purgeCache.isPending}
        onConfirm={async () => {
          await purgeCache.mutateAsync();
        }}
      />

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${instanceId}`}
        description="Deleting this AI Search instance permanently removes its index and documents."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={instanceId}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !accountId) return;
          try {
            await client.aiSearch.namespaces.instances.delete(instanceId, {
              account_id: accountId,
              namespace: namespaceName,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the instance.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.aiSearch(accountId),
          });
          feedback.success("AI Search instance deleted.");
          await navigate({
            to: "/ai-search",
            search: { namespace: namespaceName },
          });
        }}
      />
    </div>
  );
}
