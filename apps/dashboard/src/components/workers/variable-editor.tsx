import { IconEdit, IconPlus, IconTrash } from "@tabler/icons-react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";
import { Alert } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { ConfirmDialog } from "../ui/confirm-dialog";
import { Dialog } from "../ui/dialog";
import { Input } from "../ui/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../ui/table";

interface VariableBinding {
  name?: string;
  type: string;
  text?: string;
  json?: unknown;
}

interface SecretItem {
  name: string;
}

interface VariableDraft {
  originalName: string | null;
  name: string;
  value: string;
  secret: boolean;
}

export function WorkerVariableEditor({
  workerId,
  bindings,
  secrets,
  onSaveSecret,
  onDeleteSecret,
}: {
  workerId: string;
  bindings: readonly VariableBinding[];
  secrets: readonly SecretItem[];
  onSaveSecret: (input: { name: string; value: string }) => Promise<void>;
  onDeleteSecret: (name: string) => void;
}) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();

  const [draft, setDraft] = useState<VariableDraft | null>(null);
  const [initial, setInitial] = useState<VariableDraft | null>(null);
  const [discardOpen, setDiscardOpen] = useState(false);
  const [deleteName, setDeleteName] = useState<string | null>(null);
  const [secretOpen, setSecretOpen] = useState(false);
  const [secretName, setSecretName] = useState("");
  const [secretValue, setSecretValue] = useState("");
  const [secretPending, setSecretPending] = useState(false);
  const [secretError, setSecretError] = useState<string | null>(null);

  const allNames = [
    ...new Set(
      [...bindings, ...secrets]
        .map((item) => item.name)
        .filter((name): name is string => Boolean(name)),
    ),
  ];

  const duplicate =
    draft !== null &&
    allNames.some(
      (name) => name === draft.name.trim() && name !== draft.originalName,
    );
  const valid =
    draft !== null && Boolean(draft.name.trim() && draft.value) && !duplicate;
  const dirty =
    draft !== null && JSON.stringify(draft) !== JSON.stringify(initial);

  const saveVariable = useMutation({
    mutationFn: async (change: {
      name: string;
      value?: string;
      secret?: boolean;
      remove?: boolean;
    }) => {
      if (!client || !instanceId) {
        throw new Error("Dashboard session is unavailable.");
      }
      const inherited = allNames
        .filter((name) => name !== change.name)
        .map((name) => ({ type: "inherit" as const, name }));
      const changed = change.remove
        ? []
        : change.secret
          ? [
              {
                type: "secret_text" as const,
                name: change.name,
                text: change.value ?? "",
              },
            ]
          : [
              {
                type: "plain_text" as const,
                name: change.name,
                text: change.value ?? "",
              },
            ];
      await client.workers.scripts.scriptAndVersionSettings.edit(workerId, {
        account_id: instanceId,
        settings: {
          bindings: [...inherited, ...changed],
          annotations: {
            "workers/message": `${change.remove ? "Delete" : allNames.includes(change.name) ? "Edit" : "Add"} variable: ${change.name}`,
          },
        },
      });
    },
    onSuccess: async () => {
      setDraft(null);
      setDeleteName(null);
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: queryKeys.workers(instanceId, workerId, "version-settings"),
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeys.workers(instanceId, workerId, "secrets"),
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeys.workers(instanceId, workerId, "versions"),
        }),
      ]);
      feedback.success("Worker version saved. It is not live yet.");
    },
    onError: (error) => feedback.failure(error, "Unable to save variable."),
  });

  function openAddVariable() {
    saveVariable.reset();
    const next: VariableDraft = {
      originalName: null,
      name: "",
      value: "",
      secret: false,
    };
    setInitial(next);
    setDraft(next);
  }

  function openEditVariable(binding: VariableBinding) {
    saveVariable.reset();
    const next: VariableDraft = {
      originalName: binding.name ?? null,
      name: binding.name ?? "",
      value: binding.text ?? "",
      secret: false,
    };
    setInitial(next);
    setDraft(next);
  }

  function requestCloseVariable() {
    if (saveVariable.isPending) return;
    if (dirty) setDiscardOpen(true);
    else setDraft(null);
  }

  async function handleSecretSubmit(event: FormEvent) {
    event.preventDefault();
    if (secretPending) return;
    const trimmed = secretName.trim();
    if (!trimmed || !secretValue) return;
    setSecretPending(true);
    setSecretError(null);
    try {
      await onSaveSecret({ name: trimmed, value: secretValue });
      setSecretOpen(false);
      setSecretName("");
      setSecretValue("");
    } catch (caught) {
      setSecretError(
        caught instanceof Error ? caught.message : "Unable to save secret.",
      );
    } finally {
      setSecretPending(false);
    }
  }

  const variableRows = bindings.filter(
    (binding) => binding.type === "plain_text" || binding.type === "json",
  );

  return (
    <div className="grid gap-3">
      <div className="flex flex-wrap justify-end gap-2">
        <Button
          variant="secondary"
          onClick={() => {
            setSecretError(null);
            setSecretName("");
            setSecretValue("");
            setSecretOpen(true);
          }}
        >
          <IconPlus size={15} /> Add secret
        </Button>
        <Button variant="secondary" onClick={openAddVariable}>
          <IconPlus size={15} /> Add variable
        </Button>
      </div>

      <Card className="overflow-hidden">
        {variableRows.length > 0 || secrets.length > 0 ? (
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
              {variableRows.map((binding) => (
                <TableRow key={`${binding.type}-${binding.name}`}>
                  <TableCell>
                    <Badge tone="neutral">Variable</Badge>
                  </TableCell>
                  <TableCell>
                    <code className="font-mono text-xs">{binding.name}</code>
                  </TableCell>
                  <TableCell className="text-fg-muted max-w-xs truncate font-mono text-xs">
                    {binding.type === "plain_text"
                      ? binding.text
                      : JSON.stringify(binding.json)}
                  </TableCell>
                  <TableCell className="text-right">
                    {binding.type === "plain_text" ? (
                      <div className="flex justify-end gap-1">
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Edit ${binding.name}`}
                          onClick={() => openEditVariable(binding)}
                        >
                          <IconEdit size={15} />
                        </Button>
                        <Button
                          variant="ghost"
                          size="icon"
                          aria-label={`Delete ${binding.name}`}
                          onClick={() => {
                            saveVariable.reset();
                            setDeleteName(binding.name ?? null);
                          }}
                        >
                          <IconTrash size={15} />
                        </Button>
                      </div>
                    ) : null}
                  </TableCell>
                </TableRow>
              ))}
              {secrets.map((secret) => (
                <TableRow key={`secret-${secret.name}`}>
                  <TableCell>
                    <Badge tone="warning">Secret</Badge>
                  </TableCell>
                  <TableCell>
                    <code className="font-mono text-xs">{secret.name}</code>
                  </TableCell>
                  <TableCell className="text-fg-muted text-xs">
                    Encrypted
                  </TableCell>
                  <TableCell className="text-right">
                    <Button
                      variant="ghost"
                      size="icon"
                      aria-label={`Delete ${secret.name}`}
                      onClick={() => onDeleteSecret(secret.name)}
                    >
                      <IconTrash size={15} />
                    </Button>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        ) : (
          <p className="text-fg-muted px-4 py-5 text-sm">
            No variables or secrets configured.
          </p>
        )}
      </Card>

      <Dialog
        open={secretOpen}
        onOpenChange={(open) => {
          if (!open && !secretPending) setSecretOpen(false);
        }}
        size="md"
        title="Add secret"
        description="The value is encrypted and cannot be read after it is saved."
      >
        <form
          className="grid gap-4"
          onSubmit={(e) => void handleSecretSubmit(e)}
        >
          <Input
            label="Variable name"
            value={secretName}
            onChange={(event) => setSecretName(event.target.value)}
            required
          />
          <Input
            label="Secret value"
            type="password"
            value={secretValue}
            onChange={(event) => setSecretValue(event.target.value)}
            required
          />
          {secretError ? <Alert tone="danger">{secretError}</Alert> : null}
          <div className="flex justify-end gap-2 pt-2">
            <Button
              variant="secondary"
              disabled={secretPending}
              onClick={() => setSecretOpen(false)}
            >
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={secretPending}>
              {secretPending ? "Saving…" : "Save"}
            </Button>
          </div>
        </form>
      </Dialog>

      <Dialog
        open={draft !== null}
        onOpenChange={(open) => {
          if (!open) requestCloseVariable();
        }}
        size="md"
        title={
          draft?.originalName
            ? `Edit variable ${draft.originalName} in Production`
            : "Add a variable"
        }
        description="Save a Production variable in a new Worker version."
      >
        {draft ? (
          <form
            className="grid gap-4"
            onSubmit={(event) => {
              event.preventDefault();
              if (valid) {
                saveVariable.mutate({
                  name: draft.name.trim(),
                  value: draft.value,
                  secret: draft.secret,
                });
              }
            }}
          >
            <Input
              label="Variable name"
              value={draft.name}
              disabled={Boolean(draft.originalName)}
              onChange={(event) =>
                setDraft({ ...draft, name: event.target.value })
              }
              error={
                duplicate
                  ? "A binding with this name already exists."
                  : undefined
              }
              required
            />
            <Input
              label={draft.secret ? "Secret value" : "Value"}
              type={draft.secret ? "password" : "text"}
              value={draft.value}
              onChange={(event) =>
                setDraft({ ...draft, value: event.target.value })
              }
              required
            />
            {!draft.originalName ? (
              <label className="text-fg flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={draft.secret}
                  onChange={(event) =>
                    setDraft({ ...draft, secret: event.target.checked })
                  }
                />
                Secret
              </label>
            ) : null}
            <p className="text-fg-muted text-xs">
              Only Production is available on this installation.
              {draft.secret
                ? " Secret values cannot be read after saving."
                : ""}
            </p>
            {saveVariable.isError ? (
              <Alert tone="danger">
                Unable to save variable. Your changes are still here.
              </Alert>
            ) : null}
            <div className="border-line flex justify-between gap-2 border-t pt-4">
              <Button
                variant="secondary"
                disabled={saveVariable.isPending}
                onClick={requestCloseVariable}
              >
                Cancel
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={!valid || saveVariable.isPending}
              >
                {saveVariable.isPending ? "Saving…" : "Save version"}
              </Button>
            </div>
          </form>
        ) : null}
      </Dialog>

      <ConfirmDialog
        open={discardOpen}
        onOpenChange={setDiscardOpen}
        tone="danger"
        title="Discard changes?"
        description="Your unsaved variable changes will be lost."
        cancelLabel="Keep editing"
        confirmLabel="Discard"
        onConfirm={() => {
          setDiscardOpen(false);
          setDraft(null);
        }}
      />

      <ConfirmDialog
        open={deleteName !== null}
        onOpenChange={(open) => {
          if (!open && !saveVariable.isPending) setDeleteName(null);
        }}
        tone="danger"
        title="Delete variable?"
        description={`Delete ${deleteName ?? ""} in a new, undeployed Worker version? Other bindings will be preserved.`}
        confirmLabel="Delete in new version"
        loading={saveVariable.isPending}
        error={
          saveVariable.isError ? "Unable to delete variable. Try again." : null
        }
        onConfirm={async () => {
          if (deleteName) {
            await saveVariable.mutateAsync({ name: deleteName, remove: true });
          }
        }}
      />
    </div>
  );
}
