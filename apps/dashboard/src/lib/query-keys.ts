import { queryOptions, skipToken } from "@tanstack/react-query";
import type { ManagementClient } from "./management-client";

const scopedKey =
  <TProduct extends string>(product: TProduct) =>
  (instanceId: string | null, ...identity: readonly unknown[]) =>
    ["ocd", instanceId, product, ...identity] as const;

/** Instance-prefixed query key authority shared across every dashboard route. */
export const queryKeys = {
  accounts: (instanceId: string | null = null) =>
    ["ocd", instanceId, "accounts"] as const,
  daemonInstances: (instanceId: string | null = null) =>
    ["ocd", instanceId, "daemon-instances"] as const,
  aiSearch: scopedKey("ai-search"),
  d1: scopedKey("d1"),
  durableObjects: scopedKey("durable-objects"),
  explorer: scopedKey("explorer"),
  kv: scopedKey("kv"),
  observability: scopedKey("observability"),
  platform: scopedKey("platform"),
  queues: scopedKey("queues"),
  r2: scopedKey("r2"),
  service: scopedKey("service"),
  vectorize: scopedKey("vectorize"),
  workers: scopedKey("workers"),
  workflows: scopedKey("workflows"),
  product: (
    instanceId: string | null,
    productName: string,
    ...identity: readonly unknown[]
  ) => ["ocd", instanceId, productName, ...identity] as const,
};

export const capabilityQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
) =>
  queryOptions({
    queryKey: queryKeys.platform(instanceId, "capabilities"),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.openCompute.capabilities.getForAccount(instanceId, {
              signal,
            })
        : skipToken,
  });

export const workerDeploymentsQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  workerId: string,
) =>
  queryOptions({
    queryKey: queryKeys.workers(instanceId, workerId, "deployments"),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.workers.scripts.deployments.list(
              workerId,
              { account_id: instanceId },
              { signal },
            )
        : skipToken,
  });

export const kvNamespaceQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  namespaceId: string,
) =>
  queryOptions({
    queryKey: queryKeys.kv(instanceId, namespaceId),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.kv.namespaces.get(
              namespaceId,
              { account_id: instanceId },
              { signal },
            )
        : skipToken,
  });

export const d1DatabaseQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  databaseId: string,
) =>
  queryOptions({
    queryKey: queryKeys.d1(instanceId, databaseId),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.d1.database.get(
              databaseId,
              { account_id: instanceId },
              { signal },
            )
        : skipToken,
  });

export const r2BucketQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  bucketId: string,
) =>
  queryOptions({
    queryKey: queryKeys.r2(instanceId, bucketId),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.r2.buckets.get(
              bucketId,
              { account_id: instanceId },
              { signal },
            )
        : skipToken,
  });

export const queueQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  queueId: string,
) =>
  queryOptions({
    queryKey: queryKeys.queues(instanceId, queueId),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.queues.get(queueId, { account_id: instanceId }, { signal })
        : skipToken,
  });

export const workflowQuery = (
  client: ManagementClient | null,
  instanceId: string | null,
  workflowId: string,
) =>
  queryOptions({
    queryKey: queryKeys.workflows(instanceId, "detail", workflowId),
    queryFn:
      client && instanceId
        ? ({ signal }) =>
            client.workflows.get(
              workflowId,
              { account_id: instanceId },
              { signal },
            )
        : skipToken,
  });
