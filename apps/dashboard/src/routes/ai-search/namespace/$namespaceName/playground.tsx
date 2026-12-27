import { useQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { useEffect } from "react";
import { AiSearchPlayground } from "../../-playground";
import { ErrorState, PageHeader } from "../../../../components/ui/empty-state";
import { setDetailBreadcrumb } from "../../../../lib/navigation-store";
import { useAuth } from "../../../../lib/operator-auth";
import { queryKeys } from "../../../../lib/query-keys";

export const Route = createFileRoute(
  "/ai-search/namespace/$namespaceName/playground",
)({
  component: AiSearchNamespacePlaygroundPage,
});

function AiSearchNamespacePlaygroundPage() {
  const { namespaceName } = Route.useParams();
  const { client, instanceId } = useAuth();
  const enabled = client !== null && instanceId !== null;

  const instances = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "instances", namespaceName),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.instances.list(
        namespaceName,
        { account_id: instanceId!, per_page: 100 },
        { signal },
      ),
    enabled,
  });

  useEffect(() => {
    setDetailBreadcrumb({
      path: `/ai-search/namespace/${namespaceName}/playground`,
      name: `${namespaceName} playground`,
    });
    return () => setDetailBreadcrumb(null);
  }, [namespaceName]);

  return (
    <div className="grid gap-6">
      <PageHeader
        title={`${namespaceName} Playground`}
        description="Search and chat across up to 10 selected instances in this AI Search namespace."
      />
      {instances.error ? (
        <ErrorState
          error={instances.error}
          onRetry={() => void instances.refetch()}
        />
      ) : (
        <AiSearchPlayground
          key={`${instanceId ?? ""}\0${namespaceName}`}
          namespaceName={namespaceName}
          availableInstances={(instances.data?.result ?? []).map((inst) => ({
            id: inst.id,
            status: inst.status,
          }))}
          instancesLoading={instances.isLoading}
          defaultMaxResults={10}
          defaultScoreThreshold={0.4}
          customMetadataFields={[]}
        />
      )}
    </div>
  );
}
