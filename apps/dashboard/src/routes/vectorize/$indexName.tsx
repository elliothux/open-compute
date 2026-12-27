import {
  IconPlus,
  IconSearch,
  IconTrash,
  IconUpload,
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
import { Tabs } from "../../components/ui/tabs";
import { formatDateTime } from "../../lib/format";
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

type VectorizeTab = "overview" | "vectors" | "metadata";

export const Route = createFileRoute("/vectorize/$indexName")({
  validateSearch: (search: Record<string, unknown>): { tab?: VectorizeTab } => {
    const raw = search.tab;
    if (raw === "vectors" || raw === "metadata" || raw === "overview") {
      return { tab: raw };
    }
    return {};
  },
  component: VectorizeDetailPage,
});

function parseVectorNumbers(input: string): number[] {
  const parts = input
    .split(/[\s,]+/)
    .map((item) => item.trim())
    .filter(Boolean);
  if (!parts.length) throw new Error("Enter comma-separated vector values.");
  const values = parts.map(Number);
  if (values.some((value) => !Number.isFinite(value))) {
    throw new Error("Vector values must be finite numbers.");
  }
  return values;
}

function VectorizeDetailPage() {
  const { indexName } = Route.useParams();
  const { tab: rawTab } = Route.useSearch();
  const tab: VectorizeTab = rawTab ?? "overview";
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [cursor, setCursor] = useState<string | undefined>(undefined);
  const [cursorHistory, setCursorHistory] = useState<Array<string | undefined>>(
    [],
  );
  const [uploadOpen, setUploadOpen] = useState(false);
  const [uploadMode, setUploadMode] = useState<"insert" | "upsert">("insert");
  const [uploadFile, setUploadFile] = useState<File | null>(null);

  const [queryVector, setQueryVector] = useState("");
  const [queryTopK, setQueryTopK] = useState("5");
  const [queryFilter, setQueryFilter] = useState("");
  const [returnValues, setReturnValues] = useState(false);
  const [matches, setMatches] = useState<unknown>(null);

  const [vectorDetailId, setVectorDetailId] = useState<string | null>(null);
  const [vectorDetail, setVectorDetail] = useState<unknown>(null);
  const [deleteVectorTarget, setDeleteVectorTarget] = useState<string | null>(
    null,
  );

  const [metadataOpen, setMetadataOpen] = useState(false);
  const [metadataProperty, setMetadataProperty] = useState("");
  const [metadataType, setMetadataType] = useState<
    "string" | "number" | "boolean"
  >("string");
  const [deleteMetadataTarget, setDeleteMetadataTarget] = useState<
    string | null
  >(null);

  const [deleteIndexOpen, setDeleteIndexOpen] = useState(false);

  useEffect(() => {
    setDetailBreadcrumb({ path: `/vectorize/${indexName}`, name: indexName });
    return () => setDetailBreadcrumb(null);
  }, [indexName]);

  const indexData = useQuery({
    queryKey: queryKeys.vectorize(instanceId, indexName, "overview"),
    queryFn: ({ signal }) =>
      Promise.all([
        client!.vectorize.indexes.get(
          indexName,
          { account_id: instanceId! },
          { signal },
        ),
        client!.vectorize.indexes.info(
          indexName,
          { account_id: instanceId! },
          { signal },
        ),
      ]),
    enabled,
  });

  const vectors = useQuery({
    queryKey: queryKeys.vectorize(
      instanceId,
      indexName,
      "vectors",
      cursor ?? "",
    ),
    queryFn: ({ signal }) =>
      client!.vectorize.indexes.listVectors(
        indexName,
        {
          account_id: instanceId!,
          count: 100,
          ...(cursor ? { cursor } : {}),
        },
        { signal },
      ),
    enabled: enabled && tab === "vectors",
  });

  const metadataIndexes = useQuery({
    queryKey: queryKeys.vectorize(instanceId, indexName, "metadata"),
    queryFn: ({ signal }) =>
      client!.vectorize.indexes.metadataIndex.list(
        indexName,
        { account_id: instanceId! },
        { signal },
      ),
    enabled: enabled && tab === "metadata",
  });

  const uploadVectors = useMutation({
    mutationFn: () => {
      if (!uploadFile) throw new Error("Choose an NDJSON file to upload.");
      return client!.vectorize.indexes[uploadMode](indexName, {
        account_id: instanceId!,
        body: uploadFile,
      });
    },
    onSuccess: async () => {
      setUploadOpen(false);
      setUploadFile(null);
      setCursor(undefined);
      setCursorHistory([]);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.vectorize(instanceId, indexName),
      });
      feedback.success("Vector mutation queued.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to upload NDJSON vectors."),
  });

  const runQuery = useMutation({
    mutationFn: () => {
      const vector = parseVectorNumbers(queryVector);
      const topK = Number(queryTopK);
      if (!Number.isInteger(topK) || topK < 1) {
        throw new Error("Top K must be a positive integer.");
      }
      const filter = queryFilter.trim()
        ? (JSON.parse(queryFilter.trim()) as Record<string, unknown>)
        : undefined;
      return client!.vectorize.indexes.query(indexName, {
        account_id: instanceId!,
        vector,
        topK,
        returnMetadata: "all",
        returnValues,
        ...(filter !== undefined ? { filter } : {}),
      });
    },
    onSuccess: (result) => setMatches(result),
    onError: (error) => feedback.failure(error, "Unable to query the index."),
  });

  const loadVector = useMutation({
    mutationFn: async (id: string) => {
      setVectorDetailId(id);
      setVectorDetail(null);
      return client!.vectorize.indexes.getByIDs(indexName, {
        account_id: instanceId!,
        ids: [id],
      });
    },
    onSuccess: (data) => setVectorDetail(data),
    onError: (error) => feedback.failure(error, "Unable to load the vector."),
  });

  const createMetadataIndex = useMutation({
    mutationFn: () =>
      client!.vectorize.indexes.metadataIndex.create(indexName, {
        account_id: instanceId!,
        propertyName: metadataProperty.trim(),
        indexType: metadataType,
      }),
    onSuccess: async () => {
      setMetadataOpen(false);
      setMetadataProperty("");
      await metadataIndexes.refetch();
      feedback.success("Metadata index created.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the metadata index."),
  });

  const deleteMetadataIndex = useMutation({
    mutationFn: (propertyName: string) =>
      client!.vectorize.indexes.metadataIndex.delete(indexName, {
        account_id: instanceId!,
        propertyName,
      }),
    onSuccess: async () => {
      await metadataIndexes.refetch();
      feedback.success("Metadata index deleted.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to delete the metadata index."),
  });

  if (indexData.isLoading) return <LoadingState />;
  if (indexData.error) {
    return (
      <ErrorState
        error={indexData.error}
        onRetry={() => void indexData.refetch()}
      />
    );
  }

  const [detail, info] = indexData.data ?? [];
  const vectorRows = vectors.data?.vectors ?? [];
  const nextCursor = vectors.data?.nextCursor;
  const metadataRows = metadataIndexes.data?.metadataIndexes ?? [];

  return (
    <div className="grid gap-6">
      <PageHeader
        title={indexName}
        description={detail?.description || "Vectorize similarity index"}
        actions={
          <Button
            variant="danger"
            size="sm"
            onClick={() => setDeleteIndexOpen(true)}
          >
            <IconTrash size={14} />
            Delete index
          </Button>
        }
      />

      <Tabs
        value={tab}
        onValueChange={(next) => {
          const nextTab: VectorizeTab =
            next === "vectors" || next === "metadata" ? next : "overview";
          void navigate({
            to: "/vectorize/$indexName",
            params: { indexName },
            search: { tab: nextTab },
          });
        }}
        items={[
          { value: "overview", label: "Overview" },
          { value: "vectors", label: "Vectors" },
          { value: "metadata", label: "Metadata indexes" },
        ]}
      />

      {tab === "overview" ? (
        <Card>
          <CardHeader>
            <CardTitle>Index details</CardTitle>
          </CardHeader>
          <CardContent>
            <DefinitionList
              items={[
                { label: "Name", value: detail?.name ?? indexName },
                {
                  label: "Dimensions",
                  value: String(
                    detail?.config?.dimensions ?? info?.dimensions ?? "—",
                  ),
                },
                {
                  label: "Metric",
                  value: detail?.config?.metric ?? "—",
                },
                {
                  label: "Vector count",
                  value:
                    info?.vectorCount !== undefined
                      ? String(info.vectorCount)
                      : "—",
                },
                {
                  label: "Processed up to",
                  value: formatDateTime(info?.processedUpToDatetime),
                },
                {
                  label: "Created",
                  value: formatDateTime(detail?.created_on),
                },
              ]}
            />
          </CardContent>
        </Card>
      ) : null}

      {tab === "vectors" ? (
        <div className="grid gap-6">
          <Section
            title="Vectors"
            actions={
              <div className="flex items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => void vectors.refetch()}
                >
                  Refresh
                </Button>
                <Button
                  variant="primary"
                  size="sm"
                  onClick={() => {
                    setUploadMode("insert");
                    setUploadFile(null);
                    setUploadOpen(true);
                  }}
                >
                  <IconUpload size={14} />
                  Upload vectors
                </Button>
              </div>
            }
          >
            {vectors.isLoading ? (
              <LoadingState rows={3} />
            ) : vectors.error ? (
              <ErrorState
                error={vectors.error}
                onRetry={() => void vectors.refetch()}
              />
            ) : vectorRows.length === 0 ? (
              <EmptyState
                title="No vectors"
                description="Upload an NDJSON file of embeddings to populate this index."
              />
            ) : (
              <div className="grid gap-3">
                <Card className="overflow-hidden">
                  <Table className="min-w-md">
                    <TableHeader>
                      <TableRow>
                        <TableHead>Vector ID</TableHead>
                        <TableHead className="w-28 text-right">
                          <span className="sr-only">Actions</span>
                        </TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {vectorRows.map((row) => (
                        <TableRow key={row.id}>
                          <TableCell className="font-mono text-xs">
                            {row.id}
                          </TableCell>
                          <TableCell className="text-right">
                            <Button
                              variant="secondary"
                              size="sm"
                              onClick={() => loadVector.mutate(row.id)}
                            >
                              View
                            </Button>
                          </TableCell>
                        </TableRow>
                      ))}
                    </TableBody>
                  </Table>
                </Card>

                {cursorHistory.length > 0 || nextCursor ? (
                  <div className="flex justify-end gap-2">
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={cursorHistory.length === 0}
                      onClick={() => {
                        const prev = cursorHistory[cursorHistory.length - 1];
                        setCursorHistory((hist) => hist.slice(0, -1));
                        setCursor(prev);
                      }}
                    >
                      Previous
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={!nextCursor}
                      onClick={() => {
                        if (!nextCursor) return;
                        setCursorHistory((hist) => [...hist, cursor]);
                        setCursor(nextCursor);
                      }}
                    >
                      Next
                    </Button>
                  </div>
                ) : null}
              </div>
            )}
          </Section>

          <Card>
            <CardHeader>
              <CardTitle>Query index</CardTitle>
            </CardHeader>
            <CardContent className="grid gap-4">
              <div className="grid gap-3 md:grid-cols-2">
                <Input
                  label="Vector"
                  placeholder="0.1, 0.2, 0.3"
                  value={queryVector}
                  onChange={(event) => setQueryVector(event.target.value)}
                />
                <Input
                  label="Top K"
                  type="number"
                  min={1}
                  max={100}
                  value={queryTopK}
                  onChange={(event) => setQueryTopK(event.target.value)}
                />
              </div>
              <Input
                label="Metadata filter (JSON)"
                placeholder='{"category":"docs"}'
                value={queryFilter}
                onChange={(event) => setQueryFilter(event.target.value)}
              />
              <label className="text-fg inline-flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={returnValues}
                  onChange={(event) => setReturnValues(event.target.checked)}
                />
                <span>Return vector values</span>
              </label>
              <div>
                <Button
                  variant="primary"
                  disabled={!queryVector.trim() || runQuery.isPending}
                  loading={runQuery.isPending}
                  onClick={() => runQuery.mutate()}
                >
                  <IconSearch size={15} />
                  Run query
                </Button>
              </div>
              {matches !== null ? (
                <CodeViewer
                  code={JSON.stringify(matches, null, 2)}
                  language="json"
                  maxHeightClassName="max-h-96"
                />
              ) : null}
            </CardContent>
          </Card>
        </div>
      ) : null}

      {tab === "metadata" ? (
        <Section
          title="Metadata indexes"
          actions={
            <Button
              variant="primary"
              size="sm"
              onClick={() => {
                setMetadataProperty("");
                setMetadataType("string");
                setMetadataOpen(true);
              }}
            >
              <IconPlus size={14} />
              Create metadata index
            </Button>
          }
        >
          {metadataIndexes.isLoading ? (
            <LoadingState rows={2} />
          ) : metadataIndexes.error ? (
            <ErrorState
              error={metadataIndexes.error}
              onRetry={() => void metadataIndexes.refetch()}
            />
          ) : metadataRows.length === 0 ? (
            <EmptyState
              title="No metadata indexes"
              description="Create a metadata index to filter vector queries by property."
            />
          ) : (
            <Card className="overflow-hidden">
              <Table className="min-w-md">
                <TableHeader>
                  <TableRow>
                    <TableHead>Property</TableHead>
                    <TableHead>Type</TableHead>
                    <TableHead className="w-28 text-right">
                      <span className="sr-only">Actions</span>
                    </TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {metadataRows.map((entry) => {
                    const prop = entry.propertyName ?? "";
                    return (
                      <TableRow key={prop}>
                        <TableCell className="font-mono text-xs font-medium">
                          {prop}
                        </TableCell>
                        <TableCell>
                          <Badge tone="neutral">
                            {entry.indexType ?? "string"}
                          </Badge>
                        </TableCell>
                        <TableCell className="text-right">
                          <Button
                            variant="danger"
                            size="sm"
                            disabled={deleteMetadataIndex.isPending}
                            onClick={() => setDeleteMetadataTarget(prop)}
                          >
                            Delete
                          </Button>
                        </TableCell>
                      </TableRow>
                    );
                  })}
                </TableBody>
              </Table>
            </Card>
          )}
        </Section>
      ) : null}

      <Dialog
        open={uploadOpen}
        onOpenChange={setUploadOpen}
        title="Upload vectors"
        description="Upload newline-delimited JSON (NDJSON) vector records."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={uploadVectors.isPending}
              onClick={() => setUploadOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!uploadFile || uploadVectors.isPending}
              loading={uploadVectors.isPending}
              onClick={() => uploadVectors.mutate()}
            >
              Upload
            </Button>
          </>
        }
      >
        <div className="grid gap-3">
          <label className="text-fg grid gap-1.5 text-sm font-medium">
            <span>Operation</span>
            <select
              aria-label="Operation"
              value={uploadMode}
              onChange={(event) =>
                setUploadMode(event.target.value as "insert" | "upsert")
              }
              className="border-line-strong bg-surface text-fg h-9 rounded-lg border px-3 text-sm"
            >
              <option value="insert">Insert</option>
              <option value="upsert">Upsert</option>
            </select>
          </label>
          <label className="text-fg grid gap-1.5 text-sm font-medium">
            <span>NDJSON file</span>
            <input
              type="file"
              accept=".ndjson,.jsonl,.json,application/x-ndjson"
              onChange={(event) =>
                setUploadFile(event.target.files?.[0] ?? null)
              }
              className="text-fg text-sm"
            />
          </label>
        </div>
      </Dialog>

      <Dialog
        open={vectorDetailId !== null}
        onOpenChange={(open) => {
          if (!open) {
            setVectorDetailId(null);
            setVectorDetail(null);
          }
        }}
        title={vectorDetailId ?? "Vector"}
        size="lg"
        footer={
          <>
            <Button
              variant="danger"
              onClick={() => {
                if (!vectorDetailId) return;
                const target = vectorDetailId;
                setVectorDetailId(null);
                setDeleteVectorTarget(target);
              }}
            >
              Delete
            </Button>
            <Button
              variant="secondary"
              onClick={() => {
                setVectorDetailId(null);
                setVectorDetail(null);
              }}
            >
              Close
            </Button>
          </>
        }
      >
        {loadVector.isPending ? (
          <LoadingState rows={3} />
        ) : (
          <CodeViewer
            code={JSON.stringify(vectorDetail ?? {}, null, 2)}
            language="json"
            maxHeightClassName="max-h-96"
          />
        )}
      </Dialog>

      <ConfirmDialog
        open={deleteVectorTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteVectorTarget(null);
        }}
        title={`Delete ${deleteVectorTarget ?? "vector"}`}
        description="Queues deletion of this vector ID from the index."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteVectorTarget ?? ""}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!deleteVectorTarget || !client || !instanceId) return;
          try {
            await client.vectorize.indexes.deleteByIDs(indexName, {
              account_id: instanceId,
              ids: [deleteVectorTarget],
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the vector.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.vectorize(instanceId, indexName),
          });
          feedback.success("Vector deletion queued.");
        }}
      />

      <Dialog
        open={metadataOpen}
        onOpenChange={setMetadataOpen}
        title="Create metadata index"
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={createMetadataIndex.isPending}
              onClick={() => setMetadataOpen(false)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !metadataProperty.trim() || createMetadataIndex.isPending
              }
              loading={createMetadataIndex.isPending}
              onClick={() => createMetadataIndex.mutate()}
            >
              Create
            </Button>
          </>
        }
      >
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (metadataProperty.trim() && !createMetadataIndex.isPending) {
              createMetadataIndex.mutate();
            }
          }}
        >
          <Input
            label="Property name"
            placeholder="category"
            value={metadataProperty}
            onChange={(event) => setMetadataProperty(event.target.value)}
            autoFocus
          />
          <label className="text-fg grid gap-1.5 text-sm font-medium">
            <span>Property type</span>
            <select
              aria-label="Property type"
              value={metadataType}
              onChange={(event) =>
                setMetadataType(
                  event.target.value as "string" | "number" | "boolean",
                )
              }
              className="border-line-strong bg-surface text-fg h-9 rounded-lg border px-3 text-sm"
            >
              <option value="string">string</option>
              <option value="number">number</option>
              <option value="boolean">boolean</option>
            </select>
          </label>
        </form>
      </Dialog>

      <ConfirmDialog
        open={deleteMetadataTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteMetadataTarget(null);
        }}
        title={`Delete metadata index ${deleteMetadataTarget ?? ""}`}
        description={`Deleting metadata index "${deleteMetadataTarget ?? ""}" removes filtering on that property for ${indexName}.`}
        confirmLabel="Delete"
        tone="danger"
        loading={deleteMetadataIndex.isPending}
        onConfirm={async () => {
          if (!deleteMetadataTarget) return;
          await deleteMetadataIndex.mutateAsync(deleteMetadataTarget);
        }}
      />

      <ConfirmDialog
        open={deleteIndexOpen}
        onOpenChange={setDeleteIndexOpen}
        title={`Delete ${indexName}`}
        description="Deleting this Vectorize index permanently removes all vectors and metadata indexes."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={indexName}
        requireMatchLabel="Resource name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.vectorize.indexes.delete(indexName, {
              account_id: instanceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the index.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.vectorize(instanceId),
          });
          feedback.success("Vectorize index deleted.");
          await navigate({ to: "/vectorize" });
        }}
      />
    </div>
  );
}
