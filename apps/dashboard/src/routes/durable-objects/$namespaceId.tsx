import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useEffect } from "react";
import { Alert } from "../../components/ui/alert";
import { Badge } from "../../components/ui/badge";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import { CopyButton } from "../../components/ui/copy-button";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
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
import { setDetailBreadcrumb } from "../../lib/navigation-store";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";

export const Route = createFileRoute("/durable-objects/$namespaceId")({
  component: DurableObjectNamespaceDetailPage,
});

function DurableObjectNamespaceDetailPage() {
  const { namespaceId } = Route.useParams();
  const { client, instanceId } = useAuth();
  const enabled = client !== null && instanceId !== null;

  const namespaces = useQuery({
    queryKey: queryKeys.durableObjects(instanceId, "all"),
    queryFn: ({ signal }) =>
      client!.openCompute.durableObjects.list(instanceId!, {
        signal,
        query: { per_page: 100 },
      }),
    enabled,
  });

  const objects = useInfiniteQuery({
    queryKey: queryKeys.durableObjects(instanceId, namespaceId, "objects"),
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) =>
      client!.openCompute.durableObjects.objects(instanceId!, namespaceId, {
        signal,
        query: {
          per_page: 100,
          ...(pageParam ? { cursor: pageParam } : {}),
        },
      }),
    getNextPageParam: (lastPage) => lastPage.next_cursor || undefined,
    enabled,
  });

  const namespace = namespaces.data?.items.find(
    (item) => item.id === namespaceId,
  );
  const title = namespace?.name ?? namespaceId;

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/durable-objects/${namespaceId}`,
      name: title,
    });
    return () => setDetailBreadcrumb(null);
  }, [namespaceId, title]);

  const rows = objects.data?.pages.flatMap((page) => page.items) ?? [];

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
          <Button
            variant="secondary"
            disabled={objects.isFetching}
            onClick={() => void objects.refetch()}
          >
            Refresh
          </Button>
        }
      />

      {namespace ? (
        <Card>
          <CardContent className="pt-5">
            <DefinitionList
              items={[
                {
                  label: "Worker script",
                  value: (
                    <Link
                      to="/workers/$workerId"
                      params={{ workerId: namespace.script_name }}
                      className="text-accent font-mono text-xs hover:underline"
                    >
                      {namespace.script_name}
                    </Link>
                  ),
                },
                {
                  label: "Class",
                  value: (
                    <code className="font-mono text-xs">
                      {namespace.class_name}
                    </code>
                  ),
                },
                {
                  label: "State",
                  value: <Badge tone="neutral">{namespace.state}</Badge>,
                },
                {
                  label: "Availability",
                  value: (
                    <Badge
                      tone={
                        namespace.availability === "healthy"
                          ? "success"
                          : namespace.availability === "degraded"
                            ? "warning"
                            : "danger"
                      }
                    >
                      {namespace.availability}
                    </Badge>
                  ),
                },
                {
                  label: "Schema generation",
                  value: `Spec ${namespace.spec_generation} · Schema v${namespace.schema_version}`,
                },
                {
                  label: "Created",
                  value: formatDateTime(namespace.created_on),
                },
              ]}
            />
          </CardContent>
        </Card>
      ) : null}

      <Alert tone="info">
        Direct SQLite/storage inspection and manual alarm triggers are not
        exposed by the management API. Object state below shows live catalog
        metadata only.
      </Alert>

      <Section
        title="Object instances"
        description={`${rows.length} recorded instance${rows.length === 1 ? "" : "s"}`}
      >
        {objects.isLoading ? (
          <LoadingState />
        ) : objects.error ? (
          <ErrorState
            error={objects.error}
            onRetry={() => void objects.refetch()}
          />
        ) : rows.length === 0 ? (
          <EmptyState
            title="No Durable Object instances"
            description="Instances appear here once a Worker accesses this namespace."
          />
        ) : (
          <Card className="overflow-hidden">
            <Table className="min-w-xl">
              <TableHeader>
                <TableRow>
                  <TableHead>Object ID</TableHead>
                  <TableHead>State</TableHead>
                  <TableHead>Generation</TableHead>
                  <TableHead>Created</TableHead>
                  <TableHead>Modified</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {rows.map((object) => (
                  <TableRow key={object.id}>
                    <TableCell className="font-mono text-xs">
                      {object.id}
                    </TableCell>
                    <TableCell>
                      <Badge tone="neutral">{object.state}</Badge>
                    </TableCell>
                    <TableCell className="font-mono text-xs">
                      {object.generation}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatDateTime(object.created_on)}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatDateTime(object.modified_on)}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </Card>
        )}

        {objects.hasNextPage ? (
          <div className="flex justify-center">
            <Button
              variant="secondary"
              loading={objects.isFetchingNextPage}
              onClick={() => void objects.fetchNextPage()}
            >
              Load more objects
            </Button>
          </div>
        ) : null}
      </Section>
    </div>
  );
}
