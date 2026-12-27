import { Menu } from "@base-ui/react/menu";
import {
  IconChevronDown,
  IconChevronRight,
  IconDotsVertical,
  IconDownload,
  IconEdit,
  IconPlus,
  IconTrash,
  IconUpload,
} from "@tabler/icons-react";
import {
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Fragment, useDeferredValue, useRef, useState } from "react";
import { APIError } from "@open-compute/sdk";
import { Alert } from "../../components/ui/alert";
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
import { EmptyState, ErrorState } from "../../components/ui/empty-state";
import { Input, SearchInput, Textarea } from "../../components/ui/input";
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
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

interface KvPairRow {
  name: string;
  expiration?: number;
  metadata?: unknown;
  preview?: string | null;
  previewUnavailable?: boolean;
}

interface DecodedKvValue {
  isBinary: boolean;
  bytes: Uint8Array;
  text: string | null;
}

const utf8StrictDecoder = new TextDecoder("utf-8", {
  fatal: true,
  ignoreBOM: true,
});

/** Decode raw KV bytes strictly as UTF-8, flagging binary values instead of throwing. */
export function decodeKvValueBytes(buffer: ArrayBuffer): DecodedKvValue {
  const bytes = new Uint8Array(buffer);
  try {
    return {
      isBinary: false,
      bytes,
      text: utf8StrictDecoder.decode(bytes),
    };
  } catch {
    return {
      isBinary: true,
      bytes,
      text: null,
    };
  }
}

/** Format a bounded hex preview for binary KV values. */
export function formatBinaryPreview(bytes: Uint8Array, maxBytes = 64): string {
  const slice = bytes.subarray(0, maxBytes);
  const hex = Array.from(slice, (b) => b.toString(16).padStart(2, "0")).join(
    " ",
  );
  return bytes.byteLength > maxBytes ? `${hex} …` : hex;
}

/** Resolve the KV value payload for save, preserving original bytes whenever the value is unchanged. */
export function resolveKvEditPayloadValue(
  decoded: DecodedKvValue | undefined,
  editedValue: string,
  editedFile: File | null,
  options?: { preserveBinaryOnMetadataOnly?: boolean },
): string | File | null {
  if (editedFile) return editedFile;
  if (!decoded) return null;
  if (decoded.isBinary || decoded.text === null) {
    if (options?.preserveBinaryOnMetadataOnly) {
      return new File([decoded.bytes.slice()], "value.bin", {
        type: "application/octet-stream",
      });
    }
    return null;
  }
  if (editedValue === decoded.text) {
    return new File([decoded.bytes.slice()], "value.bin", {
      type: "application/octet-stream",
    });
  }
  return editedValue;
}

/** Return whether a KV bulk text preview error is safe to fall back to per-key binary reads. */
export function isKvPreviewFallbackError(error: unknown): boolean {
  if (error instanceof DOMException && error.name === "AbortError") {
    return false;
  }
  if (error instanceof APIError) {
    return error.status === 400 || error.status === 422;
  }
  return error instanceof SyntaxError || error instanceof TypeError;
}

/** Summarize KV bulk write/delete responses so partial failures are never reported as full success. */
export function summarizeBulkKvResult(
  response: {
    successful_key_count?: number;
    unsuccessful_keys?: string[];
  } | null,
  submittedCount: number,
): {
  successfulCount: number;
  unsuccessfulKeys: string[];
  isPartial: boolean;
} {
  const unsuccessfulKeys = Array.isArray(response?.unsuccessful_keys)
    ? response.unsuccessful_keys
    : [];
  const successfulCount =
    typeof response?.successful_key_count === "number"
      ? response.successful_key_count
      : Math.max(0, submittedCount - unsuccessfulKeys.length);
  return {
    successfulCount,
    unsuccessfulKeys,
    isPartial: unsuccessfulKeys.length > 0,
  };
}

