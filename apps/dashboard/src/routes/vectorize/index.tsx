import { IconPlus, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { Badge } from "../../components/ui/badge";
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
import { formatDateTime } from "../../lib/format";
import { formatApiError } from "../../lib/management-client";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/vectorize/")({
  component: VectorizeIndexPage,
});

function VectorizeIndexPage() {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [search, setSearch] = useState("");
  const [createOpen, setCreateOpen] = useState(false);
  const [name, setName] = useState("");
  const [dimensions, setDimensions] = useState("768");
  const [metric, setMetric] = useState<"cosine" | "euclidean" | "dot-product">(
    "cosine",
  );
  const [description, setDescription] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<string | null>(null);

  const indexes = useQuery({
    queryKey: queryKeys.vectorize(instanceId, "list"),
    queryFn: ({ signal }) =>
      client!.vectorize.indexes.list({ account_id: instanceId! }, { signal }),
    enabled,
  });

  const rows = useMemo(() => {
    const items = indexes.data?.result ?? [];
    const term = search.trim().toLowerCase();
    if (!term) return items;
    return items.filter(
      (item) =>
        (item.name ?? "").toLowerCase().includes(term) ||
        (item.description ?? "").toLowerCase().includes(term),
    );
  }, [indexes.data, search]);

  const createIndex = useMutation({
    mutationFn: () => {
      const dims = Number(dimensions);
      if (!Number.isInteger(dims) || dims < 1 || dims > 1536) {
        throw new Error("Dimensions must be an integer between 1 and 1536.");
      }
      return client!.vectorize.indexes.create({
        account_id: instanceId!,
        name: name.trim(),
        ...(description.trim() ? { description: description.trim() } : {}),
        config: { dimensions: dims, metric },
      });
    },
    onSuccess: async () => {
      setCreateOpen(false);
      setName("");
      setDescription("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.vectorize(instanceId),
      });
      feedback.success("Vectorize index created.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the Vectorize index."),
  });

  return (
    <div>
      <PageHeader
        title="Vectorize"
        description="Create vector indexes, upload NDJSON embeddings, run similarity queries, and manage metadata indexes."
        actions={
          <Button
            variant="primary"
            onClick={() => {
              setName("");
              setDimensions("768");
              setMetric("cosine");
              setDescription("");
              setCreateOpen(true);
            }}
          >
            <IconPlus size={16} />
            Create index
          </Button>
        }
      />

      <CatalogToolbar
        value={search}
        onChange={setSearch}
        placeholder="Search indexes"
        onRefresh={() => void indexes.refetch()}
        refreshing={indexes.isFetching}
      />

      {indexes.isLoading ? (
        <LoadingState />
      ) : indexes.error ? (
        <ErrorState
          error={indexes.error}
          onRetry={() => void indexes.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={search.trim() ? "No matching indexes" : "No Vectorize indexes"}
          description="Create an index to store and query vector embeddings."
          action={
            search.trim() ? undefined : (
              <Button variant="primary" onClick={() => setCreateOpen(true)}>
                Create index
              </Button>
            )
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Index</TableHead>
                <TableHead>Dimensions</TableHead>
                <TableHead>Metric</TableHead>
                <TableHead>Created</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((index) => {
                const indexName = index.name ?? "";
                return (
                  <TableRow key={indexName}>
                    <TableCell className="font-medium">
                      <Link
                        to="/vectorize/$indexName"
                        params={{ indexName }}
                        search={{ tab: "overview" }}
                        className="text-fg hover:text-accent hover:underline"
                      >
                        {indexName}
                      </Link>
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs tabular-nums">
                      {index.config?.dimensions ?? "—"}
                    </TableCell>
                    <TableCell>
                      <Badge tone="neutral">
                        {index.config?.metric ?? "—"}
                      </Badge>
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatDateTime(index.created_on)}
                    </TableCell>
                    <TableCell className="text-right">
                      <Button
                        variant="ghost"
                        size="icon"
                        aria-label={`Delete ${indexName}`}
                        onClick={() => setDeleteTarget(indexName)}
                      >
                        <IconTrash size={15} className="text-danger" />
                      </Button>
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </Card>
      )}

      <Dialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        title="Create Vectorize index"
        description="Configure vector dimensions and distance metric."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={createIndex.isPending}
              onClick={() => setCreateOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!name.trim() || createIndex.isPending}
              loading={createIndex.isPending}
              onClick={() => createIndex.mutate()}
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
            if (name.trim() && !createIndex.isPending) createIndex.mutate();
          }}
        >
          <Input
            label="Index name"
            placeholder="docs-embeddings"
            value={name}
            onChange={(event) => setName(event.target.value)}
            autoFocus
            {...(createIndex.error
              ? {
                  error: formatApiError(
                    createIndex.error,
                    "Unable to create index.",
                  ),
                }
              : {})}
          />
          <Input
            label="Dimensions"
            type="number"
            min={1}
            max={1536}
            value={dimensions}
            onChange={(event) => setDimensions(event.target.value)}
          />
          <label className="text-fg grid gap-1.5 text-sm font-medium">
            <span>Metric</span>
            <select
              aria-label="Metric"
              value={metric}
              onChange={(event) =>
                setMetric(
                  event.target.value as "cosine" | "euclidean" | "dot-product",
                )
              }
              className="border-line-strong bg-surface text-fg h-9 rounded-lg border px-3 text-sm"
            >
              <option value="cosine">cosine</option>
              <option value="euclidean">euclidean</option>
              <option value="dot-product">dot-product</option>
            </select>
          </label>
          <Input
            label="Description (optional)"
            value={description}
            onChange={(event) => setDescription(event.target.value)}
          />
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete ${deleteTarget ?? "index"}`}
        description="Deleting a Vectorize index permanently removes all vectors and metadata indexes."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget ?? ""}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.vectorize.indexes.delete(deleteTarget, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the Vectorize index.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.vectorize(instanceId),
          });
          feedback.success("Vectorize index deleted.");
        }}
      />
    </div>
  );
}
