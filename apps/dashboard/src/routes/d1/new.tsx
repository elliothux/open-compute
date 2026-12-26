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

export const Route = createFileRoute("/d1/new")({
  component: CreateD1DatabasePage,
});

function CreateD1DatabasePage() {
  const { client, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const [name, setName] = useState("");

  const create = useMutation({
    mutationFn: () =>
      client!.d1.database.create({
        account_id: instanceId!,
        name: name.trim(),
      }),
    onSuccess: async (created) => {
      await queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId),
      });
      feedback.success("D1 database created.");
      const id = created.uuid;
      if (id) {
        await navigate({ to: "/d1/$databaseId", params: { databaseId: id } });
      } else {
        await navigate({ to: "/d1" });
      }
    },
    onError: (error) =>
      feedback.failure(error, "Unable to create the D1 database."),
  });

  return (
    <div className="mx-auto max-w-2xl">
      <PageHeader
        title="Create D1 database"
        description="Provision a new SQLite database scoped to the active instance."
      />
      <Card>
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (name.trim() && !create.isPending) create.mutate();
          }}
        >
          <CardHeader>
            <CardTitle>Database details</CardTitle>
          </CardHeader>
          <CardContent className="grid gap-4">
            <Input
              label="Name"
              placeholder="app-db"
              value={name}
              onChange={(event) => setName(event.target.value)}
              autoFocus
              {...(create.error
                ? {
                    error: formatApiError(
                      create.error,
                      "Unable to create database.",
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
              onClick={() => void navigate({ to: "/d1" })}
            >
              Cancel
            </Button>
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
