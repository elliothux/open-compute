import {
  IconEdit,
  IconPlayerPause,
  IconPlayerPlay,
  IconRefresh,
  IconSend,
  IconSquare,
  IconTrash,
} from "@tabler/icons-react";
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
} from "../../components/ui/card";
import { CodeViewer } from "../../components/ui/code-viewer";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { Dialog } from "../../components/ui/dialog";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../../components/ui/empty-state";
import { Input, Textarea } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { Tabs } from "../../components/ui/tabs";
import { formatDateTime } from "../../lib/format";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys, workflowQuery } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

type WorkflowTab = "instances" | "versions" | "settings";
type WorkflowInstanceAction = "pause" | "resume" | "terminate" | "restart";

export const Route = createFileRoute("/workflows/$workflowId")({
  component: WorkflowDetailPage,
});

function statusTone(
  status?: string,
): "success" | "info" | "warning" | "danger" | "neutral" {
  if (status === "complete") return "success";
  if (status === "running" || status === "queued" || status === "waiting") {
    return "info";
  }
  if (status === "paused") return "warning";
  if (status === "errored" || status === "terminated") return "danger";
  return "neutral";
}

function WorkflowDetailPage() {
  const { workflowId } = Route.useParams();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [tab, setTab] = useState<WorkflowTab>("instances");
  const [selectedInstanceId, setSelectedInstanceId] = useState<string | null>(
    null,
  );
  const [selectedVersionId, setSelectedVersionId] = useState<string | null>(
    null,
  );

  const [createInstanceOpen, setCreateInstanceOpen] = useState(false);
  const [newInstanceId, setNewInstanceId] = useState("");
  const [newInstanceParams, setNewInstanceParams] = useState("{}");

  const [bulkOpen, setBulkOpen] = useState(false);
  const [bulkJson, setBulkJson] = useState('[\n  { "params": {} }\n]');

  const [eventType, setEventType] = useState("");
  const [eventPayload, setEventPayload] = useState("{}");

  const [editDefOpen, setEditDefOpen] = useState(false);
  const [editScriptName, setEditScriptName] = useState("");
  const [editClassName, setEditClassName] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [terminateOpen, setTerminateOpen] = useState(false);

  const workflow = useQuery(workflowQuery(client, instanceId, workflowId));
  const settings = useQuery({
    queryKey: queryKeys.workflows(instanceId, "settings"),
    queryFn: ({ signal }) =>
      client!.openCompute.workflows.settings(instanceId!, { signal }),
    enabled: enabled && tab === "settings",
  });

  const instances = useQuery({
    queryKey: queryKeys.workflows(
      instanceId,
      "detail",
      workflowId,
      "instances",
    ),
    queryFn: ({ signal }) =>
      client!.workflows.instances.list(
        workflowId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && tab === "instances",
  });

  const instanceDetail = useQuery({
    queryKey: queryKeys.workflows(
      instanceId,
      "detail",
      workflowId,
      "instance",
      selectedInstanceId,
    ),
    queryFn: ({ signal }) =>
      client!.workflows.instances.get(
        selectedInstanceId!,
        { account_id: instanceId!, workflow_name: workflowId },
        { signal },
      ),
    enabled: enabled && selectedInstanceId !== null,
  });

  const versions = useQuery({
    queryKey: queryKeys.workflows(instanceId, "detail", workflowId, "versions"),
    queryFn: ({ signal }) =>
      client!.workflows.versions.list(
        workflowId,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && tab === "versions",
  });

  const versionDetail = useQuery({
    queryKey: queryKeys.workflows(
      instanceId,
      "detail",
      workflowId,
      "version",
      selectedVersionId,
    ),
    queryFn: ({ signal }) =>
      client!.workflows.versions.get(
        selectedVersionId!,
        { account_id: instanceId!, workflow_name: workflowId },
        { signal },
      ),
    enabled: enabled && selectedVersionId !== null,
  });

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/workflows/${workflowId}`,
      name: workflowId,
    });
    return () => setDetailBreadcrumb(null);
  }, [workflowId]);

  const createInstance = useMutation({
    mutationFn: () => {
      const trimmedParams = newInstanceParams.trim();
      const params = trimmedParams
        ? JSON.stringify(JSON.parse(trimmedParams) as unknown)
        : undefined;
      return client!.workflows.instances.create(workflowId, {
        account_id: instanceId!,
        ...(newInstanceId.trim() ? { instance_id: newInstanceId.trim() } : {}),
        ...(params !== undefined ? { params } : {}),
      });
    },
    onSuccess: async (created) => {
      setCreateInstanceOpen(false);
      setNewInstanceId("");
      setNewInstanceParams("{}");
      await instances.refetch();
      if (created.id) setSelectedInstanceId(created.id);
      feedback.success("Workflow instance created.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create workflow instance."),
  });

  const bulkCreate = useMutation({
    mutationFn: () => {
      const parsed: unknown = JSON.parse(bulkJson);
      if (!Array.isArray(parsed) || parsed.length === 0) {
        throw new Error("Provide a non-empty JSON array of instance payloads.");
      }
      const body = parsed.map((entry) => {
        if (
          typeof entry !== "object" ||
          entry === null ||
          Array.isArray(entry)
        ) {
          throw new Error("Each batch item must be a JSON object.");
        }
        const item = entry as { instance_id?: unknown; params?: unknown };
        return {
          ...(typeof item.instance_id === "string" && item.instance_id.trim()
            ? { instance_id: item.instance_id.trim() }
            : {}),
          ...(item.params !== undefined
            ? {
                params:
                  typeof item.params === "string"
                    ? item.params
                    : JSON.stringify(item.params),
              }
            : {}),
        };
      });
      return client!.workflows.instances.bulk(workflowId, {
        account_id: instanceId!,
        body,
      });
    },
    onSuccess: async () => {
      setBulkOpen(false);
      await instances.refetch();
      feedback.success("Bulk workflow instances queued.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to bulk-create workflow instances."),
  });

  const editStatus = useMutation({
    mutationFn: (status: WorkflowInstanceAction) =>
      client!.workflows.instances.status.edit(selectedInstanceId!, {
        account_id: instanceId!,
        workflow_name: workflowId,
        status,
      }),
    onSuccess: async (_data, status) => {
      await instanceDetail.refetch();
      await instances.refetch();
      feedback.success(`Instance ${status} requested.`);
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update instance status."),
  });

  const sendEvent = useMutation({
    mutationFn: () => {
      const payload = eventPayload.trim()
        ? (JSON.parse(eventPayload.trim()) as unknown)
        : {};
      return client!.workflows.instances.events.create(eventType.trim(), {
        account_id: instanceId!,
        workflow_name: workflowId,
        instance_id: selectedInstanceId!,
        body: payload,
      });
    },
    onSuccess: async () => {
      setEventType("");
      setEventPayload("{}");
      await instanceDetail.refetch();
      feedback.success("Event delivered to workflow instance.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to send workflow event."),
  });

  const saveDefinition = useMutation({
    mutationFn: () =>
      client!.workflows.update(workflowId, {
        account_id: instanceId!,
        script_name: editScriptName.trim(),
        class_name: editClassName.trim(),
      }),
    onSuccess: async () => {
      setEditDefOpen(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.workflows(instanceId),
      });
      feedback.success("Workflow definition updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update workflow definition."),
  });

  if (workflow.isLoading) return <LoadingState />;
  if (workflow.error) {
    return (
      <ErrorState
        error={workflow.error}
        onRetry={() => void workflow.refetch()}
      />
    );
  }

  const wf = workflow.data;
  const instanceRows = instances.data?.result ?? [];
  const versionRows = versions.data?.result ?? [];

  return (
    <div className="grid gap-6">
      <PageHeader
        title={wf?.name ?? workflowId}
        description={
          wf ? `${wf.script_name} · ${wf.class_name}` : "Workflow definition"
        }
        actions={
          <Button
            variant="secondary"
            size="sm"
            onClick={() =>
              void queryClient.invalidateQueries({
                queryKey: queryKeys.workflows(instanceId, "detail", workflowId),
              })
            }
          >
            <IconRefresh size={14} />
            Refresh
          </Button>
        }
      />

      <Tabs
        value={tab}
        onValueChange={(next) =>
          setTab(
            next === "versions" || next === "settings" ? next : "instances",
          )
        }
        items={[
          { value: "instances", label: "Instances" },
          { value: "versions", label: "Versions" },
          { value: "settings", label: "Settings" },
        ]}
      />

      {tab === "instances" ? (
        <div className="grid gap-5">
          <Section
            title="Instances"
            actions={
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => setBulkOpen(true)}
                >
                  Bulk create
                </Button>
                <Button
                  variant="primary"
                  size="sm"
                  onClick={() => {
                    setNewInstanceId("");
                    setNewInstanceParams("{}");
                    setCreateInstanceOpen(true);
                  }}
                >
                  Create instance
                </Button>
              </div>
            }
          >
            {instances.isLoading ? (
              <LoadingState rows={3} />
            ) : instances.error ? (
              <ErrorState
                error={instances.error}
                onRetry={() => void instances.refetch()}
              />
            ) : instanceRows.length === 0 ? (
              <EmptyState
                title="No workflow instances"
                description="Trigger a workflow instance to inspect durable step execution."
              />
            ) : (
              <Card className="overflow-hidden">
                <Table className="min-w-xl">
                  <TableHeader>
                    <TableRow>
                      <TableHead>Instance ID</TableHead>
                      <TableHead>Status</TableHead>
                      <TableHead>Version</TableHead>
                      <TableHead>Created</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {instanceRows.map((item) => (
                      <TableRow
                        key={item.id}
                        className="cursor-pointer"
                        onClick={() => setSelectedInstanceId(item.id)}
                      >
                        <TableCell className="text-accent font-mono text-xs font-medium">
                          {item.id}
                        </TableCell>
                        <TableCell>
                          <Badge tone={statusTone(item.status)}>
                            {item.status}
                          </Badge>
                        </TableCell>
                        <TableCell className="text-fg-muted font-mono text-xs">
                          {item.version_id}
                        </TableCell>
                        <TableCell className="text-fg-muted text-xs">
                          {formatDateTime(item.created_on)}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </Card>
            )}
          </Section>

          {selectedInstanceId ? (
            <Card>
              <CardHeader>
                <div>
                  <CardTitle>Instance {selectedInstanceId}</CardTitle>
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  {(
                    [
                      ["pause", "Pause", IconPlayerPause],
                      ["resume", "Resume", IconPlayerPlay],
                      ["restart", "Restart", IconRefresh],
                      ["terminate", "Terminate", IconSquare],
                    ] as const
                  ).map(([action, label, Icon]) => (
                    <Button
                      key={action}
                      variant={action === "terminate" ? "danger" : "secondary"}
                      size="sm"
                      disabled={editStatus.isPending}
                      onClick={() => {
                        if (action === "terminate") {
                          setTerminateOpen(true);
                        } else {
                          editStatus.mutate(action);
                        }
                      }}
                    >
                      <Icon size={14} />
                      {label}
                    </Button>
                  ))}
                </div>
              </CardHeader>
              <CardContent className="grid gap-5">
                {instanceDetail.isLoading ? (
                  <LoadingState rows={3} />
                ) : instanceDetail.error ? (
                  <ErrorState error={instanceDetail.error} />
                ) : instanceDetail.data ? (
                  <>
                    <DefinitionList
                      items={[
                        {
                          label: "Status",
                          value: (
                            <Badge
                              tone={statusTone(instanceDetail.data.status)}
                            >
                              {instanceDetail.data.status}
                            </Badge>
                          ),
                        },
                        {
                          label: "Version",
                          value: (
                            <code className="font-mono text-xs">
                              {instanceDetail.data.versionId}
                            </code>
                          ),
                        },
                        {
                          label: "Started",
                          value: formatDateTime(instanceDetail.data.start),
                        },
                        {
                          label: "Ended",
                          value: formatDateTime(instanceDetail.data.end),
                        },
                      ]}
                    />

                    <div className="grid gap-2">
                      <h3 className="text-fg text-sm font-semibold">
                        Step history ({instanceDetail.data.steps.length})
                      </h3>
                      <CodeViewer
                        code={JSON.stringify(
                          {
                            params: instanceDetail.data.params,
                            output: instanceDetail.data.output,
                            error: instanceDetail.data.error,
                            steps: instanceDetail.data.steps,
                          },
                          null,
                          2,
                        )}
                        language="json"
                        maxHeightClassName="max-h-96"
                      />
                    </div>

                    <div className="border-line bg-subtle/40 grid gap-3 rounded-xl border p-4">
                      <h3 className="text-fg text-sm font-semibold">
                        Send event
                      </h3>
                      <div className="grid gap-3 md:grid-cols-2">
                        <Input
                          label="Event type"
                          placeholder="approval-received"
                          value={eventType}
                          onChange={(event) => setEventType(event.target.value)}
                        />
                        <Input
                          label="Event payload (JSON)"
                          value={eventPayload}
                          onChange={(event) =>
                            setEventPayload(event.target.value)
                          }
                        />
                      </div>
                      <div>
                        <Button
                          variant="primary"
                          size="sm"
                          disabled={!eventType.trim() || sendEvent.isPending}
                          loading={sendEvent.isPending}
                          onClick={() => sendEvent.mutate()}
                        >
                          <IconSend size={14} />
                          Send event
                        </Button>
                      </div>
                    </div>
                  </>
                ) : null}
              </CardContent>
            </Card>
          ) : null}
        </div>
      ) : null}

      {tab === "versions" ? (
        <div className="grid gap-5">
          {versions.isLoading ? (
            <LoadingState rows={3} />
          ) : versions.error ? (
            <ErrorState
              error={versions.error}
              onRetry={() => void versions.refetch()}
            />
          ) : versionRows.length === 0 ? (
            <EmptyState
              title="No workflow versions"
              description="Versions are recorded when workflow definitions are updated."
            />
          ) : (
            <Card className="overflow-hidden">
              <Table className="min-w-xl">
                <TableHeader>
                  <TableRow>
                    <TableHead>Version ID</TableHead>
                    <TableHead>Class</TableHead>
                    <TableHead>Created</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {versionRows.map((version) => (
                    <TableRow
                      key={version.id}
                      className="cursor-pointer"
                      onClick={() => setSelectedVersionId(version.id)}
                    >
                      <TableCell className="text-accent font-mono text-xs">
                        {version.id}
                      </TableCell>
                      <TableCell className="font-mono text-xs">
                        {version.class_name}
                      </TableCell>
                      <TableCell className="text-fg-muted text-xs">
                        {formatDateTime(version.created_on)}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </Card>
          )}

          {selectedVersionId ? (
            <Card>
              <CardHeader>
                <CardTitle>Version {selectedVersionId}</CardTitle>
              </CardHeader>
              <CardContent>
                {versionDetail.isLoading ? (
                  <LoadingState rows={2} />
                ) : versionDetail.error ? (
                  <ErrorState error={versionDetail.error} />
                ) : (
                  <CodeViewer
                    code={JSON.stringify(versionDetail.data ?? {}, null, 2)}
                    language="json"
                  />
                )}
              </CardContent>
            </Card>
          ) : null}
        </div>
      ) : null}

      {tab === "settings" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>Definition</CardTitle>
              <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                  setEditScriptName(wf?.script_name ?? "");
                  setEditClassName(wf?.class_name ?? "");
                  setEditDefOpen(true);
                }}
              >
                <IconEdit size={14} />
                Edit definition
              </Button>
            </CardHeader>
            <CardContent>
              <DefinitionList
                items={[
                  { label: "Workflow name", value: wf?.name ?? workflowId },
                  {
                    label: "Worker script",
                    value: (
                      <code className="font-mono text-xs">
                        {wf?.script_name ?? "—"}
                      </code>
                    ),
                  },
                  {
                    label: "Exported class",
                    value: (
                      <code className="font-mono text-xs">
                        {wf?.class_name ?? "—"}
                      </code>
                    ),
                  },
                  {
                    label: "Default success retention",
                    value: settings.data
                      ? `${settings.data.default_retention.success_retention} seconds`
                      : "—",
                  },
                  {
                    label: "Default error retention",
                    value: settings.data
                      ? `${settings.data.default_retention.error_retention} seconds`
                      : "—",
                  },
                  {
                    label: "Modified",
                    value: formatDateTime(wf?.modified_on),
                  },
                ]}
              />
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Delete workflow</CardTitle>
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
                Permanently delete this workflow definition.
              </p>
            </CardContent>
          </Card>
        </div>
      ) : null}

      <Dialog
        open={createInstanceOpen}
        onOpenChange={setCreateInstanceOpen}
        title="Create workflow instance"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={createInstance.isPending}
              onClick={() => setCreateInstanceOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              loading={createInstance.isPending}
              onClick={() => createInstance.mutate()}
            >
              Create
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          <Input
            label="Instance ID (optional)"
            placeholder="Auto-generated if empty"
            value={newInstanceId}
            onChange={(event) => setNewInstanceId(event.target.value)}
          />
          <Textarea
            label="Params (JSON)"
            rows={4}
            className="font-mono text-xs"
            value={newInstanceParams}
            onChange={(event) => setNewInstanceParams(event.target.value)}
          />
        </div>
      </Dialog>

      <Dialog
        open={bulkOpen}
        onOpenChange={setBulkOpen}
        title="Bulk create workflow instances"
        size="md"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={bulkCreate.isPending}
              onClick={() => setBulkOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              loading={bulkCreate.isPending}
              onClick={() => bulkCreate.mutate()}
            >
              Create batch
            </Button>
          </>
        }
      >
        <Textarea
          label="Instances JSON array"
          rows={6}
          className="font-mono text-xs"
          value={bulkJson}
          onChange={(event) => setBulkJson(event.target.value)}
        />
      </Dialog>

      <Dialog
        open={editDefOpen}
        onOpenChange={setEditDefOpen}
        title="Edit workflow definition"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={saveDefinition.isPending}
              onClick={() => setEditDefOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !editScriptName.trim() ||
                !editClassName.trim() ||
                saveDefinition.isPending
              }
              loading={saveDefinition.isPending}
              onClick={() => saveDefinition.mutate()}
            >
              Save definition
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          <Input
            label="Worker script"
            value={editScriptName}
            onChange={(event) => setEditScriptName(event.target.value)}
          />
          <Input
            label="Exported class"
            value={editClassName}
            onChange={(event) => setEditClassName(event.target.value)}
          />
        </div>
      </Dialog>

      <ConfirmDialog
        open={terminateOpen}
        onOpenChange={setTerminateOpen}
        title={`Terminate ${selectedInstanceId ?? "instance"}`}
        description={`Terminating workflow instance "${selectedInstanceId ?? ""}" stops its execution permanently.`}
        confirmLabel="Terminate"
        tone="danger"
        loading={editStatus.isPending}
        onConfirm={async () => {
          await editStatus.mutateAsync("terminate");
        }}
      />

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${workflowId}`}
        description="Deleting a workflow permanently removes its definition."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={workflowId}
        requireMatchLabel="Workflow name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.workflows.delete(workflowId, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the workflow.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.workflows(instanceId),
          });
          feedback.success("Workflow deleted.");
          await navigate({ to: "/workflows" });
        }}
      />
    </div>
  );
}
