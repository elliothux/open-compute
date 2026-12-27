import { IconDownload, IconRefresh, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { DefinitionList, ErrorState } from "../../components/ui/empty-state";
import { LoadingState } from "../../components/ui/spinner";
import { formatDateTime } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export function AiSearchItemDetail({
  namespaceName,
  instanceId,
  itemId,
  itemKey,
  onDeleted,
}: {
  namespaceName: string;
  instanceId: string;
  itemId: string;
  itemKey: string;
  onDeleted: () => void;
}) {
  const { client, instanceId: accountId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [deleteOpen, setDeleteOpen] = useState(false);

  const enabled = client !== null && accountId !== null;
  const params = {
    account_id: accountId!,
    namespace: namespaceName,
    id: instanceId,
  };
  const keyPrefix = queryKeys.aiSearch(
    accountId,
    namespaceName,
    instanceId,
    "items",
  );

  const detail = useQuery({
    queryKey: [...keyPrefix, itemId, "detail"],
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.items.get(itemId, params, {
        signal,
      }),
    enabled,
  });

  const chunks = useQuery({
    queryKey: [...keyPrefix, itemId, "chunks"],
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.items.chunks(
        itemId,
        { ...params, limit: 10, offset: 0 },
        { signal },
      ),
    enabled,
  });

  const logs = useQuery({
    queryKey: [...keyPrefix, itemId, "logs"],
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.items.logs(
        itemId,
        { ...params, limit: 20 },
        { signal },
      ),
    enabled,
  });

  const reindex = useMutation({
    mutationFn: () =>
      client!.aiSearch.namespaces.instances.items.sync(itemId, {
        ...params,
        next_action: "INDEX",
      }),
    onSuccess: async () => {
      feedback.success("Item queued for reindexing.");
      await queryClient.invalidateQueries({ queryKey: keyPrefix });
    },
    onError: (error) => feedback.failure(error, "Could not reindex item."),
  });

  const download = useMutation({
    mutationFn: async () => {
      const response =
        await client!.aiSearch.namespaces.instances.items.download(
          itemId,
          params,
        );
      const url = URL.createObjectURL(await response.blob());
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = itemKey.split("/").filter(Boolean).at(-1) || itemKey;
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1_000);
    },
    onError: (error) => feedback.failure(error, "Unable to download item."),
  });

  if (detail.isLoading) return <LoadingState rows={2} />;
  if (detail.error) return <ErrorState error={detail.error} />;

  const value = detail.data;
  const chunkRows = chunks.data ?? [];
  const logRows = logs.data ?? [];

  return (
    <div className="border-line bg-surface grid gap-4 rounded-xl border p-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-fg font-mono text-xs font-semibold">
            {value?.key ?? itemKey}
          </span>
          {value?.status ? <Badge tone="neutral">{value.status}</Badge> : null}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="secondary"
            size="sm"
            loading={reindex.isPending}
            onClick={() => reindex.mutate()}
          >
            <IconRefresh size={14} />
            Reindex
          </Button>
          <Button
            variant="secondary"
            size="sm"
            loading={download.isPending}
            onClick={() => download.mutate()}
          >
            <IconDownload size={14} />
            Download
          </Button>
          <Button
            variant="danger"
            size="sm"
            onClick={() => setDeleteOpen(true)}
          >
            <IconTrash size={14} />
            Delete
          </Button>
        </div>
      </div>

      {value ? (
        <DefinitionList
          items={[
            { label: "Key", value: value.key },
            { label: "Status", value: value.status },
            { label: "Last seen", value: formatDateTime(value.last_seen_at) },
          ]}
        />
      ) : null}

      <div className="grid gap-4 lg:grid-cols-2">
        <div className="grid gap-2">
          <h3 className="text-fg text-sm font-semibold">Chunks</h3>
          {chunks.isLoading ? (
            <LoadingState rows={2} />
          ) : chunkRows.length === 0 ? (
            <p className="text-fg-muted text-xs">No chunks indexed yet.</p>
          ) : (
            <div className="grid gap-2">
              {chunkRows.map((chunk) => (
                <Card key={chunk.id}>
                  <CardContent className="text-fg p-3 text-xs">
                    <p className="whitespace-pre-wrap">{chunk.text}</p>
                  </CardContent>
                </Card>
              ))}
            </div>
          )}
        </div>

        <div className="grid gap-2">
          <h3 className="text-fg text-sm font-semibold">Processing logs</h3>
          {logs.isLoading ? (
            <LoadingState rows={2} />
          ) : logRows.length === 0 ? (
            <p className="text-fg-muted text-xs">No processing logs yet.</p>
          ) : (
            <div className="border-line bg-subtle/50 max-h-56 overflow-y-auto rounded-lg border p-3 font-mono text-xs">
              {logRows.map((entry, idx) => (
                <div key={`${entry.timestamp}-${idx}`} className="py-0.5">
                  <span className="text-fg-muted">
                    {formatDateTime(entry.timestamp)}{" "}
                  </span>
                  <span>
                    {entry.message ?? entry.errorType ?? entry.action}
                  </span>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${value?.key ?? itemKey}`}
        description={`Removing ${value?.key ?? itemKey} deletes its indexed chunks from this instance.`}
        confirmLabel="Delete"
        tone="danger"
        onConfirm={async () => {
          if (!client || !accountId) return;
          try {
            await client.aiSearch.namespaces.instances.items.delete(
              itemId,
              params,
            );
          } catch (error) {
            feedback.failure(error, "Could not delete item.");
            throw error;
          }
          await queryClient.invalidateQueries({ queryKey: keyPrefix });
          feedback.success("Item deleted.");
          onDeleted();
        }}
      />
    </div>
  );
}
