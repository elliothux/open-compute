import { createFileRoute } from "@tanstack/react-router";
import { useEffect } from "react";
import { AiSearchPlayground } from "../../-playground";
import { PageHeader } from "../../../../components/ui/empty-state";
import { setDetailBreadcrumb } from "../../../../lib/navigation-store";

export const Route = createFileRoute(
  "/ai-search/namespace/$namespaceName/playground",
)({
  component: AiSearchNamespacePlaygroundPage,
});

function AiSearchNamespacePlaygroundPage() {
  const { namespaceName } = Route.useParams();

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
        description="Search and chat across all instances in this AI Search namespace."
      />
      <AiSearchPlayground
        namespaceName={namespaceName}
        defaultMaxResults={10}
        defaultScoreThreshold={0.4}
        customMetadataFields={[]}
      />
    </div>
  );
}
