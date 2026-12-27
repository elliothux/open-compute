import { IconPlus } from "@tabler/icons-react";
import { useQueries, useQuery } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useDeferredValue, useState } from "react";
import { Button } from "../../components/ui/button";
import { Card } from "../../components/ui/card";
import {
  CatalogToolbar,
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
import { formatBytes, readCursorInfo } from "../../lib/format";
import {
  createV4HttpError,
  type ManagementClient,
} from "../../lib/management-client";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";

const PER_PAGE = 50;

export interface R2BucketListPage {
  buckets: Array<{ name?: string; creation_date?: string }>;
  cursor: string | undefined;
  totalCount: number | undefined;
}

/** Read the full v4 R2 bucket list envelope via .asResponse() so result_info.cursor is preserved. */
export async function listR2BucketsPage(
  client: ManagementClient,
  params: {
    account_id: string;
    name_contains?: string;
    cursor?: string;
    per_page?: number;
  },
  signal?: AbortSignal,
): Promise<R2BucketListPage> {
  const response = await client.r2.buckets
    .list(params, signal ? { signal } : undefined)
    .asResponse();
  const rawText = await response.text();
  let parsed: unknown = null;
  if (rawText.trim().length > 0) {
    try {
      parsed = JSON.parse(rawText);
    } catch {
      parsed = null;
    }
  }
  const envelope =
    parsed !== null && typeof parsed === "object"
      ? (parsed as {
          success?: boolean;
          errors?: Array<{ message?: string }>;
          result?: {
            buckets?: Array<{ name?: string; creation_date?: string }>;
          };
        })
      : null;
  if (!response.ok || envelope?.success === false) {
    const message = envelope?.errors
      ?.map((item) => item.message)
      .filter((msg): msg is string => Boolean(msg && msg.trim()))
      .join("; ");
    throw createV4HttpError(
      response.status,
      message || `Unable to list R2 buckets (HTTP ${response.status}).`,
      parsed ?? undefined,
      response.headers,
    );
  }
  const buckets = Array.isArray(envelope?.result?.buckets)
    ? envelope.result.buckets
    : [];
  const { cursor, totalCount } = readCursorInfo(parsed);
  return { buckets, cursor, totalCount };
}

export const Route = createFileRoute("/r2/")({
  component: R2IndexPage,
});

function R2IndexPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search.trim());
  const [cursor, setCursor] = useState<string | undefined>(undefined);
  const [cursorHistory, setCursorHistory] = useState<Array<string | undefined>>(
    [],
  );
  const enabled = client !== null && instanceId !== null;

  const buckets = useQuery({
    queryKey: queryKeys.r2(instanceId, "list", deferredSearch, cursor ?? ""),
    queryFn: ({ signal }) =>
      listR2BucketsPage(
        client!,
        {
          account_id: instanceId!,
          ...(deferredSearch ? { name_contains: deferredSearch } : {}),
          ...(cursor ? { cursor } : {}),
          per_page: PER_PAGE,
        },
        signal,
      ),
    enabled,
  });

  const pageBuckets = buckets.data?.buckets ?? [];
  const nextCursor = buckets.data?.cursor;
  const totalCount = buckets.data?.totalCount;

  const usageQueries = useQueries({
    queries: pageBuckets.map((bucket) => ({
      queryKey: queryKeys.r2(instanceId, bucket.name ?? "", "usage"),
      queryFn: ({ signal }: { signal: AbortSignal }) =>
        client!.openCompute.r2.usage.get(instanceId!, bucket.name ?? "", {
          signal,
        }),
      enabled: enabled && Boolean(bucket.name),
    })),
  });

  function handleSearchChange(next: string) {
    setSearch(next);
    setCursor(undefined);
    setCursorHistory([]);
  }

  return (
    <div>
      <PageHeader
        title="R2 object storage"
        description="Manage S3-compatible buckets, browse prefixes, upload files or folders, and inspect objects."
        actions={
          <Button
            variant="primary"
            onClick={() => void navigate({ to: "/r2/new" })}
          >
            <IconPlus size={16} />
            Create bucket
          </Button>
        }
      />

      <CatalogToolbar
        value={search}
        onChange={handleSearchChange}
        placeholder="Search buckets"
        onRefresh={() => void buckets.refetch()}
        refreshing={buckets.isFetching}
      />

      {buckets.isLoading ? (
        <LoadingState />
      ) : buckets.error ? (
        <ErrorState
          error={buckets.error}
          onRetry={() => void buckets.refetch()}
        />
      ) : pageBuckets.length === 0 ? (
        <EmptyState
          title={deferredSearch ? "No matching buckets" : "No R2 buckets"}
          description={
            deferredSearch
              ? "Try a different bucket name."
              : "Create an R2 bucket to store objects and bind to your Workers."
          }
          action={
            deferredSearch ? undefined : (
              <Button
                variant="primary"
                onClick={() => void navigate({ to: "/r2/new" })}
              >
                Create bucket
              </Button>
            )
          }
        />
      ) : (
        <div className="grid gap-4">
          <Card className="overflow-hidden">
            <Table className="min-w-lg">
              <TableHeader>
                <TableRow>
                  <TableHead>Bucket</TableHead>
                  <TableHead>Objects</TableHead>
                  <TableHead>Size</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {pageBuckets.map((bucket, index) => {
                  const name = bucket.name ?? "";
                  const usage = usageQueries[index]?.data;
                  return (
                    <TableRow key={name}>
                      <TableCell className="font-medium">
                        <Link
                          to="/r2/$bucketId"
                          params={{ bucketId: name }}
                          className="text-fg hover:text-accent hover:underline"
                        >
                          {name}
                        </Link>
                      </TableCell>
                      <TableCell className="text-fg-muted tabular-nums">
                        {usage !== undefined ? String(usage.object_count) : "—"}
                      </TableCell>
                      <TableCell className="text-fg-muted tabular-nums">
                        {usage !== undefined
                          ? formatBytes(usage.size_bytes ?? 0)
                          : "—"}
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </Card>

          {cursorHistory.length > 0 || nextCursor ? (
            <div className="text-fg-muted flex items-center justify-between gap-3 text-sm">
              <span>
                Page {cursorHistory.length + 1}
                {typeof totalCount === "number"
                  ? ` · ${totalCount.toLocaleString()} total`
                  : ""}
              </span>
              <div className="flex items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={cursorHistory.length === 0 || buckets.isFetching}
                  onClick={() => {
                    const prev = cursorHistory.at(-1);
                    setCursorHistory((hist) => hist.slice(0, -1));
                    setCursor(prev);
                  }}
                >
                  Previous page
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={!nextCursor || buckets.isFetching}
                  onClick={() => {
                    if (!nextCursor) return;
                    setCursorHistory((hist) => [...hist, cursor]);
                    setCursor(nextCursor);
                  }}
                >
                  Next page
                </Button>
              </div>
            </div>
          ) : null}
        </div>
      )}
    </div>
  );
}
