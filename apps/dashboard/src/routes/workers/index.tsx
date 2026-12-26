import { IconCode, IconTrash } from "@tabler/icons-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { ProductIcon } from "../../components/product-icon";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import {
  CatalogToolbar,
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { LoadingState } from "../../components/ui/spinner";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/workers/")({
  validateSearch: (search: Record<string, unknown>): { q?: string } =>
    typeof search.q === "string" && search.q ? { q: search.q } : {},
  component: WorkersPage,
});

function relativeDate(value: string | undefined, now: number): string {
  if (!value) return "Not deployed";
  const time = Date.parse(value);
  if (!Number.isFinite(time)) return value;
  const days = Math.floor((now - time) / 86_400_000);
  if (days < 1) return "Today";
  if (days === 1) return "Yesterday";
  return `${days} days ago`;
}

function WorkersPage() {
  const navigate = useNavigate();
  const { q: search = "" } = Route.useSearch();
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;
  const [rangeEnd, setRangeEnd] = useState(() => Date.now());
  const [deleteTarget, setDeleteTarget] = useState<string | null>(null);
  const from = rangeEnd - 24 * 60 * 60 * 1_000;

  const workers = useQuery({
    queryKey: queryKeys.workers(instanceId),
    queryFn: ({ signal }) =>
      client!.workers.scripts.list({ account_id: instanceId! }, { signal }),
    enabled,
  });

  const usage = useQuery({
    queryKey: queryKeys.workers(instanceId, "usage", rangeEnd),
    queryFn: ({ signal }) =>
      client!.openCompute.workers.observability.usage(instanceId!, {
        signal,
        query: { from, to: rangeEnd },
      }),
    enabled,
  });

  const rows = useMemo(() => {
    const query = search.trim().toLowerCase();
    return (workers.data?.result ?? []).filter((worker) =>
      (worker.id ?? "").toLowerCase().includes(query),
    );
  }, [search, workers.data]);

  const countByWorker = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of usage.data?.breakdown ?? []) {
      counts.set(item.service, (counts.get(item.service) ?? 0) + item.count);
    }
    return counts;
  }, [usage.data]);

  return (
    <div className="grid gap-6">
      <PageHeader
        title="Workers"
        description="Build and deploy serverless applications."
        actions={
          <Button
            variant="primary"
            onClick={() => void navigate({ to: "/workers/new" })}
          >
            <IconCode size={16} />
            Create Worker
          </Button>
        }
      />

      <div className="grid gap-5 md:grid-cols-3">
        <aside className="grid gap-3 md:order-2 md:content-start">
          <Card>
            <CardContent className="grid gap-4">
              <div>
                <h2 className="text-fg text-sm font-semibold">Usage</h2>
                <p className="text-fg-muted text-xs">Last 24 hours</p>
              </div>
              <dl className="grid grid-cols-2 gap-3 md:grid-cols-1">
                <div className="bg-subtle rounded-lg px-3.5 py-3">
                  <dt className="text-fg-muted text-xs">Log events</dt>
                  <dd className="text-fg mt-1 text-xl font-semibold">
                    {(usage.data?.events ?? 0).toLocaleString()}
                  </dd>
                </div>
                <div className="bg-subtle rounded-lg px-3.5 py-3">
                  <dt className="text-fg-muted text-xs">Workers</dt>
                  <dd className="text-fg mt-1 text-xl font-semibold">
                    {workers.data?.result.length ?? 0}
                  </dd>
                </div>
              </dl>
              <Link
                className="text-link text-sm font-medium hover:underline"
                to="/observability"
              >
                View observability
              </Link>
            </CardContent>
          </Card>
          <Card>
            <CardContent className="grid gap-1.5">
              <h2 className="text-fg text-sm font-semibold">Account details</h2>
              <span className="text-fg-muted text-xs">Account ID</span>
              <code className="text-fg font-mono text-xs break-all">
                {instanceId}
              </code>
            </CardContent>
          </Card>
        </aside>

        <div className="min-w-0 md:order-1 md:col-span-2">
          <CatalogToolbar
            value={search}
            onChange={(value) =>
              void navigate({
                to: "/workers",
                search: value ? { q: value } : {},
                replace: true,
              })
            }
            onRefresh={() => {
              setRangeEnd(Date.now());
              void workers.refetch();
            }}
            refreshing={workers.isFetching || usage.isFetching}
            placeholder="Search Workers"
          />

          {workers.isLoading ? (
            <LoadingState rows={5} />
          ) : workers.error ? (
            <ErrorState
              error={workers.error}
              onRetry={() => void workers.refetch()}
            />
          ) : rows.length === 0 ? (
            <EmptyState
              title={
                search ? "No matching Workers" : "Create your first Worker"
              }
              description={
                search
                  ? "Try another name."
                  : "Deploy a Worker to start serving requests."
              }
              action={
                search ? undefined : (
                  <Button
                    variant="primary"
                    onClick={() => void navigate({ to: "/workers/new" })}
                  >
                    Create Worker
                  </Button>
                )
              }
            />
          ) : (
            <Card className="divide-line divide-y overflow-hidden">
              {rows.map((worker) => {
                const name = worker.id ?? "unknown";
                return (
                  <div
                    key={name}
                    className="hover:bg-subtle/40 flex flex-wrap items-center justify-between gap-3 px-4 py-3.5 transition-colors"
                  >
                    <Link
                      to="/workers/$workerId"
                      params={{ workerId: name }}
                      className="flex min-w-0 flex-1 items-center gap-3"
                    >
                      <span className="bg-accent-soft text-accent-text flex size-8 shrink-0 items-center justify-center rounded-lg">
                        <ProductIcon product="Workers" size={17} />
                      </span>
                      <span className="grid min-w-0">
                        <span className="text-fg truncate font-semibold hover:underline">
                          {name}
                        </span>
                        <span className="text-fg-muted truncate text-xs">
                          {worker.compatibility_date
                            ? `Compatibility date ${worker.compatibility_date}`
                            : "Worker service"}
                        </span>
                      </span>
                    </Link>
                    <div className="text-fg-muted flex shrink-0 items-center gap-3 text-xs">
                      <span>{countByWorker.get(name) ?? 0} log events</span>
                      <span>{relativeDate(worker.modified_on, rangeEnd)}</span>
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Delete ${name}`}
                        onClick={() => setDeleteTarget(name)}
                      >
                        <IconTrash size={15} />
                      </Button>
                    </div>
                  </div>
                );
              })}
            </Card>
          )}
        </div>
      </div>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        tone="danger"
        title={`Delete ${deleteTarget ?? "Worker"}?`}
        description="This permanently removes the Worker and its deployments from this instance."
        requireMatch={deleteTarget ?? ""}
        requireMatchLabel="Resource name"
        confirmLabel="Delete"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.workers.scripts.delete(deleteTarget, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the Worker.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.workers(instanceId),
          });
          feedback.success("Worker deleted.");
        }}
      />
    </div>
  );
}
