import {
  IconFile,
  IconFolder,
  IconFolderPlus,
  IconTrash,
  IconUpload,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useMemo, useState } from "react";
import { Alert } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { Dialog } from "../../components/ui/dialog";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../../components/ui/table";
import { formatBytes, formatDateTime } from "../../lib/format";
import { formatApiError } from "../../lib/management-client";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys, r2BucketQuery } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { R2BucketSettings } from "./-settings";
import { R2UploadPanel } from "./-upload";

interface ObjectBrowserRow {
  key: string;
  label: string;
  folder: boolean;
  size?: number;
  uploaded?: string;
}

export const Route = createFileRoute("/r2/$bucketId")({
  validateSearch: (search: Record<string, unknown>): { prefix?: string } =>
    typeof search.prefix === "string" && search.prefix
      ? { prefix: search.prefix }
      : {},
  component: R2BucketDetailPage,
});

function formatSelectionLabel(folders: number, files: number): string {
  const parts: string[] = [];
  if (folders > 0) parts.push(`${folders} folder${folders === 1 ? "" : "s"}`);
  if (files > 0) parts.push(`${files} file${files === 1 ? "" : "s"}`);
  return parts.join(" and ");
}

const EMPTY_SELECTED_KEYS = new Set<string>();

interface ObjectBrowserPaginationState {
  scopeKey: string;
  cursor: string | undefined;
  cursorHistory: Array<string | undefined>;
  selectedKeys: Set<string>;
}

function emptyPaginationState(scopeKey: string): ObjectBrowserPaginationState {
  return {
    scopeKey,
    cursor: undefined,
    cursorHistory: [],
    selectedKeys: EMPTY_SELECTED_KEYS,
  };
}

