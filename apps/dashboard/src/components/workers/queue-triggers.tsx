import {
  IconExternalLink,
  IconPlus,
  IconSettings,
  IconTrash,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState, type FormEvent } from "react";
import type { QueueConsumer } from "@open-compute/sdk";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { Button } from "../ui/button";
import { Card, CardHeader, CardTitle } from "../ui/card";
import { Dialog } from "../ui/dialog";
import { ErrorState } from "../ui/empty-state";
import { Input } from "../ui/input";
import { Select } from "../ui/select";

interface QueueTriggerDraft {
  key: string;
  id?: string;
  originalQueueId?: string;
  queueId: string;
  batchSize: string;
  waitSeconds: string;
  maxRetries: string;
  retryDelay: string;
  maxConcurrency: string;
  deadLetterQueue: string;
}

function isValidInt(
  value: string,
  min: number,
  max: number,
  optional = false,
): boolean {
  return (
    (optional && value === "") ||
    (/^\d+$/.test(value) &&
      Number.isSafeInteger(Number(value)) &&
      Number(value) >= min &&
      Number(value) <= max)
  );
}

function isDraftValid(draft: QueueTriggerDraft): boolean {
  return (
    Boolean(draft.queueId) &&
    isValidInt(draft.batchSize, 1, 100) &&
    isValidInt(draft.waitSeconds, 0, 60) &&
    isValidInt(draft.maxRetries, 0, 100) &&
    isValidInt(draft.retryDelay, 0, 86_400) &&
    isValidInt(draft.maxConcurrency, 1, Number.MAX_SAFE_INTEGER, true)
  );
}

function createEmptyDraft(): QueueTriggerDraft {
  return {
    key: crypto.randomUUID(),
    queueId: "",
    batchSize: "10",
    waitSeconds: "5",
    maxRetries: "3",
    retryDelay: "0",
    maxConcurrency: "",
    deadLetterQueue: "",
  };
}

function fromConsumer(
  consumer: QueueConsumer,
  queueId: string,
): QueueTriggerDraft {
  return {
    key: consumer.consumer_id,
    id: consumer.consumer_id,
    originalQueueId: queueId,
    queueId,
    batchSize: String(consumer.settings.batch_size),
    waitSeconds: String(consumer.settings.max_wait_time_ms / 1000),
    maxRetries: String(consumer.settings.max_retries),
    retryDelay: String(consumer.settings.retry_delay),
    maxConcurrency: consumer.settings.max_concurrency
      ? String(consumer.settings.max_concurrency)
      : "",
    deadLetterQueue: consumer.dead_letter_queue ?? "",
  };
}

