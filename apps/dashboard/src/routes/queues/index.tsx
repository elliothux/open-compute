import { Menu } from "@base-ui/react/menu";
import { IconDotsVertical, IconPlus, IconTrash } from "@tabler/icons-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useDeferredValue, useMemo, useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card } from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import {
  CatalogToolbar,
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { formatDateTime, readPaginationInfo } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/queues/")({
  component: QueuesIndexPage,
});

function QueuesIndexPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search.trim());
  const [page, setPage] = useState(1);
  const [deleteTarget, setDeleteTarget] = useState<{
    id: string;
    name: string;
  } | null>(null);

  const enabled = client !== null && instanceId !== null;
  const queues = useQuery({
    queryKey: queryKeys.queues(instanceId, "list", deferredSearch, page),
    queryFn: async ({ signal }) => {
      if (!deferredSearch) {
        const res = await client!.queues.list(
          { account_id: instanceId!, page },
          { signal },
        );
        const info = readPaginationInfo(res, res.result.length);
        if (page > info.totalPages) {
          const clampedPage = Math.max(1, info.totalPages);
          const clamped = await client!.queues.list(
            { account_id: instanceId!, page: clampedPage },
            { signal },
          );
          const clampedInfo = readPaginationInfo(
            clamped,
            clamped.result.length,
          );
          return {
            items: clamped.result,
            effectivePage: clampedPage,
            totalPages: clampedInfo.totalPages,
            totalCount: clampedInfo.totalCount,
          };
        }
        return {
          items: res.result,
          effectivePage: page,
          totalPages: info.totalPages,
          totalCount: info.totalCount,
        };
      }
      const all = [];
      for (let p = 1; p <= 100; p += 1) {
        const res = await client!.queues.list(
          { account_id: instanceId!, page: p },
          { signal },
        );
        all.push(...res.result);
        const { totalPages } = readPaginationInfo(res, all.length);
        if (p >= totalPages || res.result.length === 0) break;
      }
      return {
        items: all,
        effectivePage: 1,
        totalPages: 1,
        totalCount: all.length,
      };
    },
    enabled,
  });

  const rows = useMemo(() => {
    const items = queues.data?.items ?? [];
    const term = deferredSearch.toLowerCase();
    if (!term) return items;
    return items.filter(
      (queue) =>
        (queue.queue_name ?? "").toLowerCase().includes(term) ||
        (queue.queue_id ?? "").toLowerCase().includes(term),
    );
  }, [deferredSearch, queues.data]);
  const currentPage = queues.data?.effectivePage ?? page;
  const totalPages = queues.data?.totalPages ?? 1;
  const totalCount = queues.data?.totalCount ?? rows.length;

  return (
    <div>
      <PageHeader
        title="Queues"
        description="Manage message queues, Worker consumers, retention settings, and delivery metrics."
        actions={
          <Button
            variant="primary"
            onClick={() => void navigate({ to: "/queues/new" })}
          >
            <IconPlus size={16} />
            Create queue
          </Button>
        }
      />

      <CatalogToolbar
        value={search}
        onChange={(next) => {
          setSearch(next);
          setPage(1);
        }}
        placeholder="Search queues"
        onRefresh={() => void queues.refetch()}
        refreshing={queues.isFetching}
      />

      {queues.isLoading ? (
        <LoadingState />
      ) : queues.error ? (
        <ErrorState
          error={queues.error}
          onRetry={() => void queues.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={search.trim() ? "No matching queues" : "No queues"}
          description={
            search.trim()
              ? "Try a different queue name or ID."
              : "Create a queue to send and consume asynchronous messages."
          }
          action={
            search.trim() ? undefined : (
              <Button
                variant="primary"
                onClick={() => void navigate({ to: "/queues/new" })}
              >
                Create queue
              </Button>
            )
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Queue</TableHead>
                <TableHead>ID</TableHead>
                <TableHead>Producers</TableHead>
                <TableHead>Consumers</TableHead>
                <TableHead>Created</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((queue) => {
                const id = queue.queue_id ?? "";
                const name = queue.queue_name ?? id;
                return (
                  <TableRow key={id}>
                    <TableCell className="font-medium">
                      <Link
                        to="/queues/$queueId"
                        params={{ queueId: id }}
                        className="text-fg hover:text-accent hover:underline"
                      >
                        {name}
                      </Link>
                    </TableCell>
                    <TableCell className="text-fg-muted font-mono text-xs">
                      {id}
                    </TableCell>
                    <TableCell>
                      <Badge tone="neutral">
                        {queue.producers_total_count ??
                          queue.producers?.length ??
                          0}
                      </Badge>
                    </TableCell>
                    <TableCell>
                      <Badge tone="neutral">
                        {queue.consumers_total_count ??
                          queue.consumers?.length ??
                          0}
                      </Badge>
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatDateTime(queue.created_on)}
                    </TableCell>
                    <TableCell className="text-right">
                      <Menu.Root>
                        <Menu.Trigger
                          render={
                            <Button
                              variant="ghost"
                              size="icon"
                              aria-label={`Actions for ${name}`}
                            >
                              <IconDotsVertical size={16} />
                            </Button>
                          }
                        />
                        <Menu.Portal>
                          <Menu.Positioner sideOffset={4} className="z-50">
                            <Menu.Popup className="border-line bg-elevated min-w-40 rounded-lg border p-1 shadow-lg outline-none">
                              <Menu.Item
                                className="text-danger data-[highlighted]:bg-danger-soft/50 flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                                onClick={() => setDeleteTarget({ id, name })}
                              >
                                <IconTrash size={15} />
                                Delete queue
                              </Menu.Item>
                            </Menu.Popup>
                          </Menu.Positioner>
                        </Menu.Portal>
                      </Menu.Root>
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </Card>
      )}

      {!deferredSearch && (totalPages > 1 || currentPage > 1) ? (
        <div className="text-fg-muted mt-4 flex items-center justify-between gap-3 text-sm">
          <span>
            Page {currentPage} of {totalPages} · {totalCount.toLocaleString()}{" "}
            total
          </span>
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              size="sm"
              disabled={currentPage <= 1 || queues.isFetching}
              onClick={() => setPage(Math.max(1, currentPage - 1))}
            >
              Previous page
            </Button>
            <Button
              variant="secondary"
              size="sm"
              disabled={currentPage >= totalPages || queues.isFetching}
              onClick={() => setPage(Math.min(totalPages, currentPage + 1))}
            >
              Next page
            </Button>
          </div>
        </div>
      ) : null}

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete ${deleteTarget?.name ?? "queue"}`}
        description="Deleting a queue removes pending messages and detaches consumers."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget?.name ?? ""}
        requireMatchLabel="Queue name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.queues.delete(deleteTarget.id, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the queue.");
            throw error;
          }
          if (!deferredSearch && rows.length === 1 && currentPage > 1) {
            setPage(currentPage - 1);
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.queues(instanceId),
          });
          feedback.success("Queue deleted.");
        }}
      />
    </div>
  );
}
