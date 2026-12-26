import { useMutation, useQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { useState } from "react";
import type { UpgradeCheck } from "@open-compute/sdk";
import { Alert } from "../components/ui/alert";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { Card, CardContent, StatCard } from "../components/ui/card";
import {
  DefinitionList,
  ErrorState,
  PageHeader,
  Section,
} from "../components/ui/empty-state";
import { LoadingState } from "../components/ui/spinner";
import { formatBytes } from "../lib/format";
import { useAuth } from "../lib/operator-auth";
import { queryKeys } from "../lib/query-keys";
import { useMutationFeedback } from "../lib/toast-store";

export const Route = createFileRoute("/platform")({
  component: PlatformPage,
});

function PlatformPage() {
  const { client, instanceId } = useAuth();
  const feedback = useMutationFeedback();
  const [upgradeCheck, setUpgradeCheck] = useState<UpgradeCheck | null>(null);

  const status = useQuery({
    queryKey: queryKeys.platform(instanceId, "status"),
    queryFn: ({ signal }) =>
      Promise.all([
        client!.openCompute.capabilities.getForAccount(instanceId!, { signal }),
        client!.openCompute.system.statusForAccount(instanceId!, { signal }),
        client!.openCompute.scheduler.getForAccount(instanceId!, { signal }),
        client!.openCompute.cache.getForAccount(instanceId!, { signal }),
        client!.openCompute.images.capacityForAccount(instanceId!, { signal }),
      ]),
    enabled: client !== null && instanceId !== null,
  });

  const schedulerMutation = useMutation({
    mutationFn: (action: "pause" | "resume" | "repair") => {
      const scheduler = client!.openCompute.scheduler;
      if (action === "pause") return scheduler.pauseForAccount(instanceId!);
      if (action === "resume") return scheduler.resumeForAccount(instanceId!);
      return scheduler.repairForAccount(instanceId!);
    },
    onSuccess: async (_result, action) => {
      await status.refetch();
      feedback.success(`Scheduler ${action} completed.`);
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update the scheduler."),
  });

  const cacheGcMutation = useMutation({
    mutationFn: () =>
      client!.openCompute.cache.collectGarbageForAccount(instanceId!),
    onSuccess: async () => {
      await status.refetch();
      feedback.success("Cache garbage collection completed.");
    },
    onError: (error) =>
      feedback.failure(error, "Unable to collect cache garbage."),
  });

  const checkMutation = useMutation({
    mutationFn: () => client!.openCompute.upgrade.checkForAccount(instanceId!),
    onSuccess: (result) => {
      setUpgradeCheck(result);
      feedback.success(
        result.update_available
          ? `Update available: ${result.available_version}. Run ocd upgrade on the host.`
          : "No update available.",
      );
    },
    onError: (error) => feedback.failure(error, "Unable to check for updates."),
  });

  const capabilities = status.data?.[0];
  const system = status.data?.[1];
  const scheduler = status.data?.[2];
  const cache = status.data?.[3];
  const images = status.data?.[4];
  const browserMaxSessions = capabilities?.limits["browser.max_sessions"] ?? 0;
  const upgradeCommand = upgradeCheck?.available_version
    ? `ocd upgrade ${upgradeCheck.available_version}`
    : "ocd upgrade";

  return (
    <div className="grid gap-8">
      <PageHeader
        title="Platform"
        description="Installation-scoped open-compute status, capabilities, and maintenance operations."
      />

      {status.isLoading ? (
        <LoadingState rows={4} />
      ) : status.error ? (
        <ErrorState
          error={status.error}
          onRetry={() => void status.refetch()}
        />
      ) : (
        <>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <StatCard
              label="System"
              value={system?.state ?? "Unknown"}
              detail={system?.version ?? "Version unknown"}
            />
            <StatCard
              label="Scheduler"
              value={scheduler?.state ?? "Unknown"}
              detail={`${scheduler?.pending ?? 0} pending`}
            />
            <StatCard
              label="Artifact cache"
              value={cache?.entries ?? 0}
              detail={formatBytes(cache?.bytes)}
            />
            <StatCard
              label="Images"
              value={`${images?.running ?? 0}/${images?.capacity ?? 0}`}
              detail={`${images?.queued ?? 0} queued`}
            />
          </div>

          {system?.state !== "healthy" ? (
            <Alert tone="warning" title="Installation health warning">
              The installation reports {system?.state ?? "an unknown state"}.
              Review component status before deploying resources.
            </Alert>
          ) : null}

          <Section
            title="Runtime status"
            description="Current component, compatibility, and instance capability metadata."
          >
            <Card>
              <CardContent>
                <DefinitionList
                  items={[
                    {
                      label: "Instance ID",
                      value: (
                        <code className="font-mono text-xs">
                          {instanceId ?? "—"}
                        </code>
                      ),
                    },
                    {
                      label: "Release",
                      value:
                        capabilities?.release ?? system?.version ?? "Unknown",
                    },
                    {
                      label: "Cloudflare CLI contract",
                      value: capabilities?.cf_version ?? "Unknown",
                    },
                    {
                      label: "Compatibility maximum",
                      value:
                        capabilities?.compatibility.binary_maximum_date ??
                        "Unknown",
                    },
                    {
                      label: "Dispatchable deployments",
                      value:
                        system?.deployment_runtime?.dispatchable ?? "Unknown",
                    },
                    {
                      label: "Quarantined deployments",
                      value:
                        system?.deployment_runtime?.quarantined ?? "Unknown",
                    },
                    {
                      label: "Operator proxy",
                      value: system?.operator_proxy.mode ?? "Unknown",
                    },
                    {
                      label: "AI Search",
                      value: (
                        <Badge
                          tone={
                            capabilities?.configuration.ai_search
                              ? "success"
                              : "neutral"
                          }
                        >
                          {capabilities?.configuration.ai_search
                            ? "Configured"
                            : "Not configured"}
                        </Badge>
                      ),
                    },
                    {
                      label: "Browser Run",
                      value: (
                        <Badge
                          tone={browserMaxSessions > 0 ? "success" : "neutral"}
                        >
                          {browserMaxSessions > 0
                            ? `Enabled (${browserMaxSessions} max sessions)`
                            : "Disabled"}
                        </Badge>
                      ),
                    },
                  ]}
                />
              </CardContent>
            </Card>
          </Section>
        </>
      )}

      <Section
        title="Maintenance"
        description="Run installation-level operations. These actions do not modify Cloudflare-compatible resources."
      >
        <Card>
          <CardContent className="flex flex-wrap gap-2">
            <Button
              variant="secondary"
              disabled={
                schedulerMutation.isPending || scheduler?.state === "paused"
              }
              onClick={() => schedulerMutation.mutate("pause")}
            >
              Pause scheduler
            </Button>
            <Button
              variant="secondary"
              disabled={
                schedulerMutation.isPending || scheduler?.state !== "paused"
              }
              onClick={() => schedulerMutation.mutate("resume")}
            >
              Resume scheduler
            </Button>
            <Button
              variant="secondary"
              disabled={schedulerMutation.isPending}
              onClick={() => schedulerMutation.mutate("repair")}
            >
              Repair scheduler
            </Button>
            <Button
              variant="secondary"
              disabled={cacheGcMutation.isPending}
              onClick={() => cacheGcMutation.mutate()}
            >
              Collect cache garbage
            </Button>
            <Button
              variant="secondary"
              disabled={checkMutation.isPending}
              onClick={() => checkMutation.mutate()}
            >
              Check for updates
            </Button>
          </CardContent>
        </Card>

        {upgradeCheck ? (
          <Alert tone={upgradeCheck.update_available ? "info" : "success"}>
            {upgradeCheck.update_available
              ? `Version ${upgradeCheck.available_version ?? "unknown"} is available. Run ${upgradeCommand} on the host.`
              : `Version ${upgradeCheck.current_version} is up to date.`}
            {upgradeCheck.blocked_reason
              ? ` ${upgradeCheck.blocked_reason}`
              : ""}
          </Alert>
        ) : null}
      </Section>
    </div>
  );
}
