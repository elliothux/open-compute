import { IconChevronDown, IconChevronRight } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { Button } from "../../components/ui/button";
import { Card, CardContent } from "../../components/ui/card";
import {
  CreateStepper,
  DefinitionList,
  ErrorState,
} from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import {
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  useAuth,
} from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/ai-search/new")({
  validateSearch: (search: Record<string, unknown>): { namespace?: string } =>
    typeof search.namespace === "string" && search.namespace.trim()
      ? { namespace: search.namespace }
      : {},
  component: CreateAiSearchInstancePage,
});

function CreateAiSearchInstancePage() {
  const { namespace: initialNamespace } = Route.useSearch();
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [stepIndex, setStepIndex] = useState(0);
  const [name, setName] = useState("");
  const [selectedNamespace, setSelectedNamespace] = useState(
    initialNamespace ?? "",
  );
  const [source, setSource] = useState<"builtin" | "r2">("builtin");
  const [bucket, setBucket] = useState("");
  const [prefix, setPrefix] = useState("");
  const [retrievalExpanded, setRetrievalExpanded] = useState(false);
  const [maxResults, setMaxResults] = useState("10");
  const [scoreThreshold, setScoreThreshold] = useState("0.4");
  const [chunkSize, setChunkSize] = useState("256");
  const [chunkOverlap, setChunkOverlap] = useState("10");

  const namespaces = useQuery({
    queryKey: queryKeys.aiSearch(instanceId, "namespaces"),
    queryFn: ({ signal }) =>
      client!.aiSearch.namespaces.list({ account_id: instanceId! }, { signal }),
    enabled,
  });

  const buckets = useQuery({
    queryKey: queryKeys.r2(instanceId, "list-for-ai-search"),
    queryFn: ({ signal }) =>
      client!.r2.buckets.list(
        { account_id: instanceId!, per_page: 100 },
        { signal },
      ),
    enabled: enabled && source === "r2",
  });

  const nsList = namespaces.data?.result ?? [];
  const effectiveNamespace = selectedNamespace || nsList[0]?.name || "";

  const steps =
    source === "r2"
      ? ["Name", "R2 bucket", "Settings", "Create"]
      : ["Name", "Settings", "Create"];

  const stepKind =
    source === "r2"
      ? (["name", "r2", "settings", "confirm"] as const)[stepIndex]
      : (["name", "settings", "confirm"] as const)[stepIndex];

  const parsedMaxResults = Number(maxResults);
  const parsedScore = Number(scoreThreshold);
  const parsedChunkSize = Number(chunkSize);
  const parsedChunkOverlap = Number(chunkOverlap);

  const settingsValid =
    Number.isInteger(parsedMaxResults) &&
    parsedMaxResults >= 1 &&
    parsedMaxResults <= 50 &&
    Number.isFinite(parsedScore) &&
    parsedScore >= 0 &&
    parsedScore <= 1 &&
    Number.isInteger(parsedChunkSize) &&
    parsedChunkSize >= 64 &&
    Number.isInteger(parsedChunkOverlap) &&
    parsedChunkOverlap >= 0 &&
    parsedChunkOverlap <= 30;

  const create = useMutation({
    mutationFn: async () => {
      const generation = getInstanceGeneration();
      const targetId = name.trim();
      const targetNamespace = effectiveNamespace;
      await client!.aiSearch.namespaces.instances.create(targetNamespace, {
        account_id: instanceId!,
        id: targetId,
        ...(source === "r2"
          ? {
              type: "r2" as const,
              source: bucket,
              ...(prefix.trim()
                ? { source_params: { prefix: prefix.trim() } }
                : {}),
              sync_interval: 21600 as const,
            }
          : {}),
        chunk_size: parsedChunkSize,
        chunk_overlap: parsedChunkOverlap,
        max_num_results: parsedMaxResults,
        score_threshold: parsedScore,
      });
      return { generation, targetId, targetNamespace };
    },
    onSuccess: async ({ generation, targetId, targetNamespace }) => {
      if (!isCurrentInstanceGeneration(generation)) return;
      await queryClient.invalidateQueries({
        queryKey: queryKeys.aiSearch(instanceId),
      });
      if (!isCurrentInstanceGeneration(generation)) return;
      feedback.success("AI Search instance created.");
      await navigate({
        to: "/ai-search/$namespaceName/$instanceId",
        params: { namespaceName: targetNamespace, instanceId: targetId },
        search: {},
      });
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create AI Search instance."),
  });

  function goBack() {
    setStepIndex((index) => Math.max(0, index - 1));
  }

  function goNext() {
    setStepIndex((index) => Math.min(steps.length - 1, index + 1));
  }

  return (
    <CreateStepper
      title="Create AI Search instance"
      steps={steps}
      current={stepIndex}
      onClose={() =>
        void navigate({
          to: "/ai-search",
          search: effectiveNamespace ? { namespace: effectiveNamespace } : {},
        })
      }
    >
      {namespaces.isLoading ? (
        <LoadingState />
      ) : namespaces.error ? (
        <ErrorState error={namespaces.error} />
      ) : (
        <Card>
          <CardContent className="grid gap-5 pt-6">
            {stepKind === "name" ? (
              <>
                <div className="space-y-1">
                  <h2 className="text-fg text-lg font-semibold">
                    Name your instance
                  </h2>
                  <p className="text-fg-muted text-sm">
                    Choose an instance identifier, namespace, and document
                    source.
                  </p>
                </div>

                <Input
                  label="Instance name"
                  placeholder="docs-search"
                  value={name}
                  onChange={(event) => setName(event.target.value)}
                  autoFocus
                />

                <label className="text-fg grid gap-1.5 text-sm font-medium">
                  <span>Namespace</span>
                  <select
                    aria-label="Namespace"
                    value={effectiveNamespace}
                    onChange={(event) =>
                      setSelectedNamespace(event.target.value)
                    }
                    className="border-line-strong bg-surface text-fg h-9 rounded-lg border px-3 text-sm"
                  >
                    {nsList.map((ns) => (
                      <option key={ns.name} value={ns.name}>
                        {ns.name}
                      </option>
                    ))}
                  </select>
                </label>

                <fieldset className="grid gap-2">
                  <legend className="text-fg text-sm font-medium">
                    Data source
                  </legend>
                  <label className="border-line-strong flex cursor-pointer items-start gap-3 rounded-lg border p-3">
                    <input
                      type="radio"
                      name="ai-search-source"
                      checked={source === "builtin"}
                      onChange={() => setSource("builtin")}
                    />
                    <span className="grid gap-0.5 text-sm">
                      <span className="text-fg font-medium">
                        Built-in storage
                      </span>
                      <span className="text-fg-muted text-xs">
                        Upload files and folders directly through AI Search.
                      </span>
                    </span>
                  </label>
                  <label className="border-line-strong flex cursor-pointer items-start gap-3 rounded-lg border p-3">
                    <input
                      type="radio"
                      name="ai-search-source"
                      checked={source === "r2"}
                      onChange={() => setSource("r2")}
                    />
                    <span className="grid gap-0.5 text-sm">
                      <span className="text-fg font-medium">R2 bucket</span>
                      <span className="text-fg-muted text-xs">
                        Index objects from a same-account R2 bucket without
                        browser credentials.
                      </span>
                    </span>
                  </label>
                </fieldset>

                <div className="flex justify-end gap-2">
                  <Button
                    variant="primary"
                    disabled={!name.trim() || !effectiveNamespace}
                    onClick={goNext}
                  >
                    Next
                  </Button>
                </div>
              </>
            ) : null}

            {stepKind === "r2" ? (
              <>
                <div className="space-y-1">
                  <h2 className="text-fg text-lg font-semibold">
                    Choose an R2 bucket
                  </h2>
                  <p className="text-fg-muted text-sm">
                    Select a bucket on this instance. OCD authenticates bucket
                    access internally.
                  </p>
                </div>

                {buckets.isLoading ? (
                  <LoadingState rows={3} />
                ) : buckets.error ? (
                  <ErrorState error={buckets.error} />
                ) : !(buckets.data?.buckets ?? []).length ? (
                  <p className="text-fg-muted text-sm">
                    No R2 buckets found in this instance.
                  </p>
                ) : (
                  <fieldset className="grid gap-2">
                    <legend className="sr-only">R2 buckets</legend>
                    {(buckets.data?.buckets ?? []).map((item) => {
                      const bucketName = item.name ?? "";
                      return (
                        <label
                          key={bucketName}
                          className="border-line-strong flex cursor-pointer items-center gap-3 rounded-lg border p-3 text-sm"
                        >
                          <input
                            type="radio"
                            name="ai-search-r2-bucket"
                            checked={bucket === bucketName}
                            onChange={() => setBucket(bucketName)}
                          />
                          <span className="text-fg font-mono text-xs font-medium">
                            {bucketName}
                          </span>
                        </label>
                      );
                    })}
                  </fieldset>
                )}

                <Input
                  label="Object key prefix (optional)"
                  placeholder="docs/"
                  value={prefix}
                  onChange={(event) => setPrefix(event.target.value)}
                />

                <div className="flex justify-between gap-2">
                  <Button variant="secondary" onClick={goBack}>
                    Back
                  </Button>
                  <Button variant="primary" disabled={!bucket} onClick={goNext}>
                    Next
                  </Button>
                </div>
              </>
            ) : null}

            {stepKind === "settings" ? (
              <>
                <div className="space-y-1">
                  <h2 className="text-fg text-lg font-semibold">
                    Review settings
                  </h2>
                  <p className="text-fg-muted text-sm">
                    Adjust retrieval limits and chunking parameters before
                    provisioning.
                  </p>
                </div>

                <div className="border-line rounded-lg border">
                  <button
                    type="button"
                    className="text-fg hover:bg-subtle/60 flex w-full cursor-pointer items-center justify-between px-4 py-3 text-left text-sm font-medium"
                    onClick={() => setRetrievalExpanded((open) => !open)}
                  >
                    <span>
                      Retrieval · {maxResults || "0"} results · score{" "}
                      {scoreThreshold || "0"}
                    </span>
                    {retrievalExpanded ? (
                      <IconChevronDown size={16} />
                    ) : (
                      <IconChevronRight size={16} />
                    )}
                  </button>
                  {retrievalExpanded ? (
                    <div className="border-line grid gap-3 border-t p-4 sm:grid-cols-2">
                      <Input
                        label="Maximum results"
                        type="number"
                        min={1}
                        max={50}
                        value={maxResults}
                        onChange={(event) => setMaxResults(event.target.value)}
                      />
                      <Input
                        label="Score threshold"
                        type="number"
                        min={0}
                        max={1}
                        step={0.05}
                        value={scoreThreshold}
                        onChange={(event) =>
                          setScoreThreshold(event.target.value)
                        }
                      />
                      <Input
                        label="Chunk size (tokens)"
                        type="number"
                        min={64}
                        value={chunkSize}
                        onChange={(event) => setChunkSize(event.target.value)}
                      />
                      <Input
                        label="Chunk overlap (%)"
                        type="number"
                        min={0}
                        max={30}
                        value={chunkOverlap}
                        onChange={(event) =>
                          setChunkOverlap(event.target.value)
                        }
                      />
                    </div>
                  ) : null}
                </div>

                <div className="flex justify-between gap-2">
                  <Button variant="secondary" onClick={goBack}>
                    Back
                  </Button>
                  <Button
                    variant="primary"
                    disabled={!settingsValid}
                    onClick={goNext}
                  >
                    Next
                  </Button>
                </div>
              </>
            ) : null}

            {stepKind === "confirm" ? (
              <>
                <div className="space-y-1">
                  <h2 className="text-fg text-lg font-semibold">
                    Create instance
                  </h2>
                  <p className="text-fg-muted text-sm">
                    Confirm configuration and provision this AI Search instance.
                  </p>
                </div>

                <DefinitionList
                  items={[
                    { label: "Instance name", value: name.trim() },
                    { label: "Namespace", value: effectiveNamespace },
                    {
                      label: "Source",
                      value:
                        source === "r2" ? `R2 · ${bucket}` : "Built-in storage",
                    },
                    ...(source === "r2" && prefix.trim()
                      ? [{ label: "Prefix", value: prefix.trim() }]
                      : []),
                    {
                      label: "Maximum results",
                      value: String(parsedMaxResults),
                    },
                    { label: "Score threshold", value: String(parsedScore) },
                  ]}
                />

                <div className="flex justify-between gap-2">
                  <Button
                    variant="secondary"
                    disabled={create.isPending}
                    onClick={goBack}
                  >
                    Back
                  </Button>
                  <Button
                    variant="primary"
                    loading={create.isPending}
                    onClick={() => create.mutate()}
                  >
                    Create
                  </Button>
                </div>
              </>
            ) : null}
          </CardContent>
        </Card>
      )}
    </CreateStepper>
  );
}
