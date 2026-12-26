import { useInfiniteQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { Alert } from "../../components/ui/alert";
import { Badge } from "../../components/ui/badge";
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
import { formatDateTime } from "../../lib/format";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";

export const Route = createFileRoute("/durable-objects/")({
  component: DurableObjectsIndexPage,
});

function availabilityTone(
  availability: string,
): "success" | "warning" | "danger" | "neutral" {
  if (availability === "healthy") return "success";
  if (availability === "degraded") return "warning";
  if (availability === "unavailable") return "danger";
  return "neutral";
}

function DurableObjectsIndexPage() {
  const { client, instanceId } = useAuth();
  const [search, setSearch] = useState("");
  const enabled = client !== null && instanceId !== null;

  const namespaces = useInfiniteQuery({
    queryKey: queryKeys.durableObjects(instanceId, "list"),
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) =>
      client!.openCompute.durableObjects.list(instanceId!, {
        signal,
        query: {
          per_page: 100,
          ...(pageParam ? { cursor: pageParam } : {}),
        },
      }),
    getNextPageParam: (lastPage) => lastPage.next_cursor || undefined,
    enabled,
  });

  const rows = useMemo(() => {
    const items = namespaces.data?.pages.flatMap((page) => page.items) ?? [];
    const term = search.trim().toLowerCase();
    if (!term) return items;
    return items.filter(
      (item) =>
        item.name.toLowerCase().includes(term) ||
        item.class_name.toLowerCase().includes(term) ||
        item.script_name.toLowerCase().includes(term) ||
        item.id.toLowerCase().includes(term),
    );
  }, [namespaces.data, search]);

  return (
    <div className="grid gap-4">
      <PageHeader
        title="Durable Objects"
        description="Inspect Durable Object namespaces and recorded object instances owned by deployed Workers."
      />

      <Alert tone="info" title="Runtime inspection scope">
        Durable Object namespaces are created and migrated through Worker
        deployments. This view reflects real namespace and instance metadata
        exposed by the management API without private storage debug hooks.
      </Alert>

      <CatalogToolbar
        value={search}
        onChange={setSearch}
        placeholder="Search namespaces, scripts, or classes"
        onRefresh={() => void namespaces.refetch()}
        refreshing={namespaces.isFetching}
      />

      {namespaces.isLoading ? (
        <LoadingState />
      ) : namespaces.error ? (
        <ErrorState
          error={namespaces.error}
          onRetry={() => void namespaces.refetch()}
        />
      ) : rows.length === 0 ? (
        <EmptyState
          title={
            search.trim()
              ? "No matching Durable Object namespaces"
              : "No Durable Object namespaces"
          }
          description="Deploy a Worker exporting a Durable Object class and migration to create a namespace."
        />
      ) : (
        <Card className="overflow-hidden">
          <Table className="min-w-2xl">
            <TableHeader>
              <TableRow>
                <TableHead>Namespace</TableHead>
                <TableHead>Worker</TableHead>
                <TableHead>Class</TableHead>
                <TableHead>State</TableHead>
                <TableHead>Availability</TableHead>
                <TableHead>Modified</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((namespace) => (
                <TableRow key={namespace.id}>
                  <TableCell className="font-medium">
                    <Link
                      to="/durable-objects/$namespaceId"
                      params={{ namespaceId: namespace.id }}
                      className="text-fg hover:text-accent hover:underline"
                    >
                      {namespace.name}
                    </Link>
                  </TableCell>
                  <TableCell className="font-mono text-xs">
                    {namespace.script_name}
                  </TableCell>
                  <TableCell className="font-mono text-xs">
                    {namespace.class_name}
                  </TableCell>
                  <TableCell>
                    <Badge tone="neutral">{namespace.state}</Badge>
                  </TableCell>
                  <TableCell>
                    <Badge tone={availabilityTone(namespace.availability)}>
                      {namespace.availability}
                    </Badge>
                  </TableCell>
                  <TableCell className="text-fg-muted text-xs">
                    {formatDateTime(namespace.modified_on)}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </Card>
      )}

      {namespaces.hasNextPage ? (
        <div className="flex justify-center">
          <Button
            variant="secondary"
            loading={namespaces.isFetchingNextPage}
            onClick={() => void namespaces.fetchNextPage()}
          >
            Load more namespaces
          </Button>
        </div>
      ) : null}
    </div>
  );
}
