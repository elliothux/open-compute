import { IconArrowLeft } from "@tabler/icons-react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardFooter,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { PageHeader } from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { formatApiError } from "../../lib/management-client";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

export const Route = createFileRoute("/queues/new")({
  component: CreateQueuePage,
});

function CreateQueuePage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [name, setName] = useState("");

  const create = useMutation({
    mutationFn: () =>
      client!.queues.create({
        account_id: instanceId!,
        queue_name: name.trim(),
      }),
    onSuccess: async (created) => {
      await queryClient.invalidateQueries({
        queryKey: queryKeys.queues(instanceId),
      });
      feedback.success("Queue created.");
      const id = created.queue_id;
      if (id) {
        await navigate({ to: "/queues/$queueId", params: { queueId: id } });
      } else {
        await navigate({ to: "/queues" });
      }
    },
    onError: (error) => feedback.failure(error, "Unable to create the queue."),
  });

  return (
    <div className="mx-auto grid max-w-2xl gap-4">
      <div>
        <Link
          to="/queues"
          className="text-fg-muted hover:text-fg inline-flex items-center gap-1.5 text-sm font-medium"
        >
          <IconArrowLeft size={15} />
          Back
        </Link>
      </div>
      <PageHeader
        title="Create queue"
        description="Provision a queue to decouple producers and Worker consumers."
      />
      <Card>
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (name.trim() && !create.isPending) create.mutate();
          }}
        >
          <CardHeader>
            <CardTitle>Queue details</CardTitle>
          </CardHeader>
          <CardContent className="grid gap-4">
            <Input
              label="Name"
              placeholder="orders-queue"
              value={name}
              onChange={(event) => setName(event.target.value)}
              autoFocus
              {...(create.error
                ? {
                    error: formatApiError(
                      create.error,
                      "Unable to create queue.",
                    ),
                  }
                : {})}
            />
          </CardContent>
          <CardFooter className="justify-end">
            <Button
              type="submit"
              variant="primary"
              disabled={!name.trim() || create.isPending}
              loading={create.isPending}
            >
              Create
            </Button>
          </CardFooter>
        </form>
      </Card>
    </div>
  );
}
