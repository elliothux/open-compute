import { IconArrowLeft, IconDownload, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { CodeViewer } from "../../components/ui/code-viewer";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import {
  DefinitionList,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { LoadingState } from "../../components/ui/spinner";
import { formatBytes, formatDateTime } from "../../lib/format";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { downloadR2Object, fetchR2ObjectBlob } from "../../lib/r2-transfer";
import { useMutationFeedback } from "../../lib/toast-store";

const PREVIEW_MAX_BYTES = 1024 * 1024;

export const Route = createFileRoute(
  "/r2/$bucketId_/objects/$objectKey/details",
)({
  component: R2ObjectDetailPage,
});

function R2ObjectDetailPage() {
  const { bucketId, objectKey } = Route.useParams();
  const { client, instanceId, token } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [deleteOpen, setDeleteOpen] = useState(false);

  const enabled = client !== null && instanceId !== null && token !== null;

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/r2/${bucketId}/objects/${encodeURIComponent(objectKey)}/details`,
      name: objectKey,
    });
    return () => setDetailBreadcrumb(null);
  }, [bucketId, objectKey]);

  const detail = useQuery({
    queryKey: queryKeys.r2(instanceId, bucketId, "object-detail", objectKey),
    queryFn: async ({ signal }) => {
      const listed = await client!.r2.buckets.objects.list(
        bucketId,
        {
          account_id: instanceId!,
          prefix: objectKey,
          per_page: 25,
        },
        { signal },
      );
      const object = listed.result.find((entry) => entry.key === objectKey);
      if (!object) throw new Error("Object not found.");
      const contentType =
        object.http_metadata?.contentType ?? "application/octet-stream";
      let previewText: string | undefined;
      if (
        object.size !== undefined &&
        object.size <= PREVIEW_MAX_BYTES &&
        (contentType.startsWith("text/") || contentType.includes("json"))
      ) {
        const { blob } = await fetchR2ObjectBlob({
          token: token!,
          instanceId: instanceId!,
          bucketId,
          key: objectKey,
          signal,
        });
        previewText = await blob.text();
      }
      return { object, contentType, previewText };
    },
    enabled,
  });

  const download = useMutation({
    mutationFn: () =>
      downloadR2Object({
        token: token!,
        instanceId: instanceId!,
        bucketId,
        key: objectKey,
      }),
    onError: (error) =>
      feedback.failure(error, "Unable to download the object."),
  });

  if (detail.isLoading) return <LoadingState />;
  if (detail.error) {
    return (
      <ErrorState error={detail.error} onRetry={() => void detail.refetch()} />
    );
  }

  const object = detail.data?.object;
  const contentType = detail.data?.contentType ?? "application/octet-stream";
  const previewText = detail.data?.previewText;
  const customMetadata = Object.entries(object?.custom_metadata ?? {});

  return (
    <div className="grid gap-6">
      <div className="flex items-center">
        <Link
          to="/r2/$bucketId"
          params={{ bucketId }}
          search={{ prefix: "" }}
          className="text-fg-muted hover:text-fg inline-flex items-center gap-1.5 text-sm font-medium"
        >
          <IconArrowLeft size={15} />
          Back to {bucketId}
        </Link>
      </div>

      <PageHeader
        title={objectKey}
        description={`Bucket: ${bucketId}`}
        actions={
          <>
            <Button
              variant="secondary"
              loading={download.isPending}
              onClick={() => download.mutate()}
            >
              <IconDownload size={15} />
              Download
            </Button>
            <Button variant="danger" onClick={() => setDeleteOpen(true)}>
              <IconTrash size={15} />
              Delete
            </Button>
          </>
        }
      />

      <Card>
        <CardHeader>
          <CardTitle>Object properties</CardTitle>
        </CardHeader>
        <CardContent>
          <DefinitionList
            items={[
              {
                label: "Key",
                value: <code className="font-mono text-xs">{objectKey}</code>,
              },
              { label: "Size", value: formatBytes(object?.size) },
              { label: "Content-Type", value: contentType },
              {
                label: "ETag",
                value: object?.etag ? (
                  <code className="font-mono text-xs">{object.etag}</code>
                ) : (
                  "—"
                ),
              },
              {
                label: "Storage class",
                value: object?.storage_class ?? "Standard",
              },
              {
                label: "Created",
                value: formatDateTime(object?.last_modified),
              },
            ]}
          />
        </CardContent>
      </Card>

      {customMetadata.length > 0 ? (
        <Card>
          <CardHeader>
            <CardTitle>Custom metadata</CardTitle>
          </CardHeader>
          <CardContent>
            <DefinitionList
              items={customMetadata.map(([label, value]) => ({ label, value }))}
            />
          </CardContent>
        </Card>
      ) : null}

      {previewText !== undefined ? (
        <Card>
          <CardHeader>
            <CardTitle>Preview</CardTitle>
          </CardHeader>
          <CardContent>
            <CodeViewer
              code={previewText}
              language={contentType.includes("json") ? "json" : "text"}
              maxHeightClassName="max-h-96"
            />
          </CardContent>
        </Card>
      ) : null}

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${objectKey}`}
        description="Deleting this object permanently removes it from the bucket."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={objectKey}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.r2.buckets.objects.delete(objectKey, {
              account_id: instanceId,
              bucket_name: bucketId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the object.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.r2(instanceId, bucketId),
          });
          feedback.success("Object deleted.");
          await navigate({
            to: "/r2/$bucketId",
            params: { bucketId },
            search: { prefix: "" },
          });
        }}
      />
    </div>
  );
}
