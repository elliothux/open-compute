import { Menu } from "@base-ui/react/menu";
import {
  IconCopy,
  IconDotsVertical,
  IconEdit,
  IconPlus,
  IconTrash,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMemo, useState } from "react";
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
import { formatApiError } from "../../lib/management-client";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/kv/")({
  component: KvIndexPage,
});

function KvIndexPage() {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [search, setSearch] = useState("");
  const [createOpen, setCreateOpen] = useState(false);
  const [newTitle, setNewTitle] = useState("");
  const [renameTarget, setRenameTarget] = useState<{
    id: string;
    title: string;
  } | null>(null);
  const [renameTitle, setRenameTitle] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<{
    id: string;
    title: string;
  } | null>(null);

  const enabled = client !== null && instanceId !== null;
  const namespaces = useQuery({
    queryKey: queryKeys.kv(instanceId, "list"),
    queryFn: ({ signal }) =>
      client!.kv.namespaces.list(
        { account_id: instanceId!, per_page: 100 },
        { signal },
      ),
    enabled,
  });

  const rows = useMemo(() => {
    const items = namespaces.data?.result ?? [];
    const term = search.trim().toLowerCase();
    if (!term) return items;
    return items.filter(
      (item) =>
        item.title.toLowerCase().includes(term) ||
        item.id.toLowerCase().includes(term),
    );
  }, [namespaces.data, search]);

  const createNamespace = useMutation({
    mutationFn: () =>
      client!.kv.namespaces.create({
        account_id: instanceId!,
        title: newTitle.trim(),
      }),
    onSuccess: async () => {
      setNewTitle("");
      setCreateOpen(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId),
      });
      feedback.success("KV namespace created.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the KV namespace."),
  });

  const renameNamespace = useMutation({
    mutationFn: () =>
      client!.kv.namespaces.update(renameTarget!.id, {
        account_id: instanceId!,
        title: renameTitle.trim(),
      }),
    onSuccess: async () => {
      setRenameTarget(null);
      setRenameTitle("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId),
      });
      feedback.success("KV namespace renamed.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to rename the KV namespace."),
  });

  async function handleCopyBinding(namespace: { id: string; title: string }) {
    const snippet = JSON.stringify(
      {
        kv_namespaces: [
          {
            binding: namespace.title
              .toUpperCase()
              .replaceAll(/[^A-Z0-9]+/g, "_"),
            id: namespace.id,
          },
        ],
      },
      null,
      2,
    );
    try {
      await navigator.clipboard.writeText(snippet);
      feedback.success("KV binding snippet copied.");
    } catch {
      feedback.failure(new Error("Clipboard access failed."));
    }
  }

  return (
    <div>
      <PageHeader
        title="KV"
        description="Manage key-value namespaces, inspect entries, run bulk operations, and create snapshots."
        actions={
          <Button
            variant="primary"
            onClick={() => {
              setNewTitle("");
              setCreateOpen(true);
            }}
          >
            <IconPlus size={16} />
            Create namespace
          </Button>
        }
      />

      <CatalogToolbar
        value={search}
        onChange={setSearch}
        placeholder="Search namespaces"
        onRefresh={() => void namespaces.refetch()}
        refreshing={namespaces.isFetching}
      />

      {namespaces.isLoading ? (
        <LoadingState />
      ) : namespaces.error ? (
        <ErrorState
          error={namespaces.error}
          onRetry={() => void namespaces.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={search.trim() ? "No matching namespaces" : "No KV namespaces"}
          description={
            search.trim()
              ? "Try a different namespace name or ID."
              : "Create a KV namespace to store key-value pairs for your Workers."
          }
          action={
            search.trim() ? undefined : (
              <Button
                variant="primary"
                onClick={() => {
                  setNewTitle("");
                  setCreateOpen(true);
                }}
              >
                Create namespace
              </Button>
            )
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-lg">
            <TableHeader>
              <TableRow>
                <TableHead>Namespace</TableHead>
                <TableHead>ID</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((namespace) => (
                <TableRow key={namespace.id}>
                  <TableCell className="font-medium">
                    <Link
                      to="/kv/$namespaceId"
                      params={{ namespaceId: namespace.id }}
                      className="text-fg hover:text-accent hover:underline"
                    >
                      {namespace.title}
                    </Link>
                  </TableCell>
                  <TableCell className="text-fg-muted font-mono text-xs">
                    {namespace.id}
                  </TableCell>
                  <TableCell className="text-right">
                    <Menu.Root>
                      <Menu.Trigger
                        render={
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Actions for ${namespace.title}`}
                          >
                            <IconDotsVertical size={16} />
                          </Button>
                        }
                      />
                      <Menu.Portal>
                        <Menu.Positioner sideOffset={4} className="z-50">
                          <Menu.Popup className="border-line bg-elevated min-w-44 rounded-lg border p-1 shadow-lg outline-none">
                            <Menu.Item
                              className="text-fg data-[highlighted]:bg-subtle flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                              onClick={() => void handleCopyBinding(namespace)}
                            >
                              <IconCopy size={15} />
                              Copy bindings
                            </Menu.Item>
                            <Menu.Item
                              className="text-fg data-[highlighted]:bg-subtle flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                              onClick={() => {
                                setRenameTarget({
                                  id: namespace.id,
                                  title: namespace.title,
                                });
                                setRenameTitle(namespace.title);
                              }}
                            >
                              <IconEdit size={15} />
                              Rename
                            </Menu.Item>
                            <Menu.Item
                              className="text-danger data-[highlighted]:bg-danger-soft/50 flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                              onClick={() =>
                                setDeleteTarget({
                                  id: namespace.id,
                                  title: namespace.title,
                                })
                              }
                            >
                              <IconTrash size={15} />
                              Delete
                            </Menu.Item>
                          </Menu.Popup>
                        </Menu.Positioner>
                      </Menu.Portal>
                    </Menu.Root>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </Card>
      )}

      <Dialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        title="Create KV namespace"
        description="Namespaces store key-value pairs scoped to this instance."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={createNamespace.isPending}
              onClick={() => setCreateOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!newTitle.trim() || createNamespace.isPending}
              loading={createNamespace.isPending}
              onClick={() => createNamespace.mutate()}
            >
              Create
            </Button>
          </>
        }
      >
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (newTitle.trim() && !createNamespace.isPending) {
              createNamespace.mutate();
            }
          }}
        >
          <Input
            label="Namespace name"
            placeholder="my-kv-namespace"
            value={newTitle}
            onChange={(event) => setNewTitle(event.target.value)}
            autoFocus
            {...(createNamespace.error
              ? {
                  error: formatApiError(
                    createNamespace.error,
                    "Unable to create namespace.",
                  ),
                }
              : {})}
          />
        </form>
      </Dialog>

      <Dialog
        open={renameTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRenameTarget(null);
        }}
        title="Rename namespace"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={renameNamespace.isPending}
              onClick={() => setRenameTarget(null)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !renameTitle.trim() ||
                renameTitle.trim() === renameTarget?.title ||
                renameNamespace.isPending
              }
              loading={renameNamespace.isPending}
              onClick={() => renameNamespace.mutate()}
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
              renameTitle.trim() &&
              renameTitle.trim() !== renameTarget?.title &&
              !renameNamespace.isPending
            ) {
              renameNamespace.mutate();
            }
          }}
        >
          <Input
            label="Namespace name"
            value={renameTitle}
            onChange={(event) => setRenameTitle(event.target.value)}
            autoFocus
          />
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete ${deleteTarget?.title ?? "namespace"}`}
        description="Deleting a KV namespace permanently removes all stored keys and values."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget?.title ?? ""}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.kv.namespaces.delete(deleteTarget.id, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the KV namespace.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.kv(instanceId),
          });
          feedback.success("KV namespace deleted.");
        }}
      />
    </div>
  );
}
