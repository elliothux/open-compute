import { IconEdit, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { Button } from "../../../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../../../components/ui/card";
import { ConfirmDialog } from "../../../../components/ui/confirm-dialog";
import {
  DefinitionList,
  ErrorState,
  PageHeader,
} from "../../../../components/ui/empty-state";
import { Textarea } from "../../../../components/ui/input";
import { LoadingState } from "../../../../components/ui/spinner";
import { setDetailBreadcrumb } from "../../../../lib/navigation-store";
import { useAuth } from "../../../../lib/operator-auth";
import { queryKeys } from "../../../../lib/query-keys";
import { useMutationFeedback } from "../../../../lib/toast-store";

export const Route = createFileRoute(
  "/ai-search/namespace/$namespaceName/settings",
)({
  component: AiSearchNamespaceSettingsPage,
});

function AiSearchNamespaceSettingsPage() {
  const { namespaceName } = Route.useParams();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [deleteOpen, setDeleteOpen] = useState(false);

  const detail = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "namespace", namespaceName),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.read(
        namespaceName,
        { account_id: instanceId! },
        { signal },
      ),
    enabled,
  });

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/ai-search/namespace/${namespaceName}/settings`,
      name: `${namespaceName} settings`,
    });
    return () => setDetailBreadcrumb(null);
  }, [namespaceName]);

  const save = useMutation({
    mutationFn: () =>
      client!.aiSearch.namespaces.update(namespaceName, {
        account_id: instanceId!,
        description: draft.trim(),
      }),
    onSuccess: async () => {
      setEditing(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.aiSearch(instanceId),
      });
      feedback.success("Namespace description updated.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update namespace description."),
  });

  if (detail.isLoading) return <LoadingState />;
  if (detail.error) {
    return (
      <ErrorState error={detail.error} onRetry={() => void detail.refetch()} />
    );
  }

  return (
    <div className="grid gap-6">
      <PageHeader
        title={`${namespaceName} Settings`}
        description="Manage AI Search namespace description and lifecycle."
      />
      <Card>
        <CardHeader>
          <CardTitle>
            <h2 className="text-base font-semibold">General</h2>
          </CardTitle>
          {!editing ? (
            <Button
              variant="secondary"
              size="sm"
              onClick={() => {
                setDraft(detail.data?.description ?? "");
                setEditing(true);
              }}
            >
              <IconEdit size={14} />
              Edit description
            </Button>
          ) : null}
        </CardHeader>
        <CardContent>
          {editing ? (
            <form
              className="grid max-w-lg gap-3"
              onSubmit={(event) => {
                event.preventDefault();
                if (!save.isPending) save.mutate();
              }}
            >
              <Textarea
                label="Namespace description"
                rows={3}
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                autoFocus
              />
              <div className="flex items-center gap-2">
                <Button
                  type="submit"
                  variant="primary"
                  size="sm"
                  loading={save.isPending}
                >
                  Save
                </Button>
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  onClick={() => setEditing(false)}
                >
                  Cancel
                </Button>
              </div>
            </form>
          ) : (
            <DefinitionList
              items={[
                { label: "Name", value: namespaceName },
                {
                  label: "Description",
                  value: detail.data?.description?.trim() || "No description",
                },
                {
                  label: "Public endpoint",
                  value: detail.data?.public_endpoint_id || "Disabled",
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
            Delete namespace
          </Button>
        </CardHeader>
        <CardContent>
          <p className="text-fg-muted text-sm">
            Remove this namespace once all instances inside it have been
            deleted.
          </p>
        </CardContent>
      </Card>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${namespaceName}`}
        description="Deleting this AI Search namespace permanently removes it."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={namespaceName}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.aiSearch.namespaces.delete(namespaceName, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the namespace.");
            throw error;
          }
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