function parseOptionalJson(text: string): Record<string, unknown> | undefined {
  const trimmed = text.trim();
  if (!trimmed) return undefined;
  const parsed: unknown = JSON.parse(trimmed);
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error("Metadata must be a JSON object.");
  }
  return parsed as Record<string, unknown>;
}

function parseOptionalPositiveInt(
  text: string,
  label: string,
): number | undefined {
  const trimmed = text.trim();
  if (!trimmed) return undefined;
  const parsed = Number(trimmed);
  if (!Number.isInteger(parsed) || parsed < 60) {
    throw new Error(`${label} must be an integer of at least 60 seconds.`);
  }
  return parsed;
}

export function KvPairsSection({ namespaceId }: { namespaceId: string }) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const uploadInput = useRef<HTMLInputElement>(null);

  const [prefix, setPrefix] = useState("");
  const deferredPrefix = useDeferredValue(prefix);
  const [draftKey, setDraftKey] = useState("");
  const [draftValue, setDraftValue] = useState("");
  const [draftTtl, setDraftTtl] = useState("");
  const [draftMetadata, setDraftMetadata] = useState("");
  const [showAdvancedAdd, setShowAdvancedAdd] = useState(false);

  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const [editedValue, setEditedValue] = useState("");
  const [editedFile, setEditedFile] = useState<File | null>(null);
  const [readingFile, setReadingFile] = useState(false);
  const fileReadSeqRef = useRef(0);
  const [editedTtl, setEditedTtl] = useState("");
  const [editedMetadata, setEditedMetadata] = useState("");
  const [deleteKeyTarget, setDeleteKeyTarget] = useState<string | null>(null);

  const enabled = client !== null && instanceId !== null;
  const keysQuery = useInfiniteQuery({
    queryKey: queryKeys.kv(instanceId, namespaceId, "keys", deferredPrefix),
    initialPageParam: undefined as string | undefined,
    queryFn: async ({ pageParam, signal }) => {
      const page = await client!.kv.namespaces.keys.list(
        namespaceId,
        {
          account_id: instanceId!,
          ...(deferredPrefix.trim() ? { prefix: deferredPrefix.trim() } : {}),
          ...(pageParam ? { cursor: pageParam } : {}),
          limit: 100,
        },
        { signal },
      );
      const names = page.result.map((item) => item.name);
      let values: Record<string, string | null | undefined> = {};
      let previewUnavailable = false;
      if (names.length > 0) {
        try {
          const bulk = await client!.kv.namespaces.bulkGet(
            namespaceId,
            { account_id: instanceId!, keys: names, type: "text" },
            { signal },
          );
          if (
            bulk &&
            "values" in bulk &&
            bulk.values &&
            typeof bulk.values === "object"
          ) {
            values = bulk.values as Record<string, string | null | undefined>;
          }
        } catch (error) {
          if (signal.aborted || !isKvPreviewFallbackError(error)) {
            throw error;
          }
          // Bulk text reads fail if any key contains non-UTF-8 binary bytes.
          // Keep key enumeration working and fall back to per-key binary reads.
          previewUnavailable = true;
        }
      }
      const rows: KvPairRow[] = page.result.map((key) => ({
        name: key.name,
        ...(key.expiration !== undefined ? { expiration: key.expiration } : {}),
        ...(key.metadata !== undefined ? { metadata: key.metadata } : {}),
        preview: previewUnavailable ? null : (values[key.name] ?? null),
        previewUnavailable,
      }));
      return {
        rows,
        cursor: page.result_info?.cursor || undefined,
      };
    },
    getNextPageParam: (lastPage) => lastPage.cursor,
    enabled,
  });

  const rows = keysQuery.data?.pages.flatMap((page) => page.rows) ?? [];
  const selectedRow = rows.find((row) => row.name === selectedKey) ?? null;

  const selectedValue = useQuery({
    queryKey: queryKeys.kv(instanceId, namespaceId, "value", selectedKey),
    queryFn: async ({ signal }) => {
      const response = await client!.kv.namespaces.values.get(
        selectedKey!,
        { account_id: instanceId!, namespace_id: namespaceId },
        { signal },
      );
      return decodeKvValueBytes(await response.arrayBuffer());
    },
    enabled: enabled && selectedKey !== null,
  });

  const addEntry = useMutation({
    mutationFn: async () => {
      const ttl = parseOptionalPositiveInt(draftTtl, "Expiration TTL");
      const metadata = parseOptionalJson(draftMetadata);
      return client!.kv.namespaces.values.update(draftKey.trim(), {
        account_id: instanceId!,
        namespace_id: namespaceId,
        value: draftValue,
        ...(ttl !== undefined ? { expiration_ttl: ttl } : {}),
        ...(metadata !== undefined ? { metadata } : {}),
      });
    },
    onSuccess: async () => {
      setDraftKey("");
      setDraftValue("");
      setDraftTtl("");
      setDraftMetadata("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId, namespaceId),
      });
      feedback.success("KV pair added.");
    },
    onError: (error) => feedback.failure(error, "Unable to save the KV pair."),
  });

  const initialMetadataText =
    selectedRow?.metadata !== undefined
      ? JSON.stringify(selectedRow.metadata, null, 2)
      : "";
  const isSelectedBinary = Boolean(
    selectedValue.data?.isBinary || selectedValue.data?.text === null,
  );
  const binaryMetadataOrTtlChanged =
    editedTtl.trim().length > 0 || editedMetadata !== initialMetadataText;
  const selectedReadReady =
    selectedValue.isSuccess && !selectedValue.isFetching;

  const saveEdit = useMutation({
    mutationFn: async () => {
      const ttl = parseOptionalPositiveInt(editedTtl, "Expiration TTL");
      const metadata = parseOptionalJson(editedMetadata);
      const payloadValue = resolveKvEditPayloadValue(
        selectedValue.data,
        editedValue,
        editedFile,
        { preserveBinaryOnMetadataOnly: binaryMetadataOrTtlChanged },
      );
      if (payloadValue === null) {
        throw new Error(
          "Upload a replacement file to replace a binary KV value.",
        );
      }
      return client!.kv.namespaces.values.update(selectedKey!, {
        account_id: instanceId!,
        namespace_id: namespaceId,
        value: payloadValue,
        ...(ttl !== undefined
          ? { expiration_ttl: ttl }
          : selectedRow?.expiration !== undefined
            ? { expiration: selectedRow.expiration }
            : {}),
        ...(metadata !== undefined ? { metadata } : {}),
      });
    },
    onSuccess: async () => {
      setEditing(false);
      setEditedFile(null);
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId, namespaceId),
      });
      feedback.success("KV pair saved.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update the KV pair."),
  });

  const canSaveEdit =
    editing &&
    selectedReadReady &&
    !readingFile &&
    !saveEdit.isPending &&
    (!isSelectedBinary || editedFile !== null || binaryMetadataOrTtlChanged);

  function startEdit() {
    if (!selectedReadReady || !selectedValue.data) return;
    fileReadSeqRef.current += 1;
    setReadingFile(false);
    setEditedFile(null);
    setEditedValue(selectedValue.data.text ?? "");
    setEditedTtl("");
    setEditedMetadata(initialMetadataText);
    setEditing(true);
  }

  function toggleRow(keyName: string) {
    fileReadSeqRef.current += 1;
    setReadingFile(false);
    if (selectedKey === keyName) {
      setSelectedKey(null);
      setEditing(false);
      setEditedFile(null);
    } else {
      setSelectedKey(keyName);
      setEditing(false);
      setEditedFile(null);
    }
  }

  function downloadSelected(
    keyName: string,
    decoded: DecodedKvValue | undefined,
  ) {
    if (!decoded) return;
    const blob = new Blob([decoded.bytes.slice()], {
      type: decoded.isBinary
        ? "application/octet-stream"
        : "text/plain;charset=utf-8",
    });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    const base = keyName.split("/").filter(Boolean).at(-1) ?? "value";
    anchor.download = decoded.isBinary
      ? base
      : base.includes(".")
        ? base
        : `${base}.txt`;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1_000);
  }

  return (
    <div className="grid gap-5">
      <Card>
        <CardHeader>
          <CardTitle>Add entry</CardTitle>
        </CardHeader>
        <CardContent>
          <form
            className="grid gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              if (draftKey.trim() && !addEntry.isPending) addEntry.mutate();
            }}
          >
            <div className="grid gap-3 md:grid-cols-2">
              <Input
                label="Key"
                placeholder="profile/user-1"
                value={draftKey}
                onChange={(event) => setDraftKey(event.target.value)}
              />
              <Input
                label="Value"
                placeholder="Enter value"
                value={draftValue}
                onChange={(event) => setDraftValue(event.target.value)}
              />
            </div>

            {showAdvancedAdd ? (
              <div className="grid gap-3 md:grid-cols-2">
                <Input
                  label="Expiration TTL (seconds)"
                  type="number"
                  min={60}
                  placeholder="Optional, min 60s"
                  value={draftTtl}
                  onChange={(event) => setDraftTtl(event.target.value)}
                />
                <Textarea
                  label="Metadata (JSON)"
                  rows={2}
                  placeholder='{"source":"dashboard"}'
                  value={draftMetadata}
                  onChange={(event) => setDraftMetadata(event.target.value)}
                />
              </div>
            ) : null}

            <div className="flex flex-wrap items-center justify-between gap-2">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setShowAdvancedAdd((current) => !current)}
              >
                {showAdvancedAdd
                  ? "Hide TTL and metadata"
                  : "Set TTL or metadata"}
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={!draftKey.trim() || addEntry.isPending}
                loading={addEntry.isPending}
              >
                <IconPlus size={15} />
                Add entry
              </Button>
            </div>
          </form>
        </CardContent>
      </Card>

      <div className="flex flex-wrap items-center gap-2">
        <SearchInput
          value={prefix}
          onChange={setPrefix}
          placeholder="Search keys by prefix"
          aria-label="Search keys by prefix"
          className="min-w-52 flex-1"
        />
        <Button
          variant="secondary"
          disabled={keysQuery.isFetching}
          onClick={() => void keysQuery.refetch()}
        >
          Refresh
        </Button>
      </div>

      {keysQuery.isLoading ? (
        <LoadingState />
      ) : keysQuery.error ? (
        <ErrorState
          error={keysQuery.error}
          onRetry={() => void keysQuery.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={prefix.trim() ? "No matching keys" : "No KV pairs"}
          description={
            prefix.trim()
              ? "No keys matched that prefix in this namespace."
              : "Add a key-value pair above to inspect and edit entries."
          }
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-xl">
            <TableHeader>
              <TableRow>
                <TableHead className="w-10">
                  <span className="sr-only">Expand</span>
                </TableHead>
                <TableHead>Key</TableHead>
                <TableHead>Value</TableHead>
                <TableHead>Expiration</TableHead>
                <TableHead className="w-16 text-right">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((row) => {
                const isExpanded = selectedKey === row.name;
                return (
                  <Fragment key={row.name}>
                    <TableRow>
                      <TableCell>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={
                            isExpanded
                              ? `Collapse ${row.name}`
                              : `Expand ${row.name}`
                          }
                          aria-expanded={isExpanded}
                          onClick={() => toggleRow(row.name)}
                        >
                          {isExpanded ? (
                            <IconChevronDown size={16} />
                          ) : (
                            <IconChevronRight size={16} />
                          )}
                        </Button>
                      </TableCell>
                      <TableCell className="max-w-xs truncate font-mono text-xs font-medium">
                        {row.name}
                      </TableCell>
                      <TableCell className="text-fg-muted max-w-md truncate font-mono text-xs">
                        {row.previewUnavailable ? (
                          <Badge tone="neutral">Binary / expand to view</Badge>
                        ) : (
                          (row.preview ?? "—")
                        )}
                      </TableCell>
                      <TableCell className="text-fg-muted text-xs">
                        {row.expiration
                          ? formatDateTime(row.expiration * 1000)
                          : "Never"}
                      </TableCell>
                      <TableCell className="text-right">
                        <Menu.Root>
                          <Menu.Trigger
                            render={
                              <Button
                                variant="ghost"
                                size="icon"
                                aria-label={`More actions for ${row.name}`}
                              >
                                <IconDotsVertical size={16} />
                              </Button>
                            }
                          />
                          <Menu.Portal>
                            <Menu.Positioner sideOffset={4} className="z-50">
                              <Menu.Popup className="border-line bg-elevated min-w-36 rounded-lg border p-1 shadow-lg outline-none">
                                <Menu.Item
                                  render={
                                    <button
                                      type="button"
                                      className="text-danger data-[highlighted]:bg-danger-soft/50 flex w-full cursor-pointer items-center gap-2 rounded-md px-2.5 py-2 text-left text-sm outline-none"
                                      onClick={() =>
                                        setDeleteKeyTarget(row.name)
                                      }
                                    >
                                      <IconTrash size={15} />
                                      Delete
                                    </button>
                                  }
                                />
                              </Menu.Popup>
                            </Menu.Positioner>
                          </Menu.Portal>
                        </Menu.Root>
                      </TableCell>
                    </TableRow>

                    {isExpanded ? (
                      <TableRow className="bg-subtle/40 hover:bg-subtle/40">
                        <TableCell colSpan={5} className="p-4">
                          <div className="grid gap-4">
                            <div className="flex flex-wrap items-center justify-between gap-2">
                              <div className="flex flex-wrap items-center gap-2">
                                <span className="text-fg font-mono text-xs font-semibold">
                                  {row.name}
                                </span>
                                {row.expiration ? (
                                  <Badge tone="info">
                                    Expires{" "}
                                    {formatDateTime(row.expiration * 1000)}
                                  </Badge>
                                ) : null}
                              </div>
                              <div className="flex flex-wrap items-center gap-2">
                                {!editing ? (
                                  <>
                                    <Button
                                      variant="secondary"
                                      size="sm"
                                      disabled={!selectedReadReady}
                                      onClick={() =>
                                        downloadSelected(
                                          row.name,
                                          selectedValue.data,
                                        )
                                      }
                                    >
                                      <IconDownload size={14} />
                                      Download
                                    </Button>
                                    <Button
                                      variant="secondary"
                                      size="sm"
                                      disabled={!selectedReadReady}
                                      onClick={startEdit}
                                    >
                                      <IconEdit size={14} />
                                      {selectedValue.data?.isBinary
                                        ? "Replace"
                                        : "Edit"}
                                    </Button>
                                  </>
                                ) : (
                                  <>
                                    <label className="border-line-strong bg-surface text-fg hover:bg-subtle inline-flex cursor-pointer items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium">
                                      <IconUpload size={14} />
                                      <span>
                                        {readingFile
                                          ? "Reading…"
                                          : "Upload value"}
                                      </span>
                                      <input
                                        ref={uploadInput}
                                        type="file"
                                        aria-label="Upload value"
                                        className="sr-only"
                                        onChange={async (event) => {
                                          const file = event.target.files?.[0];
                                          event.target.value = "";
                                          if (!file) return;
                                          const seq =
                                            (fileReadSeqRef.current += 1);
                                          setReadingFile(true);
                                          try {
                                            const decoded = decodeKvValueBytes(
                                              await file.arrayBuffer(),
                                            );
                                            if (
                                              fileReadSeqRef.current !== seq
                                            ) {
                                              return;
                                            }
                                            setEditedFile(file);
                                            setEditedValue(decoded.text ?? "");
                                          } catch (error) {
                                            if (
                                              fileReadSeqRef.current === seq
                                            ) {
                                              feedback.failure(
                                                error,
                                                "Unable to read selected file.",
                                              );
                                            }
                                          } finally {
                                            if (
                                              fileReadSeqRef.current === seq
                                            ) {
                                              setReadingFile(false);
                                            }
                                          }
                                        }}
                                      />
                                    </label>
                                    <Button
                                      variant="secondary"
                                      size="sm"
                                      disabled={saveEdit.isPending}
                                      onClick={() => {
                                        fileReadSeqRef.current += 1;
                                        setReadingFile(false);
                                        setEditing(false);
                                        setEditedFile(null);
                                        setSelectedKey(null);
                                      }}
                                    >
                                      Cancel
                                    </Button>
                                    <Button
                                      variant="primary"
                                      size="sm"
                                      disabled={!canSaveEdit}
                                      loading={saveEdit.isPending}
                                      onClick={() => saveEdit.mutate()}
                                    >
                                      Save
                                    </Button>
                                  </>
                                )}
                              </div>
                            </div>

                            {selectedValue.isLoading ? (
                              <LoadingState rows={2} />
                            ) : selectedValue.error ? (
                              <ErrorState error={selectedValue.error} />
                            ) : (
                              <div className="grid gap-3">
                                {editing && editedFile ? (
                                  <Alert tone="info">
                                    Ready to upload raw file{" "}
                                    <code className="font-mono text-xs">
                                      {editedFile.name}
                                    </code>{" "}
                                    ({editedFile.size.toLocaleString()} bytes).
                                  </Alert>
                                ) : selectedValue.data?.isBinary ? (
                                  <div className="grid gap-2">
                                    <Alert tone="warning">
                                      Binary value (
                                      {selectedValue.data.bytes.byteLength.toLocaleString()}{" "}
                                      bytes, non-UTF-8).{" "}
                                      {editing
                                        ? "Text editing is disabled for binary values. Upload a replacement file, or update TTL/metadata to preserve the existing bytes."
                                        : "Download preserves raw bytes; click Replace to upload a new file."}
                                    </Alert>
                                    <CodeViewer
                                      code={formatBinaryPreview(
                                        selectedValue.data.bytes,
                                      )}
                                      maxHeightClassName="max-h-32"
                                    />
                                  </div>
                                ) : (
                                  <Textarea
                                    label="Selected value"
                                    aria-label="Selected value"
                                    rows={5}
                                    className="font-mono text-xs"
                                    readOnly={!editing}
                                    value={
                                      editing
                                        ? editedValue
                                        : (selectedValue.data?.text ??
                                          row.preview ??
                                          "")
                                    }
                                    onChange={(event) => {
                                      setEditedFile(null);
                                      setEditedValue(event.target.value);
                                    }}
                                  />
                                )}
                                {editing ? (
                                  <div className="grid gap-3 md:grid-cols-2">
                                    <Input
                                      label="Expiration TTL (seconds)"
                                      type="number"
                                      min={60}
                                      placeholder="Leave blank to preserve current expiration"
                                      value={editedTtl}
                                      onChange={(event) =>
                                        setEditedTtl(event.target.value)
                                      }
                                    />
                                    <Textarea
                                      label="Metadata (JSON)"
                                      rows={3}
                                      placeholder='{"tag":"v1"}'
                                      value={editedMetadata}
                                      onChange={(event) =>
                                        setEditedMetadata(event.target.value)
                                      }
                                    />
                                  </div>
                                ) : row.metadata !== undefined ? (
                                  <div className="grid gap-1">
                                    <span className="text-fg-muted text-xs font-medium">
                                      Metadata
                                    </span>
                                    <CodeViewer
                                      code={JSON.stringify(
                                        row.metadata,
                                        null,
                                        2,
                                      )}
                                      language="json"
                                      maxHeightClassName="max-h-40"
                                    />
                                  </div>
                                ) : null}
                              </div>
                            )}
                          </div>
                        </TableCell>
                      </TableRow>
                    ) : null}
                  </Fragment>
                );
              })}
            </TableBody>
          </Table>
        </Card>
      )}

      {keysQuery.hasNextPage ? (
        <div className="flex justify-center">
          <Button
            variant="secondary"
            loading={keysQuery.isFetchingNextPage}
            onClick={() => void keysQuery.fetchNextPage()}
          >
            Load more keys
          </Button>
        </div>
      ) : null}

      <ConfirmDialog
        open={deleteKeyTarget !== null}
        onOpenChange={(open) => {
          if (!open) setDeleteKeyTarget(null);
        }}
        title={`Delete ${deleteKeyTarget ?? "key"}`}
        description="Deleting this KV pair immediately removes it from the namespace."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={deleteKeyTarget ?? ""}
        requireMatchLabel="Key name"
        onConfirm={async () => {
          if (!deleteKeyTarget || !client || !instanceId) return;
          try {
            await client.kv.namespaces.values.delete(deleteKeyTarget, {
              account_id: instanceId,
              namespace_id: namespaceId,
            });
          } catch (error) {
            feedback.failure(error, "Unable to delete the KV pair.");
            throw error;
          }
          if (selectedKey === deleteKeyTarget) {
            setSelectedKey(null);
            setEditing(false);
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.kv(instanceId, namespaceId),
          });
          feedback.success("KV pair deleted.");
        }}
      />
    </div>
  );
}