export function WorkerQueueTriggers({
  workerId,
  consumers,
}: {
  workerId: string;
  consumers: readonly QueueConsumer[];
}) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [drafts, setDrafts] = useState<QueueTriggerDraft[] | null>(null);
  const [editing, setEditing] = useState<QueueTriggerDraft | null>(null);
  const [sendToDlq, setSendToDlq] = useState(false);

  const queues = useQuery({
    queryKey: queryKeys.queues(instanceId),
    queryFn: ({ signal }) =>
      client!.queues.list({ account_id: instanceId! }, { signal }),
    enabled: client !== null && instanceId !== null,
  });

  const catalog = queues.data?.result ?? [];
  const committed = consumers.map((consumer) =>
    fromConsumer(
      consumer,
      catalog.find((queue) => queue.queue_name === consumer.queue_name)
        ?.queue_id ?? "",
    ),
  );
  const rows = drafts ?? committed;
  const used = rows.map((row) => row.queueId).filter(Boolean);
  const canSave =
    drafts !== null &&
    drafts.every(isDraftValid) &&
    new Set(used).size === used.length &&
    !queues.isLoading &&
    !queues.error &&
    committed.every((row) => Boolean(row.originalQueueId));

  const save = useMutation({
    mutationFn: async (next: QueueTriggerDraft[]) => {
      for (const consumer of consumers) {
        const prior = committed.find((row) => row.id === consumer.consumer_id);
        const current = next.find((row) => row.id === consumer.consumer_id);
        if (
          prior?.originalQueueId &&
          (!current || current.queueId !== prior.queueId)
        ) {
          await client!.queues.consumers.delete(consumer.consumer_id, {
            account_id: instanceId!,
            queue_id: prior.originalQueueId,
          });
        }
      }
      for (const row of next) {
        const prior = committed.find((item) => item.id === row.id);
        if (prior && JSON.stringify(prior) === JSON.stringify(row)) continue;
        const body = {
          account_id: instanceId!,
          type: "worker" as const,
          script_name: workerId,
          dead_letter_queue: row.deadLetterQueue,
          settings: {
            batch_size: Number(row.batchSize),
            max_wait_time_ms: Number(row.waitSeconds) * 1000,
            max_retries: Number(row.maxRetries),
            retry_delay: Number(row.retryDelay),
            ...(row.maxConcurrency
              ? { max_concurrency: Number(row.maxConcurrency) }
              : {}),
          },
        };
        if (row.id && prior?.queueId === row.queueId) {
          await client!.queues.consumers.update(row.id, {
            ...body,
            queue_id: row.queueId,
          });
        } else {
          await client!.queues.consumers.create(row.queueId, body);
        }
      }
    },
    onSuccess: async () => {
      setDrafts(null);
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: queryKeys.workers(instanceId, workerId, "queue-consumers"),
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeys.queues(instanceId),
        }),
      ]);
      feedback.success("Queue triggers saved.");
    },
    onError: async (error) => {
      setDrafts(null);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.workers(instanceId, workerId, "queue-consumers"),
      });
      feedback.failure(error, "Unable to save Queue triggers.");
    },
  });

  function updateRow(
    key: string,
    field: keyof QueueTriggerDraft,
    value: string,
  ) {
    setDrafts((current) =>
      (current ?? committed).map((row) =>
        row.key === key ? { ...row, [field]: value } : row,
      ),
    );
  }

  function handleSaveProcessing(event: FormEvent) {
    event.preventDefault();
    if (
      !editing ||
      !isDraftValid(editing) ||
      (sendToDlq && !editing.deadLetterQueue.trim())
    ) {
      return;
    }
    setDrafts((current) =>
      (current ?? committed).map((row) =>
        row.key === editing.key ? editing : row,
      ),
    );
    setEditing(null);
  }

  return (
    <>
      <Card className="overflow-hidden">
        <CardHeader>
          <CardTitle>Queues</CardTitle>
          <Button
            variant="secondary"
            size="sm"
            disabled={queues.isLoading || save.isPending}
            onClick={() => {
              save.reset();
              setDrafts([...(drafts ?? committed), createEmptyDraft()]);
            }}
          >
            <IconPlus size={14} /> Add
          </Button>
        </CardHeader>
        <div className="grid gap-2.5 p-4">
          {queues.error ? (
            <ErrorState error={queues.error} />
          ) : rows.length > 0 ? (
            rows.map((row) => (
              <div
                key={row.key}
                className="border-line bg-subtle/40 grid items-center gap-2 rounded-lg border p-2.5 sm:grid-cols-[minmax(0,1fr)_auto_auto_auto]"
              >
                <Select
                  aria-label="Queue"
                  placeholder="Select a Queue"
                  value={row.queueId}
                  options={catalog
                    .filter((q) => Boolean(q.queue_id))
                    .map((q) => ({
                      label: q.queue_name ?? q.queue_id!,
                      value: q.queue_id!,
                    }))}
                  onValueChange={(value) =>
                    updateRow(row.key, "queueId", value)
                  }
                />
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={!row.queueId}
                  onClick={() => {
                    setSendToDlq(Boolean(row.deadLetterQueue));
                    setEditing({ ...row });
                  }}
                >
                  <IconSettings size={15} /> Message processing
                </Button>
                {row.queueId ? (
                  <Link
                    to="/queues/$queueId"
                    params={{ queueId: row.queueId }}
                    className="border-line bg-surface text-fg hover:bg-subtle inline-flex h-8 items-center justify-center gap-1.5 rounded-md border px-2.5 text-xs font-medium"
                  >
                    <IconExternalLink size={14} /> Queue details
                  </Link>
                ) : (
                  <Button variant="secondary" size="sm" disabled>
                    Queue details
                  </Button>
                )}
                <Button
                  variant="ghost"
                  size="icon"
                  aria-label={`Remove Queue trigger ${row.queueId || row.key}`}
                  onClick={() => {
                    save.reset();
                    setDrafts((current) =>
                      (current ?? committed).filter(
                        (item) => item.key !== row.key,
                      ),
                    );
                  }}
                >
                  <IconTrash size={15} />
                </Button>
              </div>
            ))
          ) : (
            <p className="text-fg-muted text-sm">
              No Queue consumers configured.
            </p>
          )}
        </div>
      </Card>

      {drafts !== null ? (
        <div className="border-line-strong bg-elevated fixed inset-x-4 bottom-4 z-40 mx-auto flex max-w-md items-center justify-between gap-3 rounded-xl border px-4 py-3 shadow-xl">
          <span className="text-fg text-sm font-medium">Unsaved changes</span>
          <div className="flex gap-2">
            <Button
              variant="secondary"
              size="sm"
              disabled={save.isPending}
              onClick={() => setDrafts(null)}
            >
              Discard
            </Button>
            <Button
              variant="primary"
              size="sm"
              disabled={!canSave || save.isPending}
              onClick={() => save.mutate(drafts)}
            >
              {save.isPending ? "Saving…" : "Save"}
            </Button>
          </div>
        </div>
      ) : null}

      <Dialog
        open={editing !== null}
        onOpenChange={(open) => {
          if (!open) setEditing(null);
        }}
        size="md"
        title="Message processing"
        description={`Configure message batching, retries, and dead-letter handling for ${catalog.find((q) => q.queue_id === editing?.queueId)?.queue_name ?? "this Queue"}.`}
      >
        {editing ? (
          <form className="grid gap-3.5" onSubmit={handleSaveProcessing}>
            <Input
              label="Batch size"
              type="number"
              min={1}
              max={100}
              value={editing.batchSize}
              onChange={(event) =>
                setEditing({ ...editing, batchSize: event.target.value })
              }
            />
            <Input
              label="Message wait time (seconds)"
              type="number"
              min={0}
              max={60}
              value={editing.waitSeconds}
              onChange={(event) =>
                setEditing({ ...editing, waitSeconds: event.target.value })
              }
            />
            <Input
              label="Message retries"
              type="number"
              min={0}
              max={100}
              value={editing.maxRetries}
              onChange={(event) =>
                setEditing({ ...editing, maxRetries: event.target.value })
              }
            />
            <Input
              label="Retry delay (seconds)"
              type="number"
              min={0}
              max={86400}
              value={editing.retryDelay}
              onChange={(event) =>
                setEditing({ ...editing, retryDelay: event.target.value })
              }
            />
            <Input
              label="Maximum consumer concurrency"
              type="number"
              min={1}
              placeholder="Automatic (recommended)"
              value={editing.maxConcurrency}
              onChange={(event) =>
                setEditing({ ...editing, maxConcurrency: event.target.value })
              }
            />
            <fieldset className="grid gap-2">
              <legend className="text-fg mb-1 text-sm font-medium">
                On message failure
              </legend>
              <label className="text-fg flex items-center gap-2 text-sm">
                <input
                  type="radio"
                  name="failure"
                  checked={!sendToDlq}
                  onChange={() => {
                    setSendToDlq(false);
                    setEditing({ ...editing, deadLetterQueue: "" });
                  }}
                />
                Drop permanently
              </label>
              <label className="text-fg flex items-center gap-2 text-sm">
                <input
                  type="radio"
                  name="failure"
                  checked={sendToDlq}
                  onChange={() => setSendToDlq(true)}
                />
                Send to dead-letter queue
              </label>
            </fieldset>
            {sendToDlq ? (
              <Select
                label="Dead-letter queue"
                placeholder="Select a Queue"
                value={editing.deadLetterQueue}
                options={catalog
                  .filter(
                    (q) =>
                      q.queue_id !== editing.queueId && Boolean(q.queue_name),
                  )
                  .map((q) => ({
                    label: q.queue_name!,
                    value: q.queue_name!,
                  }))}
                onValueChange={(value) =>
                  setEditing({ ...editing, deadLetterQueue: value })
                }
              />
            ) : null}
            <div className="flex justify-end gap-2 pt-2">
              <Button variant="secondary" onClick={() => setEditing(null)}>
                Cancel
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={
                  !isDraftValid(editing) ||
                  (sendToDlq && !editing.deadLetterQueue.trim())
                }
              >
                Update
              </Button>
            </div>
          </form>
        ) : null}
      </Dialog>
    </>
  );
}
