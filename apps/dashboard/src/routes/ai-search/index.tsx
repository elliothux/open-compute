import { IconEdit, IconPlus, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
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
import { Dialog } from "../../components/ui/dialog";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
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
import { formatDateTime } from "../../lib/format";
import { formatApiError } from "../../lib/management-client";
import {
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  useAuth,
} from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { AiSearchPlayground } from "./-playground";

type OverviewSection = "instances" | "playground" | "settings";

export const Route = createFileRoute("/ai-search/")({
  validateSearch: (search: Record<string, unknown>): { namespace?: string } =>
    typeof search.namespace === "string" && search.namespace.trim()
      ? { namespace: search.namespace }
      : {},
  component: AiSearchIndexPage,
});

function AiSearchIndexPage() {
  const { namespace: searchNamespace } = Route.useSearch();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [section, setSection] = useState<OverviewSection>("instances");
  const [createNsOpen, setCreateNsOpen] = useState(false);
  const [newNsName, setNewNsName] = useState("");
  const [newNsDesc, setNewNsDesc] = useState("");

  const [editingDesc, setEditingDesc] = useState(false);
  const [descDraft, setDescDraft] = useState("");
  const [deleteNsOpen, setDeleteNsOpen] = useState(false);

  const namespaces = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "namespaces"),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.list({ account_id: instanceId! }, { signal }),
    enabled,
  });

  const nsList = namespaces.data?.result ?? [];
  const activeNamespace =
    (searchNamespace && nsList.some((ns) => ns.name === searchNamespace)
      ? searchNamespace
      : nsList[0]?.name) ?? "";

  const namespaceDetail = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "namespace", activeNamespace),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.read(
        activeNamespace,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && Boolean(activeNamespace),
  });

  const instances = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "instances", activeNamespace),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.list(
        activeNamespace,
        { account_id: instanceId!, per_page: 100 },
        { signal },
      ),
    enabled:
      enabled &&
      Boolean(activeNamespace) &&
      (section === "instances" || section === "playground"),
  });

  const createNamespace = useMutation({
    mutationFn: async () => {
      const generation = getInstanceGeneration();
      const targetInstanceId = instanceId!;
      const created = await client!.aiSearch.namespaces.create({
        account_id: targetInstanceId,
        name: newNsName.trim(),
        ...(newNsDesc.trim() ? { description: newNsDesc.trim() } : {}),
      });
      return { created, generation, targetInstanceId };
    },
    onSuccess: async ({ created, generation, targetInstanceId }) => {
      if (!isCurrentInstanceGeneration(generation)) return;
      setCreateNsOpen(false);
      setNewNsName("");
      setNewNsDesc("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.aiSearch(targetInstanceId),
      });
      if (!isCurrentInstanceGeneration(generation)) return;
      feedback.success("AI Search namespace created.");
      await navigate({
        to: "/ai-search",
        search: { namespace: created.name },
      });
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create AI Search namespace."),
  });

  const saveDescription = useMutation({
    mutationFn: () =>
      client!.aiSearch.namespaces.update(activeNamespace, {
        account_id: instanceId!,
        description: descDraft.trim(),
      }),
    onSuccess: async () => {
      setEditingDesc(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.aiSearch(instanceId),
      });
      feedback.success("Namespace description updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update namespace description."),
  });

  function selectNamespace(next: string) {
    setEditingDesc(false);
    void navigate({
      to: "/ai-search",
      search: next ? { namespace: next } : {},
    });
  }

  return (
    <div className="grid gap-6">
      <PageHeader
        title="AI Search"
        description="Organize retrieval namespaces, index documents, and test search and chat completions."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="secondary"
              onClick={() => {
                setNewNsName("");
                setNewNsDesc("");
                setCreateNsOpen(true);
              }}
            >
              <IconPlus size={15} />
              Create namespace
            </Button>
            <Button
              variant="primary"
              disabled={!activeNamespace}
              onClick={() =>
                void navigate({
                  to: "/ai-search/new",
                  search: activeNamespace ? { namespace: activeNamespace } : {},
                })
              }
            >
              <IconPlus size={15} />
              Create instance
            </Button>
          </div>
        }
      />

      {namespaces.isLoading ? (
        <LoadingState />
      ) : namespaces.error ? (
        <ErrorState
          error={namespaces.error}
          onRetry={() => void namespaces.refetch()}
        />
      ) : nsList.length === 0 ? (
        <EmptyState
          title="No AI Search namespaces"
          description="Create a namespace before creating AI Search instances."
          action={
            <Button variant="primary" onClick={() => setCreateNsOpen(true)}>
              Create namespace
            </Button>
          }
        />
      ) : (
        <>
          <div className="flex flex-wrap items-end justify-between gap-4">
            <label className="text-fg grid min-w-60 gap-1.5 text-sm font-medium">
              <span>Namespace</span>
              <select
                aria-label="Namespace"
                value={activeNamespace}
                onChange={(event) => selectNamespace(event.target.value)}
                className="border-line-strong bg-surface text-fg h-9 rounded-lg border px-3 text-sm"
              >
                {nsList.map((ns) => (
                  <option key={ns.name} value={ns.name}>
                    {ns.name}
                  </option>
                ))}
              </select>
            </label>

            <div className="flex flex-wrap items-center gap-2">
              {(
                [
                  ["instances", "Instances"],
                  ["playground", "Playground"],
                  ["settings", "Settings"],
                ] as const
              ).map(([value, label]) => (
                <Button
                  key={value}
                  variant={section === value ? "primary" : "secondary"}
                  size="sm"
                  onClick={() => setSection(value)}
                >
                  {label}
                </Button>
              ))}
            </div>
          </div>

          {section === "instances" ? (
            instances.isLoading ? (
              <LoadingState />
            ) : instances.error ? (
              <ErrorState
                error={instances.error}
                onRetry={() => void instances.refetch()}
              />
            ) : !(instances.data?.result ?? []).length ? (
              <EmptyState
                title="No instances in this namespace"
                description="Create an AI Search instance using built-in storage or an R2 bucket."
                action={
                  <Button
                    variant="primary"
                    onClick={() =>
                      void navigate({
                        to: "/ai-search/new",
                        search: { namespace: activeNamespace },
                      })
                    }
                  >
                    Create instance
                  </Button>
                }
              />
            ) : (
              <Card className="overflow-hidden">
                <Table className="min-w-2xl">
                  <TableHeader>
                    <TableRow>
                      <TableHead>Instance</TableHead>
                      <TableHead>Source</TableHead>
                      <TableHead>Status</TableHead>
                      <TableHead>Modified</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {(instances.data?.result ?? []).map((inst) => (
                      <TableRow key={inst.id}>
                        <TableCell className="font-medium">
                          <Link
                            to="/ai-search/$namespaceName/$instanceId"
                            params={{
                              namespaceName: activeNamespace,
                              instanceId: inst.id,
                            }}
                            search={{}}
                            className="text-fg hover:text-accent hover:underline"
                          >
                            {inst.id}
                          </Link>
                        </TableCell>
                        <TableCell className="text-fg-muted font-mono text-xs">
                          {inst.type === "r2"
                            ? `R2 · ${inst.source ?? ""}`
                            : "Built-in"}
                        </TableCell>
                        <TableCell>
                          <Badge tone={inst.paused ? "warning" : "success"}>
                            {inst.paused ? "Paused" : (inst.status ?? "Active")}
                          </Badge>
                        </TableCell>
                        <TableCell className="text-fg-muted text-xs">
                          {formatDateTime(inst.modified_at)}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </Card>
            )
          ) : null}

          {section === "playground" ? (
            <AiSearchPlayground
              key={`${instanceId ?? ""}\0${activeNamespace}`}
              namespaceName={activeNamespace}
              availableInstances={(instances.data?.result ?? []).map(
                (inst) => ({
                  id: inst.id,
                  status: inst.status,
                }),
              )}
              instancesLoading={instances.isLoading}
              defaultMaxResults={10}
              defaultScoreThreshold={0.4}
              customMetadataFields={[]}
            />
          ) : null}

          {section === "settings" ? (
            <div className="grid gap-5">
              <Card>
                <CardHeader>
                  <CardTitle>
                    <h2 className="text-base font-semibold">General</h2>
                  </CardTitle>
                  {!editingDesc ? (
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => {
                        setDescDraft(namespaceDetail.data?.description ?? "");
                        setEditingDesc(true);
                      }}
                    >
                      <IconEdit size={14} />
                      Edit description
                    </Button>
                  ) : null}
                </CardHeader>
                <CardContent className="grid gap-4">
                  {editingDesc ? (
                    <form
                      className="grid max-w-lg gap-3"
                      onSubmit={(event) => {
                        event.preventDefault();
                        if (!saveDescription.isPending) {
                          saveDescription.mutate();
                        }
                      }}
                    >
                      <Textarea
                        label="Namespace description"
                        rows={3}
                        value={descDraft}
                        onChange={(event) => setDescDraft(event.target.value)}
                        autoFocus
                      />
                      <div className="flex items-center gap-2">
                        <Button
                          type="submit"
                          variant="primary"
                          size="sm"
                          loading={saveDescription.isPending}
                        >
                          Save
                        </Button>
                        <Button
                          type="button"
                          variant="secondary"
                          size="sm"
                          onClick={() => setEditingDesc(false)}
                        >
                          Cancel
                        </Button>
                      </div>
                    </form>
                  ) : (
                    <DefinitionList
                      items={[
                        { label: "Name", value: activeNamespace },
                        {
                          label: "Description",
                          value:
                            namespaceDetail.data?.description?.trim() ||
                            "No description",
                        },
                        {
                          label: "Public endpoint",
                          value:
                            namespaceDetail.data?.public_endpoint_id ||
                            "Disabled",
                        },
                      ]}
                    />
                  )}
                </CardContent>
              </Card>

              <Card>
                <CardHeader>
                  <CardTitle>Delete namespace</CardTitle>
                  <Button
                    variant="danger"
                    size="sm"
                    onClick={() => setDeleteNsOpen(true)}
                  >
                    <IconTrash size={14} />
                    Delete namespace
                  </Button>
                </CardHeader>
                <CardContent>
                  <p className="text-fg-muted text-sm">
                    Remove this namespace after deleting its instances.
                  </p>
                </CardContent>
              </Card>
            </div>
          ) : null}
        </>
      )}

      <Dialog
        open={createNsOpen}
        onOpenChange={setCreateNsOpen}
        closeDisabled={createNamespace.isPending}
        title="Create AI Search namespace"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={createNamespace.isPending}
              onClick={() => setCreateNsOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!newNsName.trim() || createNamespace.isPending}
              loading={createNamespace.isPending}
              onClick={() => createNamespace.mutate()}
            >
              Create
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          <Input
            label="Namespace name"
            placeholder="knowledge-base"
            value={newNsName}
            onChange={(event) => setNewNsName(event.target.value)}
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
          <Textarea
            label="Description (optional)"
            rows={2}
            value={newNsDesc}
            onChange={(event) => setNewNsDesc(event.target.value)}
          />
        </div>
      </Dialog>

      <ConfirmDialog
        open={deleteNsOpen}
        onOpenChange={setDeleteNsOpen}
        title={`Delete ${activeNamespace}`}
        description="Deleting this AI Search namespace permanently removes it."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={activeNamespace}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId || !activeNamespace) return;
          try {
            await client.aiSearch.namespaces.delete(activeNamespace, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the namespace.");
            throw error;
          }
          setSection("instances");
          await queryClient.invalidateQueries({
            queryKey: queryKeys.aiSearch(instanceId),
          });
          feedback.success("AI Search namespace deleted.");
          await navigate({ to: "/ai-search", search: {} });
        }}
      />
    </div>
  );
}
