import { IconEdit, IconPlus, IconTrash } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState, type FormEvent } from "react";
import type { OpenComputeJsonValue } from "@open-compute/sdk";
import { useAuth } from "../../lib/operator-auth";
import { capabilityQuery, queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import {
  invalidateWorkerBindingQueries,
  isBindingKind,
  resourceBindingLabels,
  saveWorkerResourceBinding,
  type BindingKind,
  type ResourceBindingChange,
} from "../../lib/worker-bindings";
import { ProductIcon, type ProductName } from "../product-icon";
import { Alert } from "../ui/alert";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { cn } from "../ui/cn";
import { CodeViewer } from "../ui/code-viewer";
import { ConfirmDialog } from "../ui/confirm-dialog";
import { Dialog } from "../ui/dialog";
import { Input, Textarea } from "../ui/input";
import { Select } from "../ui/select";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../ui/table";

export interface WorkerBindingRecord {
  name?: string;
  type: string;
  namespace_id?: string;
  bucket_name?: string;
  database_id?: string;
  class_name?: string;
  queue_name?: string;
  service?: string;
  entrypoint?: string | null;
  props?: { readonly [key: string]: OpenComputeJsonValue };
  index_name?: string;
  instance_name?: string;
  namespace?: string;
}

interface BindingMeta {
  kind: BindingKind;
  product: ProductName;
  description: string;
  detail: string;
  docs: string;
  maxNameLength: number;
  keepsDataOnDelete: boolean;
  example: (name: string) => string;
}

const bindingCatalog: readonly BindingMeta[] = [
  {
    kind: "kv_namespace",
    product: "KV",
    description: "Store and retrieve key-value data from your Worker.",
    detail: "Workers KV is a key-value store for read-heavy workloads.",
    docs: "https://developers.cloudflare.com/kv/api/workers-kv/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `await env.${name}.put('KEY', 'VALUE');\nconst value = await env.${name}.get('KEY');`,
  },
  {
    kind: "browser",
    product: "Browser Run",
    description: "Render pages and automate a browser from your Worker.",
    detail:
      "Quick Actions require a compatibility date of 2026-03-24 or later. Use Puppeteer or Playwright for browser sessions.",
    docs: "https://developers.cloudflare.com/browser-run/",
    maxNameLength: 64,
    keepsDataOnDelete: false,
    example: (name) =>
      `return env.${name}.quickAction("content", {\n  html: "<h1>Hello from Browser Run</h1>",\n});`,
  },
  {
    kind: "d1",
    product: "D1",
    description: "Store relational data in a serverless SQL database.",
    detail: "Query D1 from your Worker using prepared statements.",
    docs: "https://developers.cloudflare.com/d1/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const result = await env.${name}.prepare(\n  'SELECT * FROM records LIMIT 100',\n).all();`,
  },
  {
    kind: "durable_object_namespace",
    product: "Durable Objects",
    description: "Coordinate requests with strongly consistent state.",
    detail: "Bind a Durable Object class exported by this Worker.",
    docs: "https://developers.cloudflare.com/durable-objects/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const id = env.${name}.idFromName(new URL(request.url).pathname);\nconst stub = env.${name}.get(id);`,
  },
  {
    kind: "images",
    product: "Images",
    description: "Transform and encode images from your Worker.",
    detail:
      "Use the Images binding for supported raster transforms without a separate resource selector.",
    docs: "https://developers.cloudflare.com/images/transform-images/bindings/",
    maxNameLength: 255,
    keepsDataOnDelete: false,
    example: (name) =>
      `const response = await env.${name}.input(request.body)\n  .transform({ width: 400 })\n  .output({ format: 'image/avif' });\nreturn response.response();`,
  },
  {
    kind: "ai",
    product: "AI Search",
    description: "Convert supported documents to Markdown from your Worker.",
    detail:
      "This installation supports the Workers AI binding for Markdown Conversion only; general model inference is unavailable.",
    docs: "https://developers.cloudflare.com/workers-ai/features/markdown-conversion/usage/binding/",
    maxNameLength: 64,
    keepsDataOnDelete: false,
    example: (name) =>
      `const formats = await env.${name}.toMarkdown().supported();\nreturn Response.json(formats);`,
  },
  {
    kind: "ai_search",
    product: "AI Search",
    description: "Connect directly to one AI Search instance.",
    detail: "Search and chat with indexed content from your Worker.",
    docs: "https://developers.cloudflare.com/ai-search/api/search/workers-binding/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const results = await env.${name}.search({ query: "How does caching work?" });\nreturn Response.json(results);`,
  },
  {
    kind: "ai_search_namespace",
    product: "AI Search",
    description: "Access instances in an AI Search namespace.",
    detail: "Choose an instance at runtime, then search its indexed content.",
    docs: "https://developers.cloudflare.com/ai-search/api/search/workers-binding/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const instance = env.${name}.get("my-instance");\nconst results = await instance.search({ query: "How does caching work?" });\nreturn Response.json(results);`,
  },
  {
    kind: "queue",
    product: "Queues",
    description: "Send messages reliably from your Worker.",
    detail: "Put work on a Queue for asynchronous processing.",
    docs: "https://developers.cloudflare.com/queues/configuration/javascript-apis/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `await env.${name}.send({ url: request.url, method: request.method });`,
  },
  {
    kind: "service",
    product: "Service Bindings",
    description: "Call another Worker in this account without a public URL.",
    detail: "Select the Worker service that this binding will call.",
    docs: "https://developers.cloudflare.com/workers/runtime-apis/bindings/service-bindings/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) => `return env.${name}.fetch(request);`,
  },
  {
    kind: "r2_bucket",
    product: "R2",
    description: "Access objects in an R2 bucket from your Worker.",
    detail: "Read and write objects using the R2 Workers API.",
    docs: "https://developers.cloudflare.com/r2/api/workers/workers-api-reference/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const object = await env.${name}.get('key');\nawait env.${name}.put('key', request.body);`,
  },
  {
    kind: "version_metadata",
    product: "Workers",
    description: "Expose metadata about the Worker, such as versionId.",
    detail:
      "Read the current immutable Version ID, tag, and timestamp from your Worker.",
    docs: "https://developers.cloudflare.com/workers/runtime-apis/bindings/version-metadata/",
    maxNameLength: 64,
    keepsDataOnDelete: false,
    example: (name) =>
      `const { id, tag, timestamp } = env.${name};\nreturn Response.json({ id, tag, timestamp });`,
  },
  {
    kind: "worker_loader",
    product: "Dynamic Workers",
    description: "Create and run Workers dynamically from your Worker.",
    detail: "Use a Worker Loader binding to load code at runtime.",
    docs: "https://developers.cloudflare.com/dynamic-workers/api-reference/",
    maxNameLength: 64,
    keepsDataOnDelete: false,
    example: (name) =>
      `const worker = env.${name}.load({ compatibilityDate: '2026-09-01', mainModule: 'index.js', modules: { 'index.js': 'export default { fetch() { return new Response("OK") } }' } });\nreturn worker.getEntrypoint().fetch(request);`,
  },
  {
    kind: "vectorize",
    product: "Vectorize",
    description: "Store and query vector embeddings.",
    detail: "Query a Vectorize index connected to your Worker.",
    docs: "https://developers.cloudflare.com/vectorize/reference/client-api/",
    maxNameLength: 255,
    keepsDataOnDelete: true,
    example: (name) =>
      `const matches = await env.${name}.query([32.4, 6.55, 11.2, 10.3, 87.9]);\nreturn Response.json(matches);`,
  },
];

const metaByKind = Object.fromEntries(
  bindingCatalog.map((item) => [item.kind, item]),
) as Record<BindingKind, BindingMeta>;

const SIMPLE_KINDS = new Set<BindingKind>([
  "images",
  "browser",
  "ai",
  "version_metadata",
  "worker_loader",
]);

interface EditorDraft {
  kind: BindingKind;
  originalName: string | null;
  originalResourceId: string | null;
  name: string;
  resourceId: string;
  entrypoint: string;
  originalEntrypoint: string;
  propsText: string;
  originalPropsText: string | undefined;
}

interface ResourceChoice {
  id: string;
  name: string;
  namespaceId?: string;
}

function parseServiceProps(
  text: string,
): { readonly [key: string]: OpenComputeJsonValue } | null | undefined {
  if (!text.trim()) return undefined;
  try {
    const parsed: unknown = JSON.parse(text);
    if (
      parsed &&
      typeof parsed === "object" &&
      !Array.isArray(parsed) &&
      new TextEncoder().encode(JSON.stringify(parsed)).length <= 64 * 1024
    ) {
      return parsed as { readonly [key: string]: OpenComputeJsonValue };
    }
  } catch {
    // Keep invalid JSON visible until fixed.
  }
  return null;
}

export function WorkerBindingEditor({
  workerId,
  bindings,
  secretNames,
}: {
  workerId: string;
  bindings: readonly WorkerBindingRecord[];
  secretNames: readonly string[];
}) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const capabilities = useQuery(capabilityQuery(client, instanceId));
  const browserAvailable =
    (capabilities.data?.limits["browser.max_sessions"] ?? 0) > 0;

  const [galleryOpen, setGalleryOpen] = useState(false);
  const [gallerySelected, setGallerySelected] =
    useState<BindingKind>("kv_namespace");
  const [draft, setDraft] = useState<EditorDraft | null>(null);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<{
    name: string;
    type: BindingKind;
  } | null>(null);

  const allNames = [
    ...new Set(
      [...bindings.map((item) => item.name), ...secretNames].filter(
        (name): name is string => Boolean(name),
      ),
    ),
  ];

  const kvNamespaces = useQuery({
    queryKey: queryKeys.kv(instanceId, "binding-namespaces"),
    queryFn: async ({ signal }): Promise<ResourceChoice[]> => {
      const result: ResourceChoice[] = [];
      for await (const ns of client!.kv.namespaces.list(
        { account_id: instanceId!, per_page: 1000, order: "title" },
        { signal },
      )) {
        result.push({ id: ns.id, name: ns.title });
      }
      return result;
    },
    enabled: Boolean(client && instanceId),
  });

  const activeKind = draft?.kind ?? null;
  const activeResources = useQuery({
    queryKey: queryKeys.product(
      instanceId,
      activeKind ?? "none",
      "binding-resources",
      workerId,
    ),
    queryFn: async ({
      signal,
    }): Promise<{ rows: ResourceChoice[]; ambiguous: boolean }> => {
      if (!activeKind || !client || !instanceId) {
        return { rows: [], ambiguous: false };
      }
      if (activeKind === "kv_namespace") {
        const rows: ResourceChoice[] = [];
        for await (const ns of client.kv.namespaces.list(
          { account_id: instanceId, per_page: 1000, order: "title" },
          { signal },
        )) {
          rows.push({ id: ns.id, name: ns.title });
        }
        return { rows, ambiguous: false };
      }
      if (activeKind === "r2_bucket") {
        const names: string[] = [];
        let startAfter: string | undefined;
        while (true) {
          const page = await client.r2.buckets.list(
            {
              account_id: instanceId,
              per_page: 1000,
              ...(startAfter ? { start_after: startAfter } : {}),
            },
            { signal },
          );
          const items = page.buckets ?? [];
          names.push(
            ...items
              .map((b) => b.name)
              .filter((name): name is string => Boolean(name)),
          );
          if (items.length < 1000) break;
          const last = items.at(-1)?.name;
          if (!last || last === startAfter) break;
          startAfter = last;
        }
        return {
          rows: names.map((name) => ({ id: name, name })),
          ambiguous: false,
        };
      }
      if (activeKind === "d1") {
        const res = await client.d1.database.list(
          { account_id: instanceId },
          { signal },
        );
        return {
          rows: (res.result ?? []).flatMap((item) =>
            item.uuid && item.name ? [{ id: item.uuid, name: item.name }] : [],
          ),
          ambiguous: false,
        };
      }
      if (activeKind === "durable_object_namespace") {
        const rows: ResourceChoice[] = [];
        let cursor: string | undefined;
        do {
          const res = await client.openCompute.durableObjects.list(instanceId, {
            signal,
            query: { per_page: 100, ...(cursor ? { cursor } : {}) },
          });
          rows.push(
            ...res.items.flatMap((item) =>
              item.script_name === workerId && item.state === "ready"
                ? [
                    {
                      id: item.class_name,
                      name: item.class_name,
                      namespaceId: item.id,
                    },
                  ]
                : [],
            ),
          );
          cursor = res.next_cursor;
        } while (cursor);
        return { rows, ambiguous: false };
      }
      if (activeKind === "queue") {
        const res = await client.queues.list(
          { account_id: instanceId },
          { signal },
        );
        return {
          rows: (res.result ?? []).flatMap((item) =>
            item.queue_name
              ? [{ id: item.queue_name, name: item.queue_name }]
              : [],
          ),
          ambiguous: false,
        };
      }
      if (activeKind === "vectorize") {
        const res = await client.vectorize.indexes.list(
          { account_id: instanceId },
          { signal },
        );
        return {
          rows: (res.result ?? []).flatMap((item) =>
            item.name ? [{ id: item.name, name: item.name }] : [],
          ),
          ambiguous: false,
        };
      }
      if (activeKind === "service") {
        const res = await client.workers.scripts.list(
          { account_id: instanceId },
          { signal },
        );
        return {
          rows: (res.result ?? []).flatMap((item) =>
            item.id ? [{ id: item.id, name: item.id }] : [],
          ),
          ambiguous: false,
        };
      }
      if (activeKind === "ai_search" || activeKind === "ai_search_namespace") {
        const namespaces = await client.aiSearch.namespaces.list(
          { account_id: instanceId, per_page: 100 },
          { signal },
        );
        if (activeKind === "ai_search_namespace") {
          return {
            rows: (namespaces.result ?? []).flatMap((item) =>
              item.name ? [{ id: item.name, name: item.name }] : [],
            ),
            ambiguous: false,
          };
        }
        const pages = await Promise.all(
          (namespaces.result ?? []).flatMap((item) =>
            item.name
              ? [
                  client.aiSearch.namespaces.instances.list(
                    item.name,
                    { account_id: instanceId, per_page: 100 },
                    { signal },
                  ),
                ]
              : [],
          ),
        );
        const counts = new Map<string, number>();
        for (const page of pages) {
          for (const item of page.result ?? []) {
            if (item.id) counts.set(item.id, (counts.get(item.id) ?? 0) + 1);
          }
        }
        return {
          rows: [...counts]
            .filter(([, count]) => count === 1)
            .map(([id]) => ({ id, name: id })),
          ambiguous: [...counts.values()].some((count) => count > 1),
        };
      }
      return { rows: [], ambiguous: false };
    },
    enabled: Boolean(
      client && instanceId && activeKind && !SIMPLE_KINDS.has(activeKind),
    ),
  });

  const save = useMutation({
    mutationFn: async (change: ResourceBindingChange) => {
      if (!client || !instanceId) {
        throw new Error("Dashboard session is unavailable.");
      }
      await saveWorkerResourceBinding(
        client,
        instanceId,
        workerId,
        allNames,
        change,
      );
    },
    onSuccess: async () => {
      setDraft(null);
      setDeleteTarget(null);
      await invalidateWorkerBindingQueries(queryClient, instanceId!, workerId);
      feedback.success("Binding deployed.");
    },
    onError: (error) => feedback.failure(error, "Unable to deploy binding."),
  });

  const bindingRows = bindings.filter(
    (item) => !["plain_text", "json", "secret_text"].includes(item.type),
  );
  const availableChoices = bindingCatalog.filter(
    (item) => item.kind !== "browser" || browserAvailable,
  );
  const selectedChoice =
    availableChoices.find((item) => item.kind === gallerySelected) ??
    bindingCatalog[0]!;

  function openNewDraft(kind: BindingKind) {
    setGalleryOpen(false);
    setAdvancedOpen(false);
    save.reset();
    setDraft({
      kind,
      originalName: null,
      originalResourceId: null,
      name: "",
      resourceId: "",
      entrypoint: "",
      originalEntrypoint: "",
      propsText: "",
      originalPropsText: undefined,
    });
  }

  function openEditDraft(binding: WorkerBindingRecord, kind: BindingKind) {
    save.reset();
    setAdvancedOpen(Boolean(binding.entrypoint || binding.props));
    const resourceId =
      kind === "kv_namespace"
        ? (binding.namespace_id ?? "")
        : kind === "r2_bucket"
          ? (binding.bucket_name ?? "")
          : kind === "d1"
            ? (binding.database_id ?? "")
            : kind === "durable_object_namespace"
              ? (binding.class_name ?? "")
              : kind === "queue"
                ? (binding.queue_name ?? "")
                : kind === "service"
                  ? (binding.service ?? "")
                  : kind === "vectorize"
                    ? (binding.index_name ?? "")
                    : kind === "ai_search"
                      ? (binding.instance_name ?? "")
                      : kind === "ai_search_namespace"
                        ? (binding.namespace ?? "")
                        : "";
    setDraft({
      kind,
      originalName: binding.name ?? null,
      originalResourceId: resourceId || null,
      name: binding.name ?? "",
      resourceId,
      entrypoint: binding.entrypoint ?? "",
      originalEntrypoint: binding.entrypoint ?? "",
      propsText: binding.props ? JSON.stringify(binding.props, null, 2) : "",
      originalPropsText: binding.props
        ? JSON.stringify(binding.props)
        : undefined,
    });
  }

  const draftMeta = draft ? metaByKind[draft.kind] : null;
  const draftName = draft?.name.trim() ?? "";
  const draftIsSimple = draft !== null && SIMPLE_KINDS.has(draft.kind);
  const draftRows = activeResources.data?.rows ?? [];
  const draftDuplicate =
    draft !== null &&
    allNames.some((name) => name === draftName && name !== draft.originalName);
  const draftNameValid =
    draftMeta !== null &&
    new RegExp(
      `^[A-Za-z_$][A-Za-z0-9_$]{0,${draftMeta.maxNameLength - 1}}$`,
    ).test(draftName) &&
    ((draft?.kind !== "ai" && draft?.kind !== "worker_loader") ||
      (!draftName.startsWith("OPEN_COMPUTE_") && !draftName.startsWith("__")));
  const parsedProps =
    draft?.kind === "service" ? parseServiceProps(draft.propsText) : undefined;
  const trimmedEntrypoint = draft?.entrypoint.trim() ?? "";
  const entrypointValid =
    !trimmedEntrypoint ||
    (trimmedEntrypoint.length <= 128 &&
      /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(trimmedEntrypoint));

  const draftChanged =
    draft !== null &&
    (draft.originalName === null ||
      draftName !== draft.originalName ||
      (!draftIsSimple && draft.resourceId !== draft.originalResourceId) ||
      (draft.kind === "service" &&
        (trimmedEntrypoint !== draft.originalEntrypoint ||
          JSON.stringify(parsedProps) !== draft.originalPropsText)));

  const draftValid = Boolean(
    draft &&
    draftName &&
    draftNameValid &&
    !draftDuplicate &&
    draftChanged &&
    (draftIsSimple || draftRows.some((item) => item.id === draft.resourceId)) &&
    (draft.kind !== "service" || (parsedProps !== null && entrypointValid)),
  );

  function handleDraftSubmit(event: FormEvent) {
    event.preventDefault();
    if (!draft || !draftValid) return;

    let change: ResourceBindingChange;
    if (draft.kind === "kv_namespace") {
      change = {
        type: "kv_namespace",
        originalName: draft.originalName,
        name: draftName,
        namespaceId: draft.resourceId,
      };
    } else if (draft.kind === "r2_bucket") {
      change = {
        type: "r2_bucket",
        originalName: draft.originalName,
        name: draftName,
        bucketName: draft.resourceId,
      };
    } else if (draft.kind === "d1") {
      change = {
        type: "d1",
        originalName: draft.originalName,
        name: draftName,
        databaseId: draft.resourceId,
      };
    } else if (draft.kind === "durable_object_namespace") {
      const namespaceId =
        draftRows.find((item) => item.id === draft.resourceId)?.namespaceId ??
        "";
      if (!namespaceId) return;
      change = {
        type: "durable_object_namespace",
        originalName: draft.originalName,
        name: draftName,
        className: draft.resourceId,
        namespaceId,
      };
    } else if (draft.kind === "queue") {
      change = {
        type: "queue",
        originalName: draft.originalName,
        name: draftName,
        queueName: draft.resourceId,
      };
    } else if (draft.kind === "service") {
      change = {
        type: "service",
        originalName: draft.originalName,
        name: draftName,
        service: draft.resourceId,
        ...(trimmedEntrypoint ? { entrypoint: trimmedEntrypoint } : {}),
        ...(parsedProps ? { props: parsedProps } : {}),
      };
    } else if (draft.kind === "vectorize") {
      change = {
        type: "vectorize",
        originalName: draft.originalName,
        name: draftName,
        indexName: draft.resourceId,
      };
    } else if (
      draft.kind === "ai_search" ||
      draft.kind === "ai_search_namespace"
    ) {
      change = {
        type: draft.kind,
        originalName: draft.originalName,
        name: draftName,
        resourceId: draft.resourceId,
      };
    } else {
      change = {
        type: draft.kind,
        originalName: draft.originalName,
        name: draftName,
      };
    }
    save.mutate(change);
  }

  return (
    <div className="grid gap-3">
      <div className="flex justify-end">
        <Button variant="secondary" onClick={() => setGalleryOpen(true)}>
          <IconPlus size={15} /> Add binding
        </Button>
      </div>

      <Card className="overflow-hidden">
        {bindingRows.length > 0 ? (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Type</TableHead>
                <TableHead>Name</TableHead>
                <TableHead>Value</TableHead>
                <TableHead className="w-24 text-right">Actions</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {bindingRows.map((binding) => {
                const kind = isBindingKind(binding.type) ? binding.type : null;
                return (
                  <TableRow key={`${binding.type}-${binding.name}`}>
                    <TableCell>
                      {kind ? resourceBindingLabels[kind] : binding.type}
                    </TableCell>
                    <TableCell>
                      <code className="font-mono text-xs">{binding.name}</code>
                    </TableCell>
                    <TableCell>
                      {binding.type === "kv_namespace" &&
                      binding.namespace_id ? (
                        <Link
                          className="text-link hover:underline"
                          to="/kv/$namespaceId"
                          params={{ namespaceId: binding.namespace_id }}
                        >
                          {kvNamespaces.data?.find(
                            (item) => item.id === binding.namespace_id,
                          )?.name ?? binding.namespace_id}
                        </Link>
                      ) : binding.type === "r2_bucket" &&
                        binding.bucket_name ? (
                        <Link
                          className="text-link hover:underline"
                          to="/r2/$bucketId"
                          params={{ bucketId: binding.bucket_name }}
                          search={{ prefix: "" }}
                        >
                          {binding.bucket_name}
                        </Link>
                      ) : binding.type === "d1" && binding.database_id ? (
                        <Link
                          className="text-link hover:underline"
                          to="/d1/$databaseId"
                          params={{ databaseId: binding.database_id }}
                        >
                          {binding.database_id}
                        </Link>
                      ) : binding.type === "durable_object_namespace" ? (
                        <span>{binding.class_name ?? "—"}</span>
                      ) : binding.type === "queue" && binding.queue_name ? (
                        <span>{binding.queue_name}</span>
                      ) : binding.type === "service" && binding.service ? (
                        <Link
                          className="text-link hover:underline"
                          to="/workers/$workerId"
                          params={{ workerId: binding.service }}
                        >
                          {binding.service}
                        </Link>
                      ) : binding.type === "vectorize" && binding.index_name ? (
                        <Link
                          className="text-link hover:underline"
                          to="/vectorize/$indexName"
                          params={{ indexName: binding.index_name }}
                          search={{ tab: "overview" }}
                        >
                          {binding.index_name}
                        </Link>
                      ) : binding.type === "ai_search" ? (
                        <span>{binding.instance_name ?? "—"}</span>
                      ) : binding.type === "ai_search_namespace" ? (
                        <span>{binding.namespace ?? "—"}</span>
                      ) : binding.type === "browser" ? (
                        <span className="text-fg-muted">Browser Run</span>
                      ) : (
                        <span className="text-fg-muted">Built-in</span>
                      )}
                    </TableCell>
                    <TableCell className="text-right">
                      {kind ? (
                        <div className="flex justify-end gap-1">
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Edit ${binding.name}`}
                            disabled={
                              binding.type === "browser" && !browserAvailable
                            }
                            onClick={() => openEditDraft(binding, kind)}
                          >
                            <IconEdit size={15} />
                          </Button>
                          <Button
                            variant="ghost"
                            size="icon"
                            aria-label={`Delete ${binding.name}`}
                            onClick={() => {
                              save.reset();
                              if (binding.name) {
                                setDeleteTarget({
                                  name: binding.name,
                                  type: kind,
                                });
                              }
                            }}
                          >
                            <IconTrash size={15} />
                          </Button>
                        </div>
                      ) : null}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        ) : (
          <p className="text-fg-muted px-4 py-5 text-sm">
            No connected bindings.
          </p>
        )}
      </Card>

      <Dialog
        open={galleryOpen}
        onOpenChange={setGalleryOpen}
        size="xl"
        title="Add binding"
        description="Connect an external resource or runtime capability to this Worker."
        bodyClassName="p-0"
        footer={
          <div className="flex w-full items-center justify-between">
            <Button variant="secondary" onClick={() => setGalleryOpen(false)}>
              Cancel
            </Button>
            <Button
              variant="primary"
              onClick={() => openNewDraft(selectedChoice.kind)}
            >
              Add binding
            </Button>
          </div>
        }
      >
        <div className="grid min-h-80 sm:grid-cols-4">
          <div
            role="listbox"
            aria-label="Supported bindings"
            className="border-line flex gap-1 overflow-auto border-b p-3 sm:flex-col sm:border-r sm:border-b-0"
          >
            {availableChoices.map((item) => (
              <button
                key={item.kind}
                type="button"
                role="option"
                aria-selected={item.kind === selectedChoice.kind}
                onClick={() => setGallerySelected(item.kind)}
                className={cn(
                  "hover:bg-subtle flex shrink-0 cursor-pointer items-center gap-2 rounded-lg px-3 py-2 text-left text-sm transition-colors sm:w-full",
                  item.kind === selectedChoice.kind &&
                    "bg-accent-soft text-accent-text font-medium",
                )}
              >
                <ProductIcon product={item.product} size={15} />
                <span className="truncate">
                  {resourceBindingLabels[item.kind]}
                </span>
              </button>
            ))}
          </div>
          <article className="grid content-start gap-4 p-5 sm:col-span-3">
            <div className="flex items-start justify-between gap-3">
              <div>
                <h3 className="text-fg text-lg font-semibold">
                  {resourceBindingLabels[selectedChoice.kind]}
                </h3>
                <p className="text-fg-muted mt-1 text-sm">
                  {selectedChoice.description}
                </p>
              </div>
              <a
                href={selectedChoice.docs}
                target="_blank"
                rel="noreferrer"
                className="text-link shrink-0 text-sm font-medium hover:underline"
              >
                Documentation ↗
              </a>
            </div>
            <p className="text-fg-secondary text-sm">{selectedChoice.detail}</p>
            <CodeViewer
              language="javascript"
              code={`export default {\n  async fetch(request, env) {\n    ${selectedChoice.example("MY_BINDING").replaceAll("\n", "\n    ")}\n  },\n};`}
            />
          </article>
        </div>
      </Dialog>

      <Dialog
        open={draft !== null}
        onOpenChange={(open) => {
          if (!open && !save.isPending) setDraft(null);
        }}
        size="xl"
        title={
          draft
            ? `${draft.originalName ? "Edit" : "Add"} ${resourceBindingLabels[draft.kind]} binding`
            : "Binding"
        }
        description={draftMeta?.description}
      >
        {draft && draftMeta ? (
          <form className="grid gap-5" onSubmit={handleDraftSubmit}>
            <div className="grid gap-5 md:grid-cols-2">
              <div className="grid content-start gap-4">
                <Input
                  label={
                    draft.kind === "browser" ? "Variable name" : "Binding name"
                  }
                  description="The env property used to access this binding."
                  placeholder="MY_BINDING"
                  value={draft.name}
                  onChange={(event) =>
                    setDraft({ ...draft, name: event.target.value })
                  }
                  error={
                    draftDuplicate
                      ? "A binding with this name already exists."
                      : draftName && !draftNameValid
                        ? `Use a valid JavaScript identifier (up to ${draftMeta.maxNameLength} characters).`
                        : undefined
                  }
                  required
                />

                {!draftIsSimple ? (
                  <Select
                    label={resourceBindingLabels[draft.kind]}
                    placeholder={
                      activeResources.isPending
                        ? "Loading resources…"
                        : `Select ${resourceBindingLabels[draft.kind]}`
                    }
                    value={draft.resourceId}
                    options={draftRows.map((item) => ({
                      label: item.name,
                      value: item.id,
                    }))}
                    disabled={
                      activeResources.isPending ||
                      Boolean(activeResources.error)
                    }
                    onValueChange={(value) =>
                      setDraft({ ...draft, resourceId: value })
                    }
                  />
                ) : null}

                {draft.kind === "service" ? (
                  <div className="border-line grid gap-3 border-t pt-3">
                    <Button
                      variant="ghost"
                      size="sm"
                      className="w-fit"
                      aria-expanded={advancedOpen}
                      onClick={() => setAdvancedOpen((open) => !open)}
                    >
                      Advanced options
                    </Button>
                    {advancedOpen ? (
                      <>
                        <Input
                          label="Named entrypoint"
                          placeholder="Default entrypoint"
                          value={draft.entrypoint}
                          onChange={(event) =>
                            setDraft({
                              ...draft,
                              entrypoint: event.target.value,
                            })
                          }
                          error={
                            !entrypointValid
                              ? "Use a valid JavaScript identifier (up to 128 characters)."
                              : undefined
                          }
                        />
                        <Textarea
                          label="Props (JSON object)"
                          placeholder='{"tenant":"example"}'
                          value={draft.propsText}
                          onChange={(event) =>
                            setDraft({
                              ...draft,
                              propsText: event.target.value,
                            })
                          }
                          className="font-mono text-xs"
                          error={
                            parsedProps === null
                              ? "Enter a JSON object no larger than 64 KiB."
                              : undefined
                          }
                        />
                      </>
                    ) : null}
                  </div>
                ) : null}

                {activeResources.data?.ambiguous ? (
                  <Alert tone="warning">
                    Instance names repeated across namespaces are unavailable
                    for direct binding.
                  </Alert>
                ) : null}

                {!draftIsSimple &&
                draftRows.length === 0 &&
                !activeResources.isPending &&
                !activeResources.error ? (
                  <p className="text-fg-muted text-xs">
                    {draft.kind === "durable_object_namespace"
                      ? "No ready Durable Object classes exported by this Worker."
                      : `No ${resourceBindingLabels[draft.kind]} resources found.`}
                  </p>
                ) : null}

                {activeResources.error ? (
                  <Alert tone="danger">
                    Unable to load {resourceBindingLabels[draft.kind]}{" "}
                    resources.
                  </Alert>
                ) : null}

                {draft.kind === "ai" ? (
                  <Alert tone="info">
                    This installation supports Markdown Conversion only; general
                    model inference is unavailable.
                  </Alert>
                ) : null}

                {save.error ? (
                  <Alert tone="danger">{save.error.message}</Alert>
                ) : null}
              </div>

              <div className="grid content-start gap-2">
                <span className="text-fg-muted text-xs font-medium">
                  Worker usage preview
                </span>
                <CodeViewer
                  language="javascript"
                  code={`export default {\n  async fetch(request, env) {\n    ${draftMeta.example(draftName || "MY_BINDING").replaceAll("\n", "\n    ")}\n  },\n};`}
                />
              </div>
            </div>

            <div className="border-line flex items-center justify-between border-t pt-4">
              <Button
                variant="secondary"
                disabled={save.isPending}
                onClick={() => {
                  const wasNew = draft.originalName === null;
                  setDraft(null);
                  if (wasNew) setGalleryOpen(true);
                }}
              >
                {draft.originalName ? "Cancel" : "Back"}
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={!draftValid || save.isPending}
              >
                {save.isPending
                  ? "Deploying…"
                  : draft.originalName
                    ? "Deploy"
                    : "Add binding"}
              </Button>
            </div>
          </form>
        ) : null}
      </Dialog>

      <ConfirmDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open && !save.isPending) setDeleteTarget(null);
        }}
        tone="danger"
        title={`Delete ${deleteTarget ? resourceBindingLabels[deleteTarget.type] : ""} binding?`}
        description={
          deleteTarget ? (
            <span>
              This Worker will no longer access{" "}
              <strong>{deleteTarget.name}</strong>.{" "}
              {metaByKind[deleteTarget.type].keepsDataOnDelete
                ? "The underlying resource and its data will remain."
                : "This runtime capability will be disconnected from the Worker."}
            </span>
          ) : (
            ""
          )
        }
        confirmLabel="Delete and deploy"
        loading={save.isPending}
        error={save.error ? save.error.message : null}
        onConfirm={async () => {
          if (!deleteTarget) return;
          await save.mutateAsync({
            type: deleteTarget.type,
            originalName: deleteTarget.name,
            remove: true,
          });
        }}
      />
    </div>
  );
}
