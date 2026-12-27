import { useQuery } from "@tanstack/react-query";
import { createFileRoute, Outlet } from "@tanstack/react-router";
import { Alert } from "../../components/ui/alert";
import {
  EmptyState,
  ErrorState,
  PageHeader,
} from "../../components/ui/empty-state";
import { LoadingState } from "../../components/ui/spinner";
import { useAuth } from "../../lib/operator-auth";
import { capabilityQuery } from "../../lib/query-keys";

export const Route = createFileRoute("/ai-search")({
  component: AiSearchLayout,
});

function AiSearchLayout() {
  const { client, instanceId } = useAuth();
  const capabilities = useQuery(capabilityQuery(client, instanceId));

  if (capabilities.isLoading) {
    return (
      <div>
        <PageHeader title="AI Search" />
        <LoadingState />
      </div>
    );
  }

  if (capabilities.error) {
    return (
      <div>
        <PageHeader title="AI Search" />
        <ErrorState
          error={capabilities.error}
          onRetry={() => void capabilities.refetch()}
        />
      </div>
    );
  }

  if (!capabilities.data?.configuration.ai_search) {
    return (
      <div className="grid gap-4">
        <PageHeader
          title="AI Search"
          description="Retrieval-backed search and RAG pipelines."
        />
        <Alert tone="warning" title="AI Search is not enabled">
          This instance does not declare AI Search support in{" "}
          <code>capabilities.configuration.ai_search</code>. Configure an AI
          Search provider in the instance configuration and restart{" "}
          <code>ocd</code> to enable this product.
        </Alert>
        <EmptyState
          title="AI Search unavailable"
          description="Enable AI Search in your instance configuration to create namespaces, index documents, and run playground queries."
        />
      </div>
    );
  }

  return <Outlet />;
}
