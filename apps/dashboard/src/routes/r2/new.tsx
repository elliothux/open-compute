import { useMutation, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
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

export const Route = createFileRoute("/r2/new")({
  component: CreateR2BucketPage,
});

function CreateR2BucketPage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [name, setName] = useState("");

  const create = useMutation({
    mutationFn: () =>
      client!.r2.buckets.create({
        account_id: instanceId!,
        name: name.trim(),
      }),
    onSuccess: async (created) => {
      const bucketName = created.name ?? name.trim();
      await queryClient.invalidateQueries({
        queryKey: queryKeys.r2(instanceId),
      });
      feedback.success("R2 bucket created.");
      await navigate({
        to: "/r2/$bucketId",
        params: { bucketId: bucketName },
      });
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the R2 bucket."),
  });

  return (
    <div className="mx-auto max-w-2xl">
      <PageHeader
        title="Create a bucket"
        description="Bucket names must be lowercase letters, numbers, and hyphens."
      />
      <Card>
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (name.trim() && !create.isPending) create.mutate();
          }}
        >
          <CardHeader>
            <CardTitle>Bucket details</CardTitle>
          </CardHeader>
          <CardContent className="grid gap-4">
            <Input
              label="Bucket name"
              placeholder="my-assets-bucket"
              value={name}
              onChange={(event) => setName(event.target.value)}
              autoFocus
              {...(create.error
                ? {
                    error: formatApiError(
                      create.error,
                      "Unable to create bucket.",
                    ),
                  }
                : {})}
            />
          </CardContent>
          <CardFooter className="justify-end">
            <Button
              type="button"
              variant="secondary"
              disabled={create.isPending}
              onClick={() => void navigate({ to: "/r2" })}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              variant="primary"
              disabled={!name.trim() || create.isPending}
              loading={create.isPending}
            >
              Create bucket
            </Button>
          </CardFooter>
        </form>
      </Card>
    </div>
  );
}
