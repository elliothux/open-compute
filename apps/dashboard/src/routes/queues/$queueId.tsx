import { IconEdit, IconSend, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  StatCard,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { CopyButton } from "../../components/ui/copy-button";
import { Dialog } from "../../components/ui/dialog";
import {
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { Input, Textarea } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import { Switch } from "../../components/ui/switch";
import { Tabs } from "../../components/ui/tabs";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys, queueQuery } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { QueueConsumersSection } from "./-consumers";

export const Route = createFileRoute("/queues/$queueId")({
  component: QueueDetailPage,
});

function parseMessageBody(
  body: string,
  contentType: "json" | "text",
): string | Record<string, unknown> | unknown[] {
  if (contentType === "text") return body;
  const parsed: unknown = JSON.parse(body);
  return parsed as Record<string, unknown>;
}

function QueueDetailPage() {
  const { queueId } = Route.useParams();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [tab, setTab] = useState<"messages" | "settings">("messages");
  const [messageBody, setMessageBody] = useState('{"hello":"world"}');
  const [messageType, setMessageType] = useState<"json" | "text">("json");
  const [messageDelay, setMessageDelay] = useState("0");
  const [batchJson, setBatchJson] = useState(
    '[\n  { "body": { "seq": 1 }, "content_type": "json" }\n]',
  );

  const [editingRetention, setEditingRetention] = useState(false);
  const [retentionDraft, setRetentionDraft] = useState("");
  const [editingDelay, setEditingDelay] = useState(false);
  const [delayDraft, setDelayDraft] = useState("");
  const [renameOpen, setRenameOpen] = useState(false);
  const [renameDraft, setRenameDraft] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);

  const queue = useQuery(queueQuery(client, instanceId, queueId));
  const metrics = useQuery({
    queryKey: queryKeys.queues(instanceId, queueId, "metrics"),
    queryFn: ({ signal }) =>
      client!.queues.getMetrics(
        queueId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled,
  });

  const queueName = queue.data?.queue_name ?? queueId;
  const settings = queue.data?.settings;
  const retentionSeconds = settings?.message_retention_period ?? 345600;
  const deliveryDelay = settings?.delivery_delay ?? 0;
  const deliveryPaused = settings?.delivery_paused ?? false;

  useEffect(() => {
    setDetailBreadcrumb({ path: `/queues/${queueId}`, name: queueName });
    return () => setDetailBreadcrumb(null);
  }, [queueId, queueName]);

  async function refreshAll() {
    await queryClient.invalidateQueries({
      queryKey: queryKeys.queues(instanceId),
    });
  }

  const updateSettings = useMutation({
    mutationFn: (patch: {
      queue_name?: string;
      delivery_delay?: number;
      delivery_paused?: boolean;
      message_retention_period?: number;
    }) =>
      client!.queues.update(queueId, {
        account_id: instanceId!,
        queue_name: patch.queue_name ?? queueName,
        settings: {
          delivery_delay: patch.delivery_delay ?? deliveryDelay,
          delivery_paused: patch.delivery_paused ?? deliveryPaused,
          message_retention_period:
            patch.message_retention_period ?? retentionSeconds,
        },
      }),
    onSuccess: async () => {
      setEditingRetention(false);
      setEditingDelay(false);
      setRenameOpen(false);
      await refreshAll();
      feedback.success("Queue updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update queue settings."),
  });

  const sendMessage = useMutation({
    mutationFn: () => {
      const delay = Number(messageDelay || "0");
      if (messageType === "text") {
        return client!.queues.messages.push(queueId, {
          account_id: instanceId!,
          content_type: "text",
          body: messageBody,
          ...(delay > 0 ? { delay_seconds: delay } : {}),
        });
      }
      return client!.queues.messages.push(queueId, {
        account_id: instanceId!,
        content_type: "json",
        body: parseMessageBody(messageBody, "json"),
        ...(delay > 0 ? { delay_seconds: delay } : {}),
      });
    },
    onSuccess: async () => {
      await metrics.refetch();
      feedback.success("Message enqueued.");
    },
    onError: (error) => feedback.failure(error, "Unable to enqueue message."),
  });

  const sendBatch = useMutation({
    mutationFn: () => {
      const parsed: unknown = JSON.parse(batchJson);
      if (!Array.isArray(parsed) || parsed.length === 0) {
        throw new Error("Provide a non-empty JSON array of messages.");
      }
      const messages = parsed.map((entry) => {
        if (
          typeof entry !== "object" ||
          entry === null ||
          Array.isArray(entry)
        ) {
          throw new Error("Each batch message must be a JSON object.");
        }
        const item = entry as {
          body?: unknown;
          content_type?: unknown;
          delay_seconds?: unknown;
        };
        const delay =
          typeof item.delay_seconds === "number"
            ? { delay_seconds: item.delay_seconds }
            : {};
        if (item.content_type === "text") {
          return {
            content_type: "text" as const,
            body:
              typeof item.body === "string"
                ? item.body
                : JSON.stringify(item.body ?? ""),
            ...delay,
          };
        }
        return {
          content_type: "json" as const,
          ...(item.body !== undefined ? { body: item.body } : {}),
          ...delay,
        };
      });
      return client!.queues.messages.bulkPush(queueId, {
        account_id: instanceId!,
        messages,
      });
    },
    onSuccess: async () => {
      await metrics.refetch();
      feedback.success("Message batch enqueued.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to enqueue message batch."),
  });

  if (queue.isLoading) return <LoadingState />;
  if (queue.error) {
    return (
      <ErrorState error={queue.error} onRetry={() => void queue.refetch()} />
    );
  }

  const parsedRetention = Number(retentionDraft);
  const retentionValid =
    Number.isInteger(parsedRetention) &&
    parsedRetention >= 60 &&
    parsedRetention <= 1209600 &&
    parsedRetention !== retentionSeconds;

  const parsedDelay = Number(delayDraft);
  const delayValid =
    Number.isInteger(parsedDelay) &&
    parsedDelay >= 0 &&
    parsedDelay <= 43200 &&
    parsedDelay !== deliveryDelay;

  const producers = queue.data?.producers ?? [];

  return (
    <div className="grid gap-6">
      <PageHeader
        title={queueName}
        description={
          <span className="inline-flex flex-wrap items-center gap-2 font-mono text-xs">
            <span>{queueId}</span>
            <CopyButton value={queueId} label="Copy ID" />
          </span>
        }
        actions={
          <Button
            variant="secondary"
            size="sm"
            onClick={() => void refreshAll()}
          >
            Refresh
          </Button>
        }
      />

      <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
        <StatCard
          label="Backlog messages"
          value={
            metrics.data?.backlog_count !== undefined
              ? String(metrics.data.backlog_count)
              : "0"
          }
        />
        <StatCard
          label="Delivery status"
          value={deliveryPaused ? "Paused" : "Active"}
        />
        <StatCard
          label="Producers"
          value={String(queue.data?.producers_total_count ?? producers.length)}
        />
        <StatCard
          label="Consumers"
          value={String(
            queue.data?.consumers_total_count ??
              queue.data?.consumers?.length ??
              0,
          )}
        />
      </div>

      <Tabs
        value={tab}
        onValueChange={(next) =>
          setTab(next === "settings" ? "settings" : "messages")
        }
        items={[
          { value: "messages", label: "Messages" },
          { value: "settings", label: "Settings" },
        ]}
      />

      {tab === "messages" ? (
        <div className="grid gap-5 lg:grid-cols-2">
          <Card>
            <CardHeader>
              <CardTitle>Send message</CardTitle>
            </CardHeader>
            <CardContent className="grid gap-3">
              <div className="flex items-center gap-2">
                {(["json", "text"] as const).map((kind) => (
                  <Button
                    key={kind}
                    variant={messageType === kind ? "primary" : "secondary"}
                    size="sm"
                    onClick={() => setMessageType(kind)}
                  >
                    {kind.toUpperCase()}
                  </Button>
                ))}
              </div>
              <Textarea
                label="Message body"
                rows={5}
                className="font-mono text-xs"
                value={messageBody}
                onChange={(event) => setMessageBody(event.target.value)}
              />
              <Input
                label="Delay (seconds)"
                type="number"
                min={0}
                value={messageDelay}
                onChange={(event) => setMessageDelay(event.target.value)}
              />
              <div>
                <Button
                  variant="primary"
                  loading={sendMessage.isPending}
                  onClick={() => sendMessage.mutate()}
                >
                  <IconSend size={15} />
                  Send message
                </Button>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Send batch</CardTitle>
            </CardHeader>
            <CardContent className="grid gap-3">
              <Textarea
                label="Messages JSON array"
                rows={7}
                className="font-mono text-xs"
                value={batchJson}
                onChange={(event) => setBatchJson(event.target.value)}
              />
              <div>
                <Button
                  variant="secondary"
                  loading={sendBatch.isPending}
                  onClick={() => sendBatch.mutate()}
                >
                  <IconSend size={15} />
                  Send batch
                </Button>
              </div>
            </CardContent>
          </Card>
        </div>
      ) : (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>
                <h2 className="text-base font-semibold">General</h2>
              </CardTitle>
              <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                  setRenameDraft(queueName);
                  setRenameOpen(true);
                }}
              >
                <IconEdit size={14} />
                Rename queue
              </Button>
            </CardHeader>
            <CardContent className="grid gap-5">
              <div className="border-line flex flex-wrap items-center justify-between gap-3 border-b pb-4">
                <div className="min-w-0">
                  <p className="text-fg text-sm font-medium">
                    Message retention
                  </p>
                  {!editingRetention ? (
                    <p className="text-fg-muted text-xs">
                      {retentionSeconds} seconds
                    </p>
                  ) : null}
                </div>
                {editingRetention ? (
                  <div className="flex flex-wrap items-end gap-2">
                    <Input
                      label="Message retention (seconds)"
                      type="number"
                      min={60}
                      max={1209600}
                      value={retentionDraft}
                      onChange={(event) =>
                        setRetentionDraft(event.target.value)
                      }
                    />
                    <Button
                      variant="primary"
                      size="sm"
                      disabled={!retentionValid || updateSettings.isPending}
                      loading={updateSettings.isPending}
                      onClick={() =>
                        updateSettings.mutate({
                          message_retention_period: parsedRetention,
                        })
                      }
                    >
                      Save
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => setEditingRetention(false)}
                    >
                      Cancel
                    </Button>
                  </div>
                ) : (
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => {
                      setRetentionDraft(String(retentionSeconds));
                      setEditingRetention(true);
                    }}
                  >
                    Edit message retention
                  </Button>
                )}
              </div>

              <div className="border-line flex flex-wrap items-center justify-between gap-3 border-b pb-4">
                <div className="min-w-0">
                  <p className="text-fg text-sm font-medium">Delivery delay</p>
                  {!editingDelay ? (
                    <p className="text-fg-muted text-xs">
                      {deliveryDelay} seconds
                    </p>
                  ) : null}
                </div>
                {editingDelay ? (
                  <div className="flex flex-wrap items-end gap-2">
                    <Input
                      label="Delivery delay (seconds)"
                      type="number"
                      min={0}
                      max={43200}
                      value={delayDraft}
                      onChange={(event) => setDelayDraft(event.target.value)}
                    />
                    <Button
                      variant="primary"
                      size="sm"
                      disabled={!delayValid || updateSettings.isPending}
                      loading={updateSettings.isPending}
                      onClick={() =>
                        updateSettings.mutate({ delivery_delay: parsedDelay })
                      }
                    >
                      Save
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => setEditingDelay(false)}
                    >
                      Cancel
                    </Button>
                  </div>
                ) : (
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => {
                      setDelayDraft(String(deliveryDelay));
                      setEditingDelay(true);
                    }}
                  >
                    Edit delivery delay
                  </Button>
                )}
              </div>

              <div className="flex items-center justify-between gap-3">
                <div>
                  <p className="text-fg text-sm font-medium">Pause delivery</p>
                  <p className="text-fg-muted text-xs">
                    Pause dispatching batches to attached consumers.
                  </p>
                </div>
                <Switch
                  aria-label="Pause delivery"
                  checked={deliveryPaused}
                  disabled={updateSettings.isPending}
                  onCheckedChange={(checked) =>
                    updateSettings.mutate({ delivery_paused: checked })
                  }
                />
              </div>
            </CardContent>
          </Card>

          <QueueConsumersSection queueId={queueId} onChanged={refreshAll} />

          <Card>
            <CardHeader>
              <CardTitle>Producers</CardTitle>
            </CardHeader>
            <CardContent>
              {producers.length === 0 ? (
                <EmptyState
                  title="No producers bound"
                  description="Bind this queue to a Worker in Worker Settings to produce messages."
                />
              ) : (
                <div className="flex flex-wrap gap-2">
                  {producers.map((producer, index) => (
                    <Badge key={index} tone="neutral">
                      {"script" in producer &&
                      typeof producer.script === "string"
                        ? producer.script
                        : producer.type}
                    </Badge>
                  ))}
                </div>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Delete queue</CardTitle>
              <Button
                variant="danger"
                size="sm"
                onClick={() => setDeleteOpen(true)}
              >
                <IconTrash size={14} />
                Delete
              </Button>
            </CardHeader>
            <CardContent>
              <p className="text-fg-muted text-sm">
                Permanently delete this queue and its pending messages.
              </p>
            </CardContent>
          </Card>
        </div>
      )}

      <Dialog
        open={renameOpen}
        onOpenChange={setRenameOpen}
        title="Rename queue"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={updateSettings.isPending}
              onClick={() => setRenameOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !renameDraft.trim() ||
                renameDraft.trim() === queueName ||
                updateSettings.isPending
              }
              loading={updateSettings.isPending}
              onClick={() =>
                updateSettings.mutate({ queue_name: renameDraft.trim() })
              }
            >
              Save name
            </Button>
          </>
        }
      >
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (
              renameDraft.trim() &&
              renameDraft.trim() !== queueName &&
              !updateSettings.isPending
            ) {
              updateSettings.mutate({ queue_name: renameDraft.trim() });
            }
          }}
        >
          <Input
            label="Queue name"
            value={renameDraft}
            onChange={(event) => setRenameDraft(event.target.value)}
            autoFocus
          />
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${queueName}`}
        description="Deleting this queue permanently removes queued messages."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={queueName}
        requireMatchLabel="Queue name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.queues.delete(queueId, { account_id: instanceId });
          } catch (error) {
            feedback.failure(error, "Unable to delete the queue.");
            throw error;
          }
          await refreshAll();
          feedback.success("Queue deleted.");
          await navigate({ to: "/queues" });
        }}
      />
    </div>
  );
}
