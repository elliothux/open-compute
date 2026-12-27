import {
  IconArrowLeft,
  IconCircleCheck,
  IconCode,
  IconUpload,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { ProductIcon } from "../../components/product-icon";
import { Alert } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import { Card } from "../../components/ui/card";
import { CodeViewer } from "../../components/ui/code-viewer";
import { CreateStepper } from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { latestCompatibilityDate } from "../../lib/format";
import {
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  useAuth,
} from "../../lib/operator-auth";
import { capabilityQuery, queryKeys } from "../../lib/query-keys";

export const Route = createFileRoute("/workers/new")({
  component: CreateWorkerPage,
});

const helloWorld = `/**
 * Welcome to Workers! This is your first Worker.
 */
export default {
  async fetch(request, env, ctx) {
    console.info({ message: 'Hello World Worker received a request!' });
    return new Response('Hello World!');
  }
};`;

type Method = "hello" | "upload";

function CreateWorkerPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [method, setMethod] = useState<Method | null>(null);
  const [name, setName] = useState("");
  const [file, setFile] = useState<File | null>(null);
  const [compatibilityDate, setCompatibilityDate] = useState("");
  const [compatibilityFlags, setCompatibilityFlags] = useState<string[]>([]);

  const capabilities = useQuery(capabilityQuery(client, instanceId));
  const trimmedName = name.trim();
  const validName = /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(trimmedName);
  const defaultCompatibilityDate = capabilities.data
    ? latestCompatibilityDate(
        capabilities.data.compatibility.binary_maximum_date,
      )
    : "";

  const deploy = useMutation({
    mutationFn: async () => {
      const generation = getInstanceGeneration();
      if (!client || !instanceId || !method || !validName) {
        throw new Error("Enter a valid Worker name.");
      }
      const moduleFile =
        method === "hello"
          ? new File([helloWorld], "index.js", {
              type: "application/javascript+module",
            })
          : file &&
            new File([file], file.name, {
              type: "application/javascript+module",
            });
      if (!moduleFile) throw new Error("Choose a JavaScript module.");
      const runtime =
        capabilities.data ??
        (await client.openCompute.capabilities.getForAccount(instanceId));
      await client.workers.scripts.update(trimmedName, {
        account_id: instanceId,
        metadata: {
          main_module: moduleFile.name,
          compatibility_date:
            compatibilityDate ||
            latestCompatibilityDate(runtime.compatibility.binary_maximum_date),
          compatibility_flags: compatibilityFlags,
        },
        files: [moduleFile],
      });
      return { generation, targetName: trimmedName };
    },
    onSuccess: async ({ generation, targetName }) => {
      if (!isCurrentInstanceGeneration(generation)) return;
      await queryClient.invalidateQueries({
        queryKey: queryKeys.workers(instanceId),
      });
      if (!isCurrentInstanceGeneration(generation)) return;
      await navigate({
        to: "/workers/$workerId",
        params: { workerId: targetName },
      });
    },
  });

  return (
    <CreateStepper
      title="Create an app"
      steps={
        method === null
          ? ["Select a method"]
          : ["Select a method", "Deploy Worker"]
      }
      current={method === null ? 0 : 1}
      onClose={() => void navigate({ to: "/workers" })}
    >
      {method === null ? (
        <section className="grid gap-4 p-2">
          <div>
            <h2 className="text-fg text-base font-semibold">
              Make something new
            </h2>
            <p className="text-fg-muted mt-1 text-sm">
              Start with a simple Worker or upload your JavaScript module.
            </p>
          </div>
          <div className="grid gap-2.5">
            <button
              type="button"
              onClick={() => setMethod("hello")}
              className="border-line bg-surface text-fg hover:bg-subtle flex min-h-14 cursor-pointer items-center gap-3 rounded-xl border px-4 text-left font-medium transition-colors"
            >
              <span className="bg-accent-soft text-accent-text flex size-8 items-center justify-center rounded-lg">
                <ProductIcon product="Workers" size={17} />
              </span>
              <span>Start with Hello World!</span>
            </button>
            <button
              type="button"
              onClick={() => setMethod("upload")}
              className="border-line bg-surface text-fg hover:bg-subtle flex min-h-14 cursor-pointer items-center gap-3 rounded-xl border px-4 text-left font-medium transition-colors"
            >
              <span className="bg-accent-soft text-accent-text flex size-8 items-center justify-center rounded-lg">
                <IconUpload size={17} />
              </span>
              <span>Upload a Worker module</span>
            </button>
          </div>
        </section>
      ) : (
        <Card className="overflow-hidden">
          <form
            onSubmit={(event) => {
              event.preventDefault();
              if (!deploy.isPending) deploy.mutate();
            }}
          >
            <div className="grid gap-5 p-6">
              <div>
                <h2 className="text-fg text-base font-semibold">
                  {method === "hello"
                    ? "Deploy Hello World"
                    : "Deploy Worker module"}
                </h2>
                <p className="text-fg-muted mt-1 text-sm">
                  {method === "hello"
                    ? "A simple Worker that returns 'Hello World!'."
                    : "Upload an ES JavaScript module to deploy directly."}
                </p>
              </div>

              <div>
                <Input
                  label="Worker name"
                  placeholder="my-worker"
                  value={name}
                  onChange={(event) => setName(event.target.value)}
                  error={
                    trimmedName && !validName
                      ? "Use lowercase letters, numbers, and hyphens; start and end with a letter or number."
                      : undefined
                  }
                  autoFocus
                />
                {trimmedName && validName ? (
                  <p className="text-success mt-1 flex items-center gap-1 text-xs">
                    <IconCircleCheck size={14} /> Valid Worker name
                  </p>
                ) : null}
              </div>

              <div className="grid gap-4 sm:grid-cols-2">
                <Input
                  label="Compatibility date"
                  type="date"
                  max={defaultCompatibilityDate}
                  value={compatibilityDate || defaultCompatibilityDate}
                  onChange={(event) => setCompatibilityDate(event.target.value)}
                  description={`Validated up to ${capabilities.data?.compatibility.binary_maximum_date ?? "the embedded binary maximum"}.`}
                />
                <label className="grid gap-1.5 text-sm">
                  <span className="text-fg font-medium">
                    Compatibility flags
                  </span>
                  <select
                    multiple
                    className="border-line-strong bg-surface text-fg min-h-24 rounded-lg border p-2 text-xs"
                    value={compatibilityFlags}
                    onChange={(event) =>
                      setCompatibilityFlags(
                        Array.from(
                          event.currentTarget.selectedOptions,
                          (option) => option.value,
                        ),
                      )
                    }
                  >
                    {capabilities.data?.compatibility.features.flatMap(
                      (feature) =>
                        [feature.enable_flag, feature.disable_flag]
                          .filter((flag): flag is string => Boolean(flag))
                          .map((flag) => (
                            <option key={flag} value={flag}>
                              {flag}
                              {feature.experimental ? " (experimental)" : ""}
                            </option>
                          )),
                    )}
                  </select>
                </label>
              </div>

              {method === "hello" ? (
                <div className="grid gap-2">
                  <span className="text-fg text-sm font-medium">
                    Worker preview
                  </span>
                  <CodeViewer
                    code={helloWorld}
                    language="javascript"
                    maxHeightClassName="max-h-72"
                  />
                </div>
              ) : (
                <div className="grid gap-2">
                  <label
                    htmlFor="worker-module"
                    className="text-fg text-sm font-medium"
                  >
                    Worker module
                  </label>
                  <input
                    id="worker-module"
                    type="file"
                    accept=".js,.mjs,text/javascript,application/javascript"
                    className="border-line-strong bg-surface text-fg file:bg-subtle block w-full rounded-lg border p-2 text-sm file:mr-3 file:rounded-md file:border-0 file:px-3 file:py-1 file:text-xs file:font-medium"
                    onChange={(event) =>
                      setFile(event.target.files?.[0] ?? null)
                    }
                  />
                  {file ? (
                    <p className="text-fg-muted flex items-center gap-1.5 text-xs">
                      <IconCode size={15} /> {file.name} ·{" "}
                      {file.size.toLocaleString()} bytes
                    </p>
                  ) : null}
                </div>
              )}

              {deploy.error ? (
                <Alert tone="danger">
                  {deploy.error instanceof Error
                    ? deploy.error.message
                    : "Unable to deploy the Worker."}
                </Alert>
              ) : null}
            </div>

            <div className="border-line bg-subtle/50 flex items-center justify-between border-t px-6 py-3.5">
              <Button
                variant="ghost"
                disabled={deploy.isPending}
                onClick={() => {
                  deploy.reset();
                  setMethod(null);
                }}
              >
                <IconArrowLeft size={15} /> Back
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={
                  !validName ||
                  (method === "upload" && !file) ||
                  deploy.isPending
                }
              >
                {deploy.isPending ? "Deploying…" : "Deploy"}
              </Button>
            </div>
          </form>
        </Card>
      )}
    </CreateStepper>
  );
}
