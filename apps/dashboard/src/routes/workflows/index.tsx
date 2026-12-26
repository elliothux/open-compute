import { Menu } from "@base-ui/react/menu";
import { IconDotsVertical, IconPlus, IconTrash } from "@tabler/icons-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import {
  CatalogToolbar,
  DefinitionList,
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
import { formatDateTime } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/workflows/")({
  component: WorkflowsIndexPage,
});

function WorkflowsIndexPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [search, setSearch] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<string | null>(null);

  const workflows = useQuery({
    queryKey: queryKeys.workflows(instanceId, "list"),
    queryFn: ({ signal }) =>
      client!.workflows.list({ account_id: instanceId! }, { signal }),
    enabled,
  });

  const settings = useQuery({
    queryKey: queryKeys.workflows(instanceId, "settings"),
    queryFn: ({ signal }) =>
      client!.openCompute.workflows.settings(instanceId!, { signal }),
    enabled,
  });

  const rows = useMemo(() => {
    const items = workflows.data?.result ?? [];
    const term = search.trim().toLowerCase();
    if (!term) return items;
    return items.filter(
      (item) =>
        item.name.toLowerCase().includes(term) ||
        item.script_name.toLowerCase().includes(term) ||
        item.class_name.toLowerCase().includes(term),
    );
  }, [workflows.data, search]);

  return (
    <div className="grid gap-5">
      <PageHeader
        title="Workflows"
        description="Orchestrate durable multi-step Worker executions, inspect step history, and send events."
        actions={
          <Button
            variant="primary"
            onClick={() => void navigate({ to: "/workflows/new" })}
          >
            <IconPlus size={16} />
            Create workflow
          </Button>
        }
      />

      {settings.data ? (
        <Card>
          <CardContent className="pt-5">
            <DefinitionList
              items={[
                {
                  label: "Default success retention",
                  value: `${settings.data.default_retention.success_retention} seconds`,
                },
                {
                  label: "Default error retention",
                  value: `${settings.data.default_retention.error_retention} seconds`,
                },
              ]}
            />
          </CardContent>
        </Card>
      ) : null}

      <CatalogToolbar
        value={search}
        onChange={setSearch}
        placeholder="Search workflows"
        onRefresh={() => void workflows.refetch()}
        refreshing={workflows.isFetching}
      />

      {workflows.isLoading ? (
        <LoadingState />
      ) : workflows.error ? (
        <ErrorState
          error={workflows.error}
          onRetry={() => void workflows.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={search.trim() ? "No matching workflows" : "No workflows"}
          description="Register a workflow backed by a Worker exporting a WorkflowEntrypoint class."
          action={
            search.trim() ? undefined : (
              <Button
                variant="primary"
                onClick={() => void navigate({ to: "/workflows/new" })}
              >
                Create workflow
              </Button>
            )
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Workflow</TableHead>
                <TableHead>Worker script</TableHead>
                <TableHead>Class</TableHead>
                <TableHead>Instances</TableHead>
                <TableHead>Modified</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((workflow) => (
                <TableRow key={workflow.name}>
                  <TableCell className="font-medium">
                    <Link
                      to="/workflows/$workflowId"
                      params={{ workflowId: workflow.name }}
                      className="text-fg hover:text-accent hover:underline"
                    >
                      {workflow.name}
                    </Link>
                  </TableCell>
                  <TableCell className="font-mono text-xs">
                    {workflow.script_name}
                  </TableCell>
                  <TableCell className="font-mono text-xs">
                    {workflow.class_name}
                  </TableCell>
                  <TableCell>
                    <Badge tone="neutral">
                      {(workflow.instances?.running ?? 0) +
                        (workflow.instances?.queued ?? 0)}{" "}
                      active
                    </Badge>
                  </TableCell>
                  <TableCell className="text-fg-muted text-xs">
                    {formatDateTime(workflow.modified_on)}
                  </TableCell>
                  <TableCell className="text-right">
                    <Menu.Root>
                      <Menu.Trigger
                        render={
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Actions for ${workflow.name}`}
                          >
                            <IconDotsVertical size={16} />
                          </Button>
                        }
                      />
                      <Menu.Portal>
                        <Menu.Positioner sideOffset={4} className="z-50">
                          <Menu.Popup className="border-line bg-elevated min-w-44 rounded-lg border p-1 shadow-lg outline-none">
                            <Menu.Item
                              className="text-danger data-[highlighted]:bg-danger-soft/50 flex cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-sm outline-none"
                              onClick={() => setDeleteTarget(workflow.name)}
                            >
                              <IconTrash size={15} />
                              Delete workflow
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

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteTarget(null);
        }}
        title={`Delete ${deleteTarget ?? "workflow"}`}
        description="Deleting a workflow removes its definition and stops future triggers."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteTarget ?? ""}
        requireMatchLabel="Workflow name"
        onConfirm={async () => {
          if (!deleteTarget || !client || !instanceId) return;
          try {
            await client.workflows.delete(deleteTarget, {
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
        }}
      />
    </div>
  );
}
