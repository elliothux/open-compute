import { IconDatabaseExport, IconEdit, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { CopyButton } from "../../components/ui/copy-button";
import { Dialog } from "../../components/ui/dialog";
import {
  BackupTable,
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { kvNamespaceQuery, queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { KvBulkSection, KvPairsSection } from "./-pairs";

type KvTab = "pairs" | "bulk" | "backups" | "settings";

export const Route = createFileRoute("/kv/$namespaceId")({
  component: KvDetailPage,
});

function KvDetailPage() {
  const { namespaceId } = Route.useParams();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();

  const [tab, setTab] = useState<KvTab>("pairs");
  const [renaming, setRenaming] = useState(false);
  const [renameDraft, setRenameDraft] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [restoreBackupId, setRestoreBackupId] = useState<string | null>(null);
  const [restoreName, setRestoreName] = useState("");

  const enabled = client !== null && instanceId !== null;
  const namespace = useQuery(kvNamespaceQuery(client, instanceId, namespaceId));
  const backups = useQuery({
    queryKey: queryKeys.kv(instanceId, namespaceId, "backups"),
    queryFn: ({ signal }) =>
      client!.openCompute.backups.kv.list(instanceId!, namespaceId, { signal }),
    enabled: enabled && tab === "backups",
  });

  const title = namespace.data?.title ?? namespaceId;

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/kv/${namespaceId}`,
      name: title,
    });
    return () => setDetailBreadcrumb(null);
  }, [namespaceId, title]);

  const renameMutation = useMutation({
    mutationFn: () =>
      client!.kv.namespaces.update(namespaceId, {
        account_id: instanceId!,
        title: renameDraft.trim(),
      }),
    onSuccess: async () => {
      setRenaming(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId),
      });
      feedback.success("KV namespace renamed.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to rename the KV namespace."),
  });

  const createBackup = useMutation({
    mutationFn: () =>
      client!.openCompute.backups.kv.create(instanceId!, namespaceId),
    onSuccess: async () => {
      await backups.refetch();
      feedback.success("KV backup created.");
    },
    onError: (error) => feedback.failure(error, "Unable to create backup."),
  });

  const restoreBackup = useMutation({
    mutationFn: () =>
      client!.openCompute.backups.kv.restore(instanceId!, restoreBackupId!, {
        name: restoreName.trim(),
      }),
    onSuccess: async () => {
      setRestoreBackupId(null);
      setRestoreName("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId),
      });
      feedback.success("KV backup restored to a new namespace.");
    },
    onError: (error) => feedback.failure(error, "Unable to restore backup."),
  });

  if (namespace.isLoading) return <LoadingState />;
  if (namespace.error) {
    return (
      <ErrorState
        error={namespace.error}
        onRetry={() => void namespace.refetch()}
      />
    );
  }

  return (
    <div className="grid gap-6">
      <PageHeader
        title={title}
        description={
          <span className="inline-flex flex-wrap items-center gap-2 font-mono text-xs">
            <span>{namespaceId}</span>
            <CopyButton value={namespaceId} label="Copy ID" />
          </span>
        }
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {(
              [
                ["pairs", "KV pairs"],
                ["bulk", "Bulk"],
                ["backups", "Backups"],
                ["settings", "Settings"],
              ] as const
            ).map(([value, label]) => (
              <Button
                key={value}
                variant={tab === value ? "primary" : "secondary"}
                size="sm"
                onClick={() => setTab(value)}
              >
                {label}
              </Button>
            ))}
          </div>
        }
      />

      {tab === "pairs" ? <KvPairsSection namespaceId={namespaceId} /> : null}
      {tab === "bulk" ? <KvBulkSection namespaceId={namespaceId} /> : null}

      {tab === "backups" ? (
        <Section
          title="Backups"
          description="Create point-in-time local backups and restore them into a new namespace."
          actions={
            <Button
              variant="primary"
              loading={createBackup.isPending}
              onClick={() => createBackup.mutate()}
            >
              <IconDatabaseExport size={15} />
              Create backup
            </Button>
          }
        >
          {backups.isLoading ? (
            <LoadingState />
          ) : backups.error ? (
            <ErrorState
              error={backups.error}
              onRetry={() => void backups.refetch()}
            />
          ) : !backups.data?.length ? (
            <EmptyState
              title="No backups yet"
              description="Create a backup to snapshot this KV namespace."
            />
          ) : (
            <BackupTable
              backups={backups.data}
              restoringId={restoreBackup.isPending ? restoreBackupId : null}
              onRestore={(backupId) => {
                setRestoreBackupId(backupId);
                setRestoreName(`${title}-restored`);
              }}
            />
          )}
        </Section>
      ) : null}

      {tab === "settings" ? (
        <div className="grid gap-5">
          <Card>
            <CardHeader>
              <CardTitle>General</CardTitle>
              {!renaming ? (
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => {
                    setRenameDraft(title);
                    setRenaming(true);
                  }}
                >
                  <IconEdit size={14} />
                  Rename
                </Button>
              ) : null}
            </CardHeader>
            <CardContent className="grid gap-4">
              {renaming ? (
                <form
                  className="grid max-w-md gap-3"
                  onSubmit={(event) => {
                    event.preventDefault();
                    if (
                      renameDraft.trim() &&
                      renameDraft.trim() !== title &&
                      !renameMutation.isPending
                    ) {
                      renameMutation.mutate();
                    }
                  }}
                >
                  <Input
                    label="Name"
                    value={renameDraft}
                    onChange={(event) => setRenameDraft(event.target.value)}
                    autoFocus
                  />
                  <div className="flex items-center gap-2">
                    <Button
                      type="submit"
                      variant="primary"
                      size="sm"
                      disabled={
                        !renameDraft.trim() ||
                        renameDraft.trim() === title ||
                        renameMutation.isPending
                      }
                      loading={renameMutation.isPending}
                    >
                      Save
                    </Button>
                    <Button
                      type="button"
                      variant="secondary"
                      size="sm"
                      onClick={() => setRenaming(false)}
                    >
                      Cancel
                    </Button>
                  </div>
                </form>
              ) : (
                <DefinitionList
                  items={[
                    { label: "Name", value: title },
                    {
                      label: "Namespace ID",
                      value: (
                        <code className="font-mono text-xs">{namespaceId}</code>
                      ),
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
                onClick={() => setDeleteOpen(true)}
              >
                <IconTrash size={14} />
                Delete
              </Button>
            </CardHeader>
            <CardContent>
              <p className="text-fg-muted text-sm">
                Permanently remove this namespace and all of its stored pairs.
              </p>
            </CardContent>
          </Card>
        </div>
      ) : null}

      <Dialog
        open={restoreBackupId !== null}
        onOpenChange={(open) => {
          if (!open) setRestoreBackupId(null);
        }}
        title="Restore KV backup"
        description="Restore creates a new namespace from the selected snapshot."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={restoreBackup.isPending}
              onClick={() => setRestoreBackupId(null)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!restoreName.trim() || restoreBackup.isPending}
              loading={restoreBackup.isPending}
              onClick={() => restoreBackup.mutate()}
            >
              Restore
            </Button>
          </>
        }
      >
        <Input
          label="New namespace name"
          value={restoreName}
          onChange={(event) => setRestoreName(event.target.value)}
          autoFocus
        />
      </Dialog>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${title}`}
        description="This permanently deletes the namespace and all key-value pairs."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={title}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.kv.namespaces.delete(namespaceId, {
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
          await navigate({ to: "/kv" });
        }}
      />
    </div>
  );
}