function R2BucketDetailPage() {
  const { bucketId } = Route.useParams();
  const { prefix: rawPrefix } = Route.useSearch();
  const prefix = rawPrefix ?? "";
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [tab, setTab] = useState<"objects" | "settings">("objects");
  const [uploadOpen, setUploadOpen] = useState(false);
  const [addFolderOpen, setAddFolderOpen] = useState(false);
  const [folderName, setFolderName] = useState("");
  const [deleteDialogOpen, setDeleteDialogOpen] = useState(false);
  const [deleteConfirmText, setDeleteConfirmText] = useState("");
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const scopeKey = `${instanceId ?? ""}\0${bucketId}\0${prefix}`;
  const [pagination, setPagination] = useState<ObjectBrowserPaginationState>(
    () => emptyPaginationState(scopeKey),
  );
  const activePagination =
    pagination.scopeKey === scopeKey
      ? pagination
      : emptyPaginationState(scopeKey);
  const { cursor, cursorHistory, selectedKeys } = activePagination;

  function updatePagination(
    updater: (
      base: ObjectBrowserPaginationState,
    ) => Omit<ObjectBrowserPaginationState, "scopeKey">,
  ) {
    setPagination((current) => {
      const base =
        current.scopeKey === scopeKey
          ? current
          : emptyPaginationState(scopeKey);
      return { scopeKey, ...updater(base) };
    });
  }

  function setSelectedKeys(
    next: Set<string> | ((current: Set<string>) => Set<string>),
  ) {
    updatePagination((base) => ({
      cursor: base.cursor,
      cursorHistory: base.cursorHistory,
      selectedKeys: typeof next === "function" ? next(base.selectedKeys) : next,
    }));
  }

  const bucket = useQuery(r2BucketQuery(client, instanceId, bucketId));
  const usage = useQuery({
    queryKey: queryKeys.r2(instanceId, bucketId, "usage"),
    queryFn: ({ signal }) =>
      client!.openCompute.r2.usage.get(instanceId!, bucketId, { signal }),
    enabled,
  });

  const objects = useQuery({
    queryKey: queryKeys.r2(
      instanceId,
      bucketId,
      "objects",
      prefix,
      cursor ?? "",
    ),
    queryFn: ({ signal }) =>
      client!.r2.buckets.objects.list(
        bucketId,
        {
          account_id: instanceId!,
          delimiter: "/",
          ...(prefix ? { prefix } : {}),
          ...(cursor ? { cursor } : {}),
          per_page: 100,
        },
        { signal },
      ),
    enabled: enabled && tab === "objects",
  });

  const nextCursor =
    objects.data?.result_info?.cursor &&
    objects.data.result_info.cursor.length > 0
      ? objects.data.result_info.cursor
      : undefined;

  useEffect(() => {
    setDetailBreadcrumb({ path: `/r2/${bucketId}`, name: bucketId });
    return () => setDetailBreadcrumb(null);
  }, [bucketId]);

  const rows = useMemo<ObjectBrowserRow[]>(() => {
    const resultInfo = objects.data?.result_info;
    const delimited =
      resultInfo &&
      "delimited" in resultInfo &&
      Array.isArray(resultInfo.delimited)
        ? resultInfo.delimited.filter(
            (value): value is string => typeof value === "string",
          )
        : [];
    const folderRows: ObjectBrowserRow[] = delimited.map((folderKey) => ({
      key: folderKey,
      label: folderKey.startsWith(prefix)
        ? folderKey.slice(prefix.length)
        : folderKey,
      folder: true,
    }));
    const fileRows: ObjectBrowserRow[] = (objects.data?.result ?? [])
      .filter((item) => item.key && item.key !== prefix)
      .map((item) => {
        const key = item.key ?? "";
        return {
          key,
          label: key.startsWith(prefix) ? key.slice(prefix.length) : key,
          folder: key.endsWith("/"),
          ...(item.size !== undefined ? { size: item.size } : {}),
          ...(item.last_modified !== undefined
            ? { uploaded: item.last_modified }
            : {}),
        };
      });
    const seen = new Set(folderRows.map((row) => row.key));
    return [...folderRows, ...fileRows.filter((row) => !seen.has(row.key))];
  }, [objects.data, prefix]);

  const selectedRows = rows.filter((row) => selectedKeys.has(row.key));
  const selectedFolders = selectedRows.filter((row) => row.folder);
  const selectedFiles = selectedRows.filter((row) => !row.folder);
  const allSelected =
    rows.length > 0 && rows.every((row) => selectedKeys.has(row.key));

  const addFolder = useMutation({
    mutationFn: async () => {
      const cleaned = folderName.trim().replaceAll(/^\/+|\/+$/g, "");
      if (!cleaned) throw new Error("Folder name is required.");
      const key = `${prefix}${cleaned}/`;
      await client!.r2.buckets.objects.upload(
        key,
        new Blob([], { type: "application/x-directory" }),
        { account_id: instanceId!, bucket_name: bucketId },
        { headers: { "Content-Type": "application/x-directory" } },
      );
    },
    onSuccess: async () => {
      setFolderName("");
      setAddFolderOpen(false);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.r2(instanceId, bucketId),
      });
      feedback.success("Folder added.");
    },
    onError: (error) => feedback.failure(error, "Unable to create the folder."),
  });

  async function executeBulkDelete() {
    if (!client || !instanceId || selectedRows.length === 0) return;
    setDeleting(true);
    setDeleteError(null);
    try {
      const keysToDelete = new Set<string>();
      for (const target of selectedRows) {
        if (!target.folder) {
          keysToDelete.add(target.key);
          continue;
        }
        let cursor: string | undefined;
        const seenCursors = new Set<string>();
        do {
          const page = await client.r2.buckets.objects.list(bucketId, {
            account_id: instanceId,
            prefix: target.key,
            per_page: 1000,
            ...(cursor ? { cursor } : {}),
          });
          for (const object of page.result) {
            if (!object.key || !object.key.startsWith(target.key)) {
              throw new Error(
                "Folder listing returned an unexpected object key.",
              );
            }
            keysToDelete.add(object.key);
          }
          const next = page.result_info?.cursor;
          if (next && seenCursors.has(next)) {
            throw new Error("Folder listing returned a repeated cursor.");
          }
          if (next) seenCursors.add(next);
          if (
            page.result_info &&
            "is_truncated" in page.result_info &&
            page.result_info.is_truncated === true &&
            !next
          ) {
            throw new Error(
              "Folder listing ended before all objects were returned.",
            );
          }
          cursor = next || undefined;
        } while (cursor);
      }

      for (const key of keysToDelete) {
        await client.r2.buckets.objects.delete(key, {
          account_id: instanceId,
          bucket_name: bucketId,
        });
      }

      setSelectedKeys(new Set());
      setDeleteDialogOpen(false);
      setDeleteConfirmText("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.r2(instanceId, bucketId),
      });
      feedback.success("Selected objects deleted.");
    } catch (error) {
      setDeleteError(formatApiError(error, "Unable to delete selected items."));
    } finally {
      setDeleting(false);
    }
  }

  function setPrefixRoute(nextPrefix: string) {
    const nextScopeKey = `${instanceId ?? ""}\0${bucketId}\0${nextPrefix}`;
    setPagination(emptyPaginationState(nextScopeKey));
    void navigate({
      to: "/r2/$bucketId",
      params: { bucketId },
      search: { prefix: nextPrefix },
    });
  }

  const prefixSegments = prefix.split("/").filter(Boolean);
  const storageClass = bucket.data?.storage_class ?? "Standard";
  const requiresTypedDelete = selectedFolders.length > 0;
  const canConfirmBulkDelete =
    !deleting &&
    (!requiresTypedDelete || deleteConfirmText.trim() === "delete");

  if (bucket.isLoading) return <LoadingState />;
  if (bucket.error) {
    return (
      <ErrorState error={bucket.error} onRetry={() => void bucket.refetch()} />
    );
  }

  return (
    <div className="grid gap-6">
      <PageHeader
        title={bucketId}
        description="Browse bucket prefixes, upload files or folders, and manage bucket settings."
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant={tab === "objects" ? "primary" : "secondary"}
              size="sm"
              onClick={() => setTab("objects")}
            >
              Objects
            </Button>
            <Button
              variant={tab === "settings" ? "primary" : "secondary"}
              size="sm"
              onClick={() => setTab("settings")}
            >
              Settings
            </Button>
          </div>
        }
      />

      <Card>
        <CardContent className="pt-5">
          <DefinitionList
            items={[
              { label: "Default storage class", value: storageClass },
              {
                label: "Objects",
                value:
                  usage.data !== undefined
                    ? String(usage.data.object_count)
                    : "—",
              },
              {
                label: "Total size",
                value:
                  usage.data !== undefined
                    ? formatBytes(usage.data.size_bytes ?? 0)
                    : "—",
              },
              {
                label: "Created",
                value: formatDateTime(bucket.data?.creation_date),
              },
            ]}
          />
        </CardContent>
      </Card>

      {tab === "objects" ? (
        <div className="grid gap-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex flex-wrap items-center gap-1 text-sm">
              <button
                type="button"
                className="text-accent hover:bg-subtle cursor-pointer rounded px-1.5 py-0.5 font-medium"
                onClick={() => setPrefixRoute("")}
              >
                {bucketId}
              </button>
              {prefixSegments.map((segment, index) => {
                const targetPrefix = `${prefixSegments.slice(0, index + 1).join("/")}/`;
                return (
                  <span
                    key={targetPrefix}
                    className="inline-flex items-center gap-1"
                  >
                    <span className="text-fg-muted">/</span>
                    <button
                      type="button"
                      className="text-fg hover:bg-subtle cursor-pointer rounded px-1.5 py-0.5 font-mono text-xs"
                      onClick={() => setPrefixRoute(targetPrefix)}
                    >
                      {segment}
                    </button>
                  </span>
                );
              })}
            </div>

            <div className="flex flex-wrap items-center gap-2">
              {selectedRows.length > 0 ? (
                <Button
                  variant="danger"
                  size="sm"
                  onClick={() => {
                    setDeleteConfirmText("");
                    setDeleteError(null);
                    setDeleteDialogOpen(true);
                  }}
                >
                  <IconTrash size={14} />
                  Delete{" "}
                  {formatSelectionLabel(
                    selectedFolders.length,
                    selectedFiles.length,
                  )}
                </Button>
              ) : null}
              <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                  setFolderName("");
                  setAddFolderOpen(true);
                }}
              >
                <IconFolderPlus size={15} />
                Add folder
              </Button>
              <Button
                variant="primary"
                size="sm"
                onClick={() => setUploadOpen((open) => !open)}
              >
                <IconUpload size={15} />
                Upload
              </Button>
              <Button
                variant="secondary"
                size="sm"
                disabled={objects.isFetching}
                onClick={() => void objects.refetch()}
              >
                Refresh
              </Button>
            </div>
          </div>

          {uploadOpen ? (
            <R2UploadPanel
              bucketId={bucketId}
              prefix={prefix}
              onClose={() => setUploadOpen(false)}
              onUploaded={async () => {
                await queryClient.invalidateQueries({
                  queryKey: queryKeys.r2(instanceId, bucketId),
                });
              }}
            />
          ) : null}

          {objects.isLoading ? (
            <LoadingState />
          ) : objects.error ? (
            <ErrorState
              error={objects.error}
              onRetry={() => void objects.refetch()}
            />
          ) : rows.length === 0 ? (
            <EmptyState
              title="No objects in this prefix"
              description="Upload files or folders, or add a folder to organize keys."
            />
          ) : (
            <Card className="overflow-hidden">
              <Table className="min-w-xl">
                <TableHeader>
                  <TableRow>
                    <TableHead className="w-10">
                      <input
                        type="checkbox"
                        aria-label="Select all listed objects"
                        checked={allSelected}
                        onChange={(event) => {
                          if (event.target.checked) {
                            setSelectedKeys(
                              new Set(rows.map((row) => row.key)),
                            );
                          } else {
                            setSelectedKeys(new Set());
                          }
                        }}
                      />
                    </TableHead>
                    <TableHead>Name</TableHead>
                    <TableHead>Size</TableHead>
                    <TableHead>Uploaded</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {rows.map((row) => (
                    <TableRow key={row.key}>
                      <TableCell>
                        <input
                          type="checkbox"
                          aria-label={`Select ${row.label}`}
                          checked={selectedKeys.has(row.key)}
                          onChange={(event) => {
                            setSelectedKeys((current) => {
                              const next = new Set(current);
                              if (event.target.checked) next.add(row.key);
                              else next.delete(row.key);
                              return next;
                            });
                          }}
                        />
                      </TableCell>
                      <TableCell>
                        <div className="flex items-center gap-2">
                          {row.folder ? (
                            <IconFolder
                              size={16}
                              className="text-accent shrink-0"
                            />
                          ) : (
                            <IconFile
                              size={16}
                              className="text-fg-muted shrink-0"
                            />
                          )}
                          <button
                            type="button"
                            className="text-fg hover:text-accent cursor-pointer truncate text-left font-mono text-xs font-medium hover:underline"
                            onClick={() => {
                              if (row.folder) {
                                setPrefixRoute(row.key);
                              } else {
                                void navigate({
                                  to: "/r2/$bucketId/objects/$objectKey/details",
                                  params: { bucketId, objectKey: row.key },
                                });
                              }
                            }}
                          >
                            {row.label}
                          </button>
                        </div>
                      </TableCell>
                      <TableCell className="text-fg-muted text-xs tabular-nums">
                        {row.folder ? "—" : formatBytes(row.size)}
                      </TableCell>
                      <TableCell className="text-fg-muted text-xs">
                        {row.folder ? "—" : formatDateTime(row.uploaded)}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </Card>
          )}

          {cursorHistory.length > 0 || nextCursor ? (
            <div className="text-fg-muted flex items-center justify-between gap-3 text-sm">
              <span>Page {cursorHistory.length + 1}</span>
              <div className="flex items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={cursorHistory.length === 0 || objects.isFetching}
                  onClick={() => {
                    updatePagination((base) => {
                      const prev = base.cursorHistory.at(-1);
                      return {
                        cursor: prev,
                        cursorHistory: base.cursorHistory.slice(0, -1),
                        selectedKeys: EMPTY_SELECTED_KEYS,
                      };
                    });
                  }}
                >
                  Previous page
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={!nextCursor || objects.isFetching}
                  onClick={() => {
                    if (!nextCursor) return;
                    updatePagination((base) => ({
                      cursor: nextCursor,
                      cursorHistory: [...base.cursorHistory, base.cursor],
                      selectedKeys: EMPTY_SELECTED_KEYS,
                    }));
                  }}
                >
                  Next page
                </Button>
              </div>
            </div>
          ) : null}
        </div>
      ) : (
        <R2BucketSettings
          bucketId={bucketId}
          storageClass={storageClass}
          {...(bucket.data?.creation_date !== undefined
            ? { creationDate: bucket.data.creation_date }
            : {})}
          {...(usage.data?.object_count !== undefined
            ? { objectCount: usage.data.object_count }
            : {})}
          {...(usage.data?.size_bytes !== undefined
            ? { sizeBytes: usage.data.size_bytes }
            : {})}
          usageLoading={usage.isLoading}
          onDeleteBucket={async () => {
            if (!client || !instanceId) return;
            try {
              await client.r2.buckets.delete(bucketId, {
                account_id: instanceId,
              });
            } catch (error) {
              feedback.failure(error, "Unable to delete the R2 bucket.");
              throw error;
            }
            await queryClient.invalidateQueries({
              queryKey: queryKeys.r2(instanceId),
            });
            feedback.success("R2 bucket deleted.");
            await navigate({ to: "/r2" });
          }}
        />
      )}

      <Dialog
        open={addFolderOpen}
        onOpenChange={setAddFolderOpen}
        title="Add folder"
        description="Creates a folder marker prefix under the current path."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={addFolder.isPending}
              onClick={() => setAddFolderOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!folderName.trim() || addFolder.isPending}
              loading={addFolder.isPending}
              onClick={() => addFolder.mutate()}
            >
              Add folder
            </Button>
          </>
        }
      >
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (folderName.trim() && !addFolder.isPending) addFolder.mutate();
          }}
        >
          <Input
            label="Folder name"
            placeholder="docs"
            value={folderName}
            onChange={(event) => setFolderName(event.target.value)}
            autoFocus
          />
        </form>
      </Dialog>

      <Dialog
        open={deleteDialogOpen}
        onOpenChange={(open) => {
          if (!deleting) setDeleteDialogOpen(open);
        }}
        role="alertdialog"
        size="sm"
        title={`Delete ${formatSelectionLabel(selectedFolders.length, selectedFiles.length)}`}
        description={
          requiresTypedDelete
            ? "Deleting a folder recursively removes every object stored under its prefix."
            : "Selected objects will be permanently deleted."
        }
        footer={
          <>
            <Button
              variant="secondary"
              disabled={deleting}
              onClick={() => setDeleteDialogOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="danger"
              disabled={!canConfirmBulkDelete}
              loading={deleting}
              onClick={() => void executeBulkDelete()}
            >
              Delete
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          {requiresTypedDelete ? (
            <Input
              label="Type delete to confirm"
              placeholder="delete"
              value={deleteConfirmText}
              onChange={(event) => setDeleteConfirmText(event.target.value)}
              autoFocus
            />
          ) : null}
          {deleteError ? <Alert tone="danger">{deleteError}</Alert> : null}
        </div>
      </Dialog>
    </div>
  );
}
