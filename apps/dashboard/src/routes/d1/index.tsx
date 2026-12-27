import { IconEdit, IconPlus, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useDeferredValue, useMemo, useState } from "react";
import { Button } from "../../components/ui/button";
import { Card } from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { Dialog } from "../../components/ui/dialog";
import {
  CatalogToolbar,
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import {
  formatBytes,
  formatDateTime,
  readPaginationInfo,
} from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/d1/")({
  component: D1IndexPage,
});

function D1IndexPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search.trim());
  const [page, setPage] = useState(1);
  const [renameTarget, setRenameTarget] = useState<{
    id: string;
    name: string;
  } | null>(null);
  const [renameName, setRenameName] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<{
    id: string;
    name: string;
  } | null>(null);

  const enabled = client !== null && instanceId !== null;
  const databases = useQuery({
    queryKey: queryKeys.d1(instanceId, "list", deferredSearch, page),
    queryFn: async ({ signal }) => {
      if (!deferredSearch) {
        const res = await client!.d1.database.list(
          { account_id: instanceId!, page, per_page: 100 },
          { signal },
        );
        const info = readPaginationInfo(res, res.result.length);
        if (page > info.totalPages) {
          const clampedPage = Math.max(1, info.totalPages);
          const clamped = await client!.d1.database.list(
            { account_id: instanceId!, page: clampedPage, per_page: 100 },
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
        const res = await client!.d1.database.list(
          { account_id: instanceId!, page: p, per_page: 100 },
          { signal },
        );
        all.push(...res.result);
        const { totalPages } = readPaginationInfo(res, all.length);
        if (p >= totalPages || res.result.length < 100) break;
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
    const items = databases.data?.items ?? [];
    const term = deferredSearch.toLowerCase();
    if (!term) return items;
    return items.filter(
      (database) =>
        (database.name ?? "").toLowerCase().includes(term) ||
        (database.uuid ?? "").toLowerCase().includes(term),
    );
  }, [databases.data, deferredSearch]);
  const currentPage = databases.data?.effectivePage ?? page;
  const totalPages = databases.data?.totalPages ?? 1;
  const totalCount = databases.data?.totalCount ?? rows.length;

  const renameDatabase = useMutation({
    mutationFn: () =>
      client!.openCompute.d1.rename(instanceId!, renameTarget!.id, {
        name: renameName.trim(),
      }),
    onSuccess: async () => {
      setRenameTarget(null);
      setRenameName("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId),
      });
      feedback.success("D1 database renamed.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to rename the D1 database."),
  });

  return (
    <div>
      <PageHeader
        title="D1 databases"
        description="Inspect SQLite schemas, run SQL queries, apply migrations, and manage Time Travel and backups."
        actions={
          <Button
            variant="primary"
            onClick={() => void navigate({ to: "/d1/new" })}
          >
            <IconPlus size={16} />
            Create database
          </Button>
        }
      />

      <CatalogToolbar
        value={search}
        onChange={(next) => {
          setSearch(next);
          setPage(1);
        }}
        placeholder="Search databases"
        onRefresh={() => void databases.refetch()}
        refreshing={databases.isFetching}
      />

      {databases.isLoading ? (
        <LoadingState />
      ) : databases.error ? (
        <ErrorState
          error={databases.error}
          onRetry={() => void databases.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={search.trim() ? "No matching databases" : "No D1 databases"}
          description={
            search.trim()
              ? "Try a different database name or UUID."
              : "Create a D1 SQLite database to query and bind to your Workers."
          }
          action={
            search.trim() ? undefined : (
              <Button
                variant="primary"
                onClick={() => void navigate({ to: "/d1/new" })}
              >
                Create database
              </Button>
            )
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Database</TableHead>
                <TableHead>UUID</TableHead>
                <TableHead>Size</TableHead>
                <TableHead>Created</TableHead>
                <TableHead className="w-28 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((database) => {
                const id = database.uuid ?? "";
                const name = database.name ?? id;
                return (
                  <TableRow key={id}>
                    <TableCell className="font-medium">
                      <Link
                        to="/d1/$databaseId"
                        params={{ databaseId: id }}
                        className="text-fg hover:text-accent hover:underline"
                      >
                        {name}
                      </Link>
                    </TableCell>
                    <TableCell className="text-fg-muted font-mono text-xs">
                      {id}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatBytes(database.file_size)}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatDateTime(database.created_at)}
                    </TableCell>
                    <TableCell className="text-right">
                      <div className="inline-flex items-center justify-end gap-1">
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Rename ${name}`}
                          onClick={() => {
                            setRenameTarget({ id, name });
                            setRenameName(name);
                          }}
                        >
                          <IconEdit size={15} />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${name}`}
                          onClick={() => setDeleteTarget({ id, name })}
                        >
                          <IconTrash size={15} className="text-danger" />
                        </Button>
                      </div>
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
              disabled={currentPage <= 1 || databases.isFetching}
              onClick={() => setPage(Math.max(1, currentPage - 1))}
            >
              Previous page
            </Button>
            <Button
              variant="secondary"
              size="sm"
              disabled={currentPage >= totalPages || databases.isFetching}
              onClick={() => setPage(Math.min(totalPages, currentPage + 1))}
            >
              Next page
            </Button>
          </div>
        </div>
      ) : null}

      <Dialog
        open={renameTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRenameTarget(null);
        }}
        title="Rename database"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={renameDatabase.isPending}
              onClick={() => setRenameTarget(null)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !renameName.trim() ||
                renameName.trim() === renameTarget?.name ||
                renameDatabase.isPending
              }
              loading={renameDatabase.isPending}
              onClick={() => renameDatabase.mutate()}
            >
              Save
            </Button>
          </>
        }
      >
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (
              renameName.trim() &&
              renameName.trim() !== renameTarget?.name &&
              !renameDatabase.isPending
            ) {
              renameDatabase.mutate();
            }
          }}
        >
          <Input
            label="Name"
            value={renameName}
            onChange={(event) => setRenameName(event.target.value)}
            autoFocus
          />
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete ${deleteTarget?.name ?? "database"}`}
        description="Deleting a D1 database permanently removes its tables and data."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget?.name ?? ""}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.d1.database.delete(deleteTarget.id, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the D1 database.");
            throw error;
          }
          if (!deferredSearch && rows.length === 1 && currentPage > 1) {
            setPage(currentPage - 1);
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.d1(instanceId),
          });
          feedback.success("D1 database deleted.");
        }}
      />
    </div>
  );
}
