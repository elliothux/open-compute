import { Menu } from "@base-ui/react/menu";
import {
  IconDotsVertical,
  IconEdit,
  IconPlus,
  IconTrash,
} from "@tabler/icons-react";
import { useMutation, useQueries, useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { EmptyState, ErrorState } from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { Select } from "../../components/ui/select";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { formatBytes } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

interface ConsumerDraft {
  id?: string;
  scriptName: string;
  batchSize: string;
  waitSeconds: string;
  maxRetries: string;
  retryDelay: string;
  maxConcurrency: string;
  deadLetterQueue: string;
}

const DEFAULT_DRAFT: ConsumerDraft = {
  scriptName: "",
  batchSize: "10",
  waitSeconds: "5",
  maxRetries: "3",
  retryDelay: "0",
  maxConcurrency: "",
  deadLetterQueue: "",
};

export function QueueConsumersSection({
  queueId,
  onChanged,
}: {
  queueId: string;
  onChanged: () => Promise<void>;
}) {
  const { client, instanceId } = useAuth();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [draft, setDraft] = useState<ConsumerDraft | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<{
    id: string;
    scriptName: string;
  } | null>(null);

  const consumers = useQuery({
    queryKey: queryKeys.queues(instanceId, queueId, "consumers"),
    queryFn: ({ signal }) =>
      client!.queues.consumers.list(
        queueId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled,
  });

  const workers = useQuery({
    queryKey: queryKeys.workers(instanceId, "list-for-queue-consumers"),
    queryFn: ({ signal }) =>
      client!.workers.scripts.list({ account_id: instanceId! }, { signal }),
    enabled: enabled && draft !== null,
  });

  const consumerRows = consumers.data?.result ?? [];
  const runtimeQueries = useQueries({
    queries: consumerRows.map((consumer) => ({
      queryKey: queryKeys.queues(
        instanceId,
        queueId,
        "consumer-runtime",
        consumer.consumer_id ?? "",
      ),
      queryFn: ({ signal }: { signal: AbortSignal }) =>
        client!.openCompute.queues.consumerRuntime(
          instanceId!,
          queueId,
          consumer.consumer_id ?? "",
          { signal },
        ),
      enabled: enabled && Boolean(consumer.consumer_id),
    })),
  });

  const saveConsumer = useMutation({
    mutationFn: async () => {
      if (!draft) throw new Error("Missing consumer configuration.");
      const batchSize = Number(draft.batchSize);
      const waitSeconds = Number(draft.waitSeconds);
      const maxRetries = Number(draft.maxRetries);
      const retryDelay = Number(draft.retryDelay);
      if (
        !Number.isFinite(batchSize) ||
        batchSize < 1 ||
        !Number.isFinite(waitSeconds) ||
        waitSeconds < 0 ||
        !Number.isFinite(maxRetries) ||
        maxRetries < 0 ||
        !Number.isFinite(retryDelay) ||
        retryDelay < 0
      ) {
        throw new Error(
          "Consumer settings must be valid non-negative numbers.",
        );
      }
      const settings = {
        batch_size: batchSize,
        max_wait_time_ms: Math.round(waitSeconds * 1000),
        max_retries: maxRetries,
        retry_delay: retryDelay,
        ...(draft.maxConcurrency.trim()
          ? { max_concurrency: Number(draft.maxConcurrency) }
          : {}),
      };
      const body = {
        account_id: instanceId!,
        type: "worker" as const,
        script_name: draft.scriptName.trim(),
        ...(draft.deadLetterQueue.trim()
          ? { dead_letter_queue: draft.deadLetterQueue.trim() }
          : {}),
        settings,
      };
      return draft.id
        ? client!.queues.consumers.update(draft.id, {
            ...body,
            queue_id: queueId,
          })
        : client!.queues.consumers.create(queueId, body);
    },
    onSuccess: async () => {
      const wasEdit = Boolean(draft?.id);
      setDraft(null);
      await consumers.refetch();
      await onChanged();
      feedback.success(wasEdit ? "Consumer updated." : "Consumer added.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to save the queue consumer."),
  });

  const workerOptions = (workers.data?.result ?? [])
    .map((worker) => worker.id ?? "")
    .filter(Boolean)
    .map((name) => ({ label: name, value: name }));

  const validDraft =
    draft !== null &&
    draft.scriptName.trim().length > 0 &&
    Number(draft.batchSize) >= 1 &&
    Number(draft.waitSeconds) >= 0;

  return (
    <Card>
      <CardHeader>
        <div>
          <CardTitle>Consumers</CardTitle>
          <p className="text-fg-muted mt-0.5 text-xs">
            Attach Worker scripts to process message batches. Wait time is
            configured in seconds and saved in milliseconds.
          </p>
        </div>
        {draft === null ? (
          <Button
            variant="primary"
            size="sm"
            onClick={() => setDraft({ ...DEFAULT_DRAFT })}
          >
            <IconPlus size={14} />
            Add
          </Button>
        ) : null}
      </CardHeader>
      <CardContent className="grid gap-4">
        {draft !== null ? (
          <div className="border-line bg-subtle/40 grid gap-4 rounded-xl border p-4">
            <h3 className="text-fg text-sm font-semibold">
              {draft.id ? "Edit consumer" : "Add consumer"}
            </h3>
            <div className="grid gap-3 md:grid-cols-2">
              <Select
                label="Worker"
                placeholder="Choose a Worker"
                value={draft.scriptName}
                disabled={Boolean(draft.id)}
                options={
                  draft.scriptName &&
                  !workerOptions.some((opt) => opt.value === draft.scriptName)
                    ? [
                        { label: draft.scriptName, value: draft.scriptName },
                        ...workerOptions,
                      ]
                    : workerOptions
                }
                onValueChange={(value) =>
                  setDraft((current) =>
                    current ? { ...current, scriptName: value } : null,
                  )
                }
              />
              <Input
                label="Max wait (seconds)"
                type="number"
                min={0}
                max={60}
                step={1}
                value={draft.waitSeconds}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, waitSeconds: event.target.value }
                      : null,
                  )
                }
              />
              <Input
                label="Batch size"
                type="number"
                min={1}
                max={100}
                value={draft.batchSize}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, batchSize: event.target.value }
                      : null,
                  )
                }
              />
              <Input
                label="Max retries"
                type="number"
                min={0}
                value={draft.maxRetries}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, maxRetries: event.target.value }
                      : null,
                  )
                }
              />
              <Input
                label="Retry delay (seconds)"
                type="number"
                min={0}
                value={draft.retryDelay}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, retryDelay: event.target.value }
                      : null,
                  )
                }
              />
              <Input
                label="Max concurrency (optional)"
                type="number"
                min={1}
                placeholder="Automatic"
                value={draft.maxConcurrency}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, maxConcurrency: event.target.value }
                      : null,
                  )
                }
              />
              <Input
                label="Dead-letter queue (optional)"
                placeholder="dlq-name"
                value={draft.deadLetterQueue}
                onChange={(event) =>
                  setDraft((current) =>
                    current
                      ? { ...current, deadLetterQueue: event.target.value }
                      : null,
                  )
                }
              />
            </div>
            <div className="flex flex-wrap items-center justify-end gap-2">
              <Button
                variant="secondary"
                size="sm"
                disabled={saveConsumer.isPending}
                onClick={() => setDraft(null)}
              >
                Cancel
              </Button>
              <Button
                variant="primary"
                size="sm"
                disabled={!validDraft || saveConsumer.isPending}
                loading={saveConsumer.isPending}
                onClick={() => saveConsumer.mutate()}
              >
                {draft.id ? "Save" : "Add"}
              </Button>
            </div>
          </div>
        ) : null}

        {consumers.isLoading ? (
          <LoadingState rows={2} />
        ) : consumers.error ? (
          <ErrorState
            error={consumers.error}
            onRetry={() => void consumers.refetch()}
          />
        ) : consumerRows.length === 0 ? (
          <EmptyState
            title="No consumers configured"
            description="Add a Worker consumer to process messages from this queue."
          />
        ) : (
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Worker</TableHead>
                <TableHead>Batch / Wait</TableHead>
                <TableHead>Retries</TableHead>
                <TableHead>Runtime stats</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {consumerRows.map((consumer, index) => {
                const id = consumer.consumer_id ?? "";
                const script =
                  ("script" in consumer && typeof consumer.script === "string"
                    ? consumer.script
                    : undefined) ??
                  ("script_name" in consumer &&
                  typeof consumer.script_name === "string"
                    ? consumer.script_name
                    : undefined) ??
                  id;
                const settings = consumer.settings;
                const waitMs =
                  settings &&
                  "max_wait_time_ms" in settings &&
                  typeof settings.max_wait_time_ms === "number"
                    ? settings.max_wait_time_ms
                    : 5000;
                const batchSize = settings?.batch_size ?? 10;
                const maxRetries = settings?.max_retries ?? 3;
                const retryDelay =
                  settings &&
                  "retry_delay" in settings &&
                  typeof settings.retry_delay === "number"
                    ? settings.retry_delay
                    : 0;
                const maxConcurrency =
                  settings &&
                  "max_concurrency" in settings &&
                  typeof settings.max_concurrency === "number"
                    ? settings.max_concurrency
                    : undefined;
                const dlq =
                  "dead_letter_queue" in consumer &&
                  typeof consumer.dead_letter_queue === "string"
                    ? consumer.dead_letter_queue
                    : "";
                const runtime = runtimeQueries[index]?.data;

                return (
                  <TableRow key={id}>
                    <TableCell className="font-mono text-xs font-medium">
                      {script}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {batchSize} msgs · {waitMs / 1000}s
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {maxRetries} retries
                      {dlq ? ` · DLQ ${dlq}` : ""}
                    </TableCell>
                    <TableCell className="text-xs">
                      {runtime ? (
                        <div className="flex flex-wrap gap-1.5">
                          <Badge tone="neutral">
                            Backlog {runtime.backlog_messages} (
                            {formatBytes(runtime.backlog_bytes)})
                          </Badge>
                          <Badge tone="info">
                            Ready {runtime.ready_messages}
                          </Badge>
                          <Badge tone="neutral">
                            Claimed {runtime.claimed_batches}b /{" "}
                            {runtime.claimed_messages}m
                          </Badge>
                          {runtime.dlq_pending > 0 ? (
                            <Badge tone="warning">
                              DLQ {runtime.dlq_pending}
                            </Badge>
                          ) : null}
                        </div>
                      ) : (
                        <span className="text-fg-muted">—</span>
                      )}
                    </TableCell>
                    <TableCell className="text-right">
                      <Menu.Root>
                        <Menu.Trigger
                          render={
                            <Button
                              variant="ghost"
                              size="icon"
                              aria-label={`Actions for ${script}`}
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
                                onClick={() =>
                                  setDraft({
                                    id,
                                    scriptName: script,
                                    batchSize: String(batchSize),
                                    waitSeconds: String(waitMs / 1000),
                                    maxRetries: String(maxRetries),
                                    retryDelay: String(retryDelay),
                                    maxConcurrency:
                                      maxConcurrency !== undefined
                                        ? String(maxConcurrency)
                                        : "",
                                    deadLetterQueue: dlq,
                                  })
                                }
                              >
                                <IconEdit size={15} />
                                Edit consumer
                              </Menu.Item>
                              <Menu.Item
                                className="text-danger data-[highlighted]:bg-danger-soft/50 flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                                onClick={() =>
                                  setDeleteTarget({ id, scriptName: script })
                                }
                              >
                                <IconTrash size={15} />
                                Delete consumer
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
        )}
      </CardContent>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete consumer ${deleteTarget?.scriptName ?? ""}`}
        description="Detaches this Worker consumer from the queue."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget?.scriptName ?? ""}
        requireMatchLabel="Worker name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.queues.consumers.delete(deleteTarget.id, {
              account_id: instanceId,
              queue_id: queueId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the consumer.");
            throw error;
          }
          await consumers.refetch();
          await onChanged();
          feedback.success("Consumer deleted.");
        }}
      />
    </Card>
  );
}
