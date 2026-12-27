import { IconArrowLeft, IconCode, IconX } from "@tabler/icons-react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { PageHeader } from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { formatApiError } from "../../lib/management-client";
import {
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  useAuth,
} from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/workflows/new")({
  component: CreateWorkflowPage,
});

function CreateWorkflowPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();

  const [step, setStep] = useState<1 | 2>(1);
  const [workflowName, setWorkflowName] = useState("");
  const [scriptName, setScriptName] = useState("");
  const [className, setClassName] = useState("");

  const create = useMutation({
    mutationFn: async () => {
      const generation = getInstanceGeneration();
      const targetName = workflowName.trim();
      await client!.workflows.update(targetName, {
        account_id: instanceId!,
        script_name: scriptName.trim(),
        class_name: className.trim(),
      });
      return { generation, targetName };
    },
    onSuccess: async ({ generation, targetName }) => {
      if (!isCurrentInstanceGeneration(generation)) return;
      await queryClient.invalidateQueries({
        queryKey: queryKeys.workflows(instanceId),
      });
      if (!isCurrentInstanceGeneration(generation)) return;
      feedback.success("Workflow created.");
      await navigate({
        to: "/workflows/$workflowId",
        params: { workflowId: targetName },
      });
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the workflow."),
  });

  const canSubmit =
    workflowName.trim().length > 0 &&
    scriptName.trim().length > 0 &&
    className.trim().length > 0;

  return (
    <div className="mx-auto grid max-w-2xl gap-5">
      <PageHeader
        title="Create workflow"
        description="Register a workflow backed by an existing Worker's exported WorkflowEntrypoint class."
        actions={
          <Button
            variant="ghost"
            size="icon"
            aria-label="Close workflow creation"
            onClick={() => void navigate({ to: "/workflows" })}
          >
            <IconX size={18} />
          </Button>
        }
      />

      {step === 1 ? (
        <Card>
          <CardHeader>
            <div>
              <CardTitle>Choose a workflow source</CardTitle>
              <CardDescription>
                Connect a deployed Worker script that exports a{" "}
                <code>WorkflowEntrypoint</code> subclass.
              </CardDescription>
            </div>
          </CardHeader>
          <CardContent className="grid gap-3">
            <button
              type="button"
              onClick={() => setStep(2)}
              className="border-line-strong bg-surface hover:border-accent hover:bg-subtle/60 flex w-full cursor-pointer items-start gap-3 rounded-xl border p-4 text-left transition-colors"
            >
              <div className="bg-accent-soft text-accent rounded-lg p-2">
                <IconCode size={20} />
              </div>
              <div className="grid gap-1">
                <span className="text-fg text-sm font-semibold">
                  Use an existing Worker class
                </span>
                <span className="text-fg-muted text-xs">
                  Bind this workflow to a deployed Worker script and exported
                  entrypoint class.
                </span>
              </div>
            </button>
          </CardContent>
        </Card>
      ) : (
        <Card>
          <form
            onSubmit={(event) => {
              event.preventDefault();
              if (canSubmit && !create.isPending) create.mutate();
            }}
          >
            <CardHeader>
              <div>
                <CardTitle>Workflow definition</CardTitle>
                <CardDescription>
                  Specify the workflow name, Worker script, and exported class
                  name.
                </CardDescription>
              </div>
            </CardHeader>
            <CardContent className="grid gap-4">
              <Input
                label="Workflow name"
                placeholder="order-fulfillment"
                value={workflowName}
                onChange={(event) => setWorkflowName(event.target.value)}
                autoFocus
              />
              <Input
                label="Worker script"
                placeholder="my-workflow-worker"
                value={scriptName}
                onChange={(event) => setScriptName(event.target.value)}
              />
              <Input
                label="Exported class"
                placeholder="OrderWorkflow"
                value={className}
                onChange={(event) => setClassName(event.target.value)}
                {...(create.error
                  ? {
                      error: formatApiError(
                        create.error,
                        "Unable to create workflow.",
                      ),
                    }
                  : {})}
              />
            </CardContent>
            <CardFooter className="justify-between">
              <Button
                type="button"
                variant="secondary"
                disabled={create.isPending}
                onClick={() => setStep(1)}
              >
                <IconArrowLeft size={15} />
                Back
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={!canSubmit || create.isPending}
                loading={create.isPending}
              >
                Create workflow
              </Button>
            </CardFooter>
          </form>
        </Card>
      )}
    </div>
  );
}
