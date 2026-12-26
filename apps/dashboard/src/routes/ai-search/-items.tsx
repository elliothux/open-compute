import {
  IconFilter,
  IconPlus,
  IconRefresh,
  IconTrash,
  IconUpload,
} from "@tabler/icons-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Fragment, useDeferredValue, useState } from "react";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { ErrorState } from "../../components/ui/empty-state";
import { Input, SearchInput } from "../../components/ui/input";
import { Select } from "../../components/ui/select";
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
import { AiSearchItemDetail } from "./-item-detail";
import { AiSearchUploadDialog } from "./-upload-dialog";

type ItemStatusFilter =
  "all" | "queued" | "running" | "completed" | "skipped" | "error";

type ItemSourceFilter = "all" | "builtin" | "r2";

interface MetadataFilterRow {
  id: string;
  field: string;
  value: string;
}

const PAGE_SIZE = 20;

export function AiSearchItemsSection({
  namespaceName,
  instanceId,
  customMetadataFields,
}: {
  namespaceName: string;
  instanceId: string;
  customMetadataFields: readonly string[];
}) {
  const { client, instanceId: accountId } = useAuth();
  const queryClient = useQueryClient();
  const enabled = client !== null && accountId !== null;

  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search.trim());
  const [status, setStatus] = useState<ItemStatusFilter>("all");
  const [page, setPage] = useState(1);

  const [filtersOpen, setFiltersOpen] = useState(false);
  const [draftSource, setDraftSource] = useState<ItemSourceFilter>("all");
  const [draftFilters, setDraftFilters] = useState<MetadataFilterRow[]>([]);
  const [appliedSource, setAppliedSource] = useState<ItemSourceFilter>("all");
  const [appliedMetadata, setAppliedMetadata] = useState<
    Record<string, string>
  >({});

  const [selectedItemId, setSelectedItemId] = useState<string | null>(null);
  const [uploadOpen, setUploadOpen] = useState(false);

  const activeFilterCount =
    (appliedSource !== "all" ? 1 : 0) + Object.keys(appliedMetadata).length;

  const hasSearchOrFilters =
    Boolean(deferredSearch) || status !== "all" || activeFilterCount > 0;

  const metadataFilterJson =
    Object.keys(appliedMetadata).length > 0
      ? JSON.stringify(appliedMetadata)
      : undefined;

  const items = useQuery({
    queryKey: queryKeys.aiSearch(
      accountId,
      namespaceName,
      instanceId,
      "items",
      page,
      deferredSearch,
      status,
      appliedSource,
      metadataFilterJson ?? "",
    ),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.items.list(
        instanceId,
        {
          account_id: accountId!,
          namespace: namespaceName,
          page,
          per_page: PAGE_SIZE,
          sort_by: "modified_at",
          ...(deferredSearch ? { search: deferredSearch } : {}),
          ...(status !== "all" ? { status } : {}),
          ...(appliedSource !== "all" ? { source: appliedSource } : {}),
          ...(metadataFilterJson
            ? { metadata_filter: metadataFilterJson }
            : {}),
        },
        { signal },
      ),
    enabled,
  });

  const rows = items.data?.result ?? [];

  function applyFilters() {
    const nextMeta: Record<string, string> = {};
    for (const row of draftFilters) {
      if (row.field.trim() && row.value.trim()) {
        nextMeta[row.field.trim()] = row.value.trim();
      }
    }
    setAppliedSource(draftSource);
    setAppliedMetadata(nextMeta);
    setPage(1);
    setFiltersOpen(false);
  }

  function clearDraftFilters() {
    setDraftSource("all");
    setDraftFilters([]);
  }

  return (
    <div className="grid gap-4">
      <div className="flex flex-wrap items-center gap-2">
        <SearchInput
          value={search}
          onChange={(next) => {
            setSearch(next);
            setPage(1);
          }}
          placeholder="Search items"
          aria-label="Search items"
          className="min-w-48 flex-1"
        />

        <div className="w-36">
          <Select
            aria-label="Item status"
            value={status}
            onValueChange={(next) => {
              setStatus(next as ItemStatusFilter);
              setPage(1);
            }}
            options={[
              { label: "All", value: "all" },
              { label: "Queued", value: "queued" },
              { label: "Running", value: "running" },
              { label: "Completed", value: "completed" },
              { label: "Skipped", value: "skipped" },
              { label: "Error", value: "error" },
            ]}
          />
        </div>

        <Button
          variant="secondary"
          onClick={() => setFiltersOpen((open) => !open)}
        >
          <IconFilter size={15} />
          {activeFilterCount > 0 ? `Filters ${activeFilterCount}` : "Filters"}
        </Button>

        <Button
          variant="secondary"
          aria-label="Refresh items"
          disabled={items.isFetching}
          onClick={() => void items.refetch()}
        >
          <IconRefresh
            size={15}
            className={items.isFetching ? "animate-spin" : ""}
          />
        </Button>

        <Button variant="primary" onClick={() => setUploadOpen(true)}>
          <IconUpload size={15} />
          Upload file
        </Button>
      </div>

      {filtersOpen ? (
        <Card>
          <CardContent className="grid gap-4 pt-5">
            <div className="grid gap-3 md:grid-cols-2">
              <Select
                label="Source"
                aria-label="Source"
                value={draftSource}
                onValueChange={(next) =>
                  setDraftSource(next as ItemSourceFilter)
                }
                options={[
                  { label: "All sources", value: "all" },
                  { label: "Built-in storage", value: "builtin" },
                  { label: "R2 bucket", value: "r2" },
                ]}
              />
            </div>

            <div className="grid gap-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-fg text-sm font-medium">
                  Metadata filters
                </span>
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() =>
                    setDraftFilters((current) => [
                      ...current,
                      {
                        id: crypto.randomUUID(),
                        field: customMetadataFields[0] ?? "category",
                        value: "",
                      },
                    ])
                  }
                >
                  <IconPlus size={14} />
                  Add filter
                </Button>
              </div>

              {draftFilters.map((row) => (
                <div
                  key={row.id}
                  className="grid items-end gap-2 sm:grid-cols-[1fr_1fr_auto]"
                >
                  <Input
                    label="Field"
                    value={row.field}
                    onChange={(event) =>
                      setDraftFilters((current) =>
                        current.map((entry) =>
                          entry.id === row.id
                            ? { ...entry, field: event.target.value }
                            : entry,
                        ),
                      )
                    }
                  />
                  <Input
                    label="Value"
                    value={row.value}
                    onChange={(event) =>
                      setDraftFilters((current) =>
                        current.map((entry) =>
                          entry.id === row.id
                            ? { ...entry, value: event.target.value }
                            : entry,
                        ),
                      )
                    }
                  />
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label="Remove filter"
                    onClick={() =>
                      setDraftFilters((current) =>
                        current.filter((entry) => entry.id !== row.id),
                      )
                    }
                  >
                    <IconTrash size={15} />
                  </Button>
                </div>
              ))}
            </div>

            <div className="flex flex-wrap items-center justify-end gap-2">
              <Button variant="ghost" size="sm" onClick={clearDraftFilters}>
                Clear all
              </Button>
              <Button variant="primary" size="sm" onClick={applyFilters}>
                Apply
              </Button>
            </div>
          </CardContent>
        </Card>
      ) : null}

      {items.isLoading ? (
        <LoadingState />
      ) : items.error ? (
        <ErrorState error={items.error} onRetry={() => void items.refetch()} />
      ) : rows.length === 0 ? (
        <Card className="flex min-h-52 flex-col items-center justify-center gap-2 px-6 py-10 text-center">
          <h2 className="text-fg text-lg font-semibold">
            {hasSearchOrFilters ? "No matching items" : "No items found"}
          </h2>
          <p className="text-fg-muted text-sm">
            {hasSearchOrFilters
              ? "Adjust your search or metadata filters to inspect indexed items."
              : "Upload files or trigger an indexing job to populate this instance."}
          </p>
        </Card>
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Key</TableHead>
                <TableHead>Status</TableHead>
                <TableHead>Last seen</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((item) => {
                const isSelected = selectedItemId === item.id;
                return (
                  <Fragment key={item.id}>
                    <TableRow
                      className="cursor-pointer"
                      onClick={() =>
                        setSelectedItemId(isSelected ? null : item.id)
                      }
                    >
                      <TableCell className="text-fg font-mono text-xs font-medium">
                        {item.key}
                      </TableCell>
                      <TableCell>
                        <Badge tone="neutral">{item.status}</Badge>
                      </TableCell>
                      <TableCell className="text-fg-muted text-xs">
                        {formatDateTime(item.last_seen_at)}
                      </TableCell>
                    </TableRow>
                    {isSelected ? (
                      <TableRow className="bg-subtle/40 hover:bg-subtle/40">
                        <TableCell colSpan={3} className="p-4">
                          <AiSearchItemDetail
                            namespaceName={namespaceName}
                            instanceId={instanceId}
                            itemId={item.id}
                            itemKey={item.key}
                            onDeleted={() => setSelectedItemId(null)}
                          />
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

      {page > 1 || rows.length === PAGE_SIZE ? (
        <div className="flex items-center justify-end gap-2 text-sm">
          <Button
            variant="secondary"
            size="sm"
            disabled={page === 1}
            onClick={() => setPage((current) => Math.max(1, current - 1))}
          >
            Previous
          </Button>
          <span className="text-fg-muted text-xs">Page {page}</span>
          <Button
            variant="secondary"
            size="sm"
            disabled={rows.length < PAGE_SIZE}
            onClick={() => setPage((current) => current + 1)}
          >
            Next
          </Button>
        </div>
      ) : null}

      <AiSearchUploadDialog
        open={uploadOpen}
        onOpenChange={setUploadOpen}
        namespaceName={namespaceName}
        instanceId={instanceId}
        onUploaded={async () => {
          await queryClient.invalidateQueries({
            queryKey: queryKeys.aiSearch(accountId, namespaceName, instanceId),
          });
        }}
      />
    </div>
  );
}
