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
import { formatBytes } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";

const PAGE_SIZE = 10;

export const Route = createFileRoute("/r2/")({
  component: R2IndexPage,
});

function R2IndexPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const [search, setSearch] = useState("");
  const deferredSearch = useDeferredValue(search.trim());
  const [pageIndex, setPageIndex] = useState(0);
  const enabled = client !== null && instanceId !== null;

  const buckets = useQuery({
    queryKey: queryKeys.r2(instanceId, "list", deferredSearch),
    queryFn: ({ signal }) =>
      client!.r2.buckets.list(
        {
          account_id: instanceId!,
          ...(deferredSearch ? { name_contains: deferredSearch } : {}),
          per_page: 100,
        },
        { signal },
      ),
    enabled,
  });

  const allBuckets = buckets.data?.buckets ?? [];
  const totalPages = Math.max(1, Math.ceil(allBuckets.length / PAGE_SIZE));
  const safePage = Math.min(pageIndex, totalPages - 1);
  const pageBuckets = allBuckets.slice(
    safePage * PAGE_SIZE,
    safePage * PAGE_SIZE + PAGE_SIZE,
  );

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
    setPageIndex(0);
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
      ) : allBuckets.length === 0 ? (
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

          {allBuckets.length > PAGE_SIZE ? (
            <div className="text-fg-muted flex items-center justify-between gap-3 text-sm">
              <span>
                Page {safePage + 1} of {totalPages}
              </span>
              <div className="flex items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={safePage === 0}
                  onClick={() => setPageIndex(Math.max(0, safePage - 1))}
                >
                  Previous page
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={safePage >= totalPages - 1}
                  onClick={() =>
                    setPageIndex(Math.min(totalPages - 1, safePage + 1))
                  }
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