export function KvBulkSection({ namespaceId }: { namespaceId: string }) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [getKeysInput, setGetKeysInput] = useState("");
  const [getResult, setGetResult] = useState<string | null>(null);
  const [writeJson, setWriteJson] = useState(
    '[\n  { "key": "example:1", "value": "hello" }\n]',
  );
  const [deleteKeysInput, setDeleteKeysInput] = useState("");
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);
  const [bulkError, setBulkError] = useState<string | null>(null);
  const [bulkPartialWarning, setBulkPartialWarning] = useState<string | null>(
    null,
  );

  const parseKeyLines = (input: string) =>
    input
      .split(/[\n,]/)
      .map((item) => item.trim())
      .filter(Boolean);

  const pendingDeleteKeys = parseKeyLines(deleteKeysInput);

  const bulkGet = useMutation({
    mutationFn: async () => {
      setBulkError(null);
      setBulkPartialWarning(null);
      const keys = parseKeyLines(getKeysInput);
      if (!keys.length) throw new Error("Enter at least one key.");
      return client!.kv.namespaces.bulkGet(namespaceId, {
        account_id: instanceId!,
        keys,
        type: "text",
      });
    },
    onSuccess: (data) => {
      setGetResult(JSON.stringify(data, null, 2));
    },
    onError: (error) => setBulkError(formatApiError(error, "Bulk get failed.")),
  });

  const bulkWrite = useMutation({
    mutationFn: async () => {
      setBulkError(null);
      setBulkPartialWarning(null);
      const parsed: unknown = JSON.parse(writeJson);
      if (!Array.isArray(parsed) || parsed.length === 0) {
        throw new Error("Provide a non-empty JSON array of KV entries.");
      }
      const entries = parsed as Array<{
        key: string;
        value: string;
        expiration?: number;
        expiration_ttl?: number;
        metadata?: unknown;
      }>;
      const result = await client!.kv.namespaces.bulkUpdate(namespaceId, {
        account_id: instanceId!,
        body: entries,
      });
      return { result, entries };
    },
    onSuccess: async ({ result, entries }) => {
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId, namespaceId),
      });
      const summary = summarizeBulkKvResult(result, entries.length);
      if (summary.isPartial) {
        const failedSet = new Set(summary.unsuccessfulKeys);
        const failedEntries = entries.filter((item) => failedSet.has(item.key));
        if (failedEntries.length > 0) {
          setWriteJson(JSON.stringify(failedEntries, null, 2));
        }
        const message = `Wrote ${summary.successfulCount} keys; ${summary.unsuccessfulKeys.length} failed (${summary.unsuccessfulKeys.join(", ")}). Failed entries remain in the editor for retry.`;
        setBulkPartialWarning(message);
        feedback.info(message);
      } else {
        feedback.success(`Wrote ${summary.successfulCount} KV pairs.`);
      }
    },
    onError: (error) =>
      setBulkError(formatApiError(error, "Bulk write failed.")),
  });

  const bulkDelete = useMutation({
    mutationFn: async () => {
      setBulkError(null);
      setBulkPartialWarning(null);
      const keys = parseKeyLines(deleteKeysInput);
      if (!keys.length) throw new Error("Enter at least one key to delete.");
      const result = await client!.kv.namespaces.bulkDelete(namespaceId, {
        account_id: instanceId!,
        body: keys,
      });
      return { result, keys };
    },
    onSuccess: async ({ result, keys }) => {
      await queryClient.invalidateQueries({
        queryKey: queryKeys.kv(instanceId, namespaceId),
      });
      const summary = summarizeBulkKvResult(result, keys.length);
      if (summary.isPartial) {
        setDeleteKeysInput(summary.unsuccessfulKeys.join("\n"));
        const message = `Deleted ${summary.successfulCount} keys; ${summary.unsuccessfulKeys.length} failed (${summary.unsuccessfulKeys.join(", ")}). Failed keys remain listed for retry.`;
        setBulkPartialWarning(message);
        feedback.info(message);
      } else {
        setDeleteKeysInput("");
        feedback.success(`Deleted ${summary.successfulCount} KV keys.`);
      }
    },
    onError: (error) =>
      setBulkError(formatApiError(error, "Bulk delete failed.")),
  });

  return (
    <div className="grid gap-5">
      {bulkError ? <Alert tone="danger">{bulkError}</Alert> : null}
      {bulkPartialWarning ? (
        <Alert tone="warning">{bulkPartialWarning}</Alert>
      ) : null}

      <Card>
        <CardHeader>
          <CardTitle>Bulk get</CardTitle>
        </CardHeader>
        <CardContent className="grid gap-3">
          <Textarea
            label="Keys (comma or newline separated)"
            rows={3}
            placeholder="key-1&#10;key-2"
            value={getKeysInput}
            onChange={(event) => setGetKeysInput(event.target.value)}
          />
          <div>
            <Button
              variant="secondary"
              loading={bulkGet.isPending}
              onClick={() => bulkGet.mutate()}
            >
              Fetch keys
            </Button>
          </div>
          {getResult ? <CodeViewer code={getResult} language="json" /> : null}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Bulk write</CardTitle>
        </CardHeader>
        <CardContent className="grid gap-3">
          <Textarea
            label="KV entries JSON"
            rows={6}
            className="font-mono text-xs"
            value={writeJson}
            onChange={(event) => setWriteJson(event.target.value)}
          />
          <div>
            <Button
              variant="primary"
              loading={bulkWrite.isPending}
              onClick={() => bulkWrite.mutate()}
            >
              Write entries
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Bulk delete</CardTitle>
        </CardHeader>
        <CardContent className="grid gap-3">
          <Textarea
            label="Keys to delete (comma or newline separated)"
            rows={3}
            placeholder="stale-key-1&#10;stale-key-2"
            value={deleteKeysInput}
            onChange={(event) => setDeleteKeysInput(event.target.value)}
          />
          <div>
            <Button
              variant="danger"
              disabled={pendingDeleteKeys.length === 0 || bulkDelete.isPending}
              loading={bulkDelete.isPending}
              onClick={() => setConfirmDeleteOpen(true)}
            >
              Delete keys
            </Button>
          </div>
        </CardContent>
      </Card>

      <ConfirmDialog
        open={confirmDeleteOpen}
        onOpenChange={setConfirmDeleteOpen}
        title={`Delete ${pendingDeleteKeys.length} KV key${pendingDeleteKeys.length === 1 ? "" : "s"}`}
        description={`Deleting ${pendingDeleteKeys.length} key${pendingDeleteKeys.length === 1 ? "" : "s"} immediately removes them from this namespace.`}
        confirmLabel="Delete keys"
        tone="danger"
        loading={bulkDelete.isPending}
        onConfirm={async () => {
          await bulkDelete.mutateAsync();
        }}
      />
    </div>
  );
}
