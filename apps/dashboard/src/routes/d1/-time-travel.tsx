import { IconDatabaseExport, IconHistory } from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { CopyButton } from "../../components/ui/copy-button";
import { Dialog } from "../../components/ui/dialog";
import {
  BackupTable,
  EmptyState,
  ErrorState,
  Section,
} from "../../components/ui/empty-state";
import { Input } from "../../components/ui/input";
import { LoadingState } from "../../components/ui/spinner";
import { Tabs } from "../../components/ui/tabs";
import { useAuth } from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useMutationFeedback } from "../../lib/toast-store";

function toLocalDateTimeValue(epochMs: number): string {
  const date = new Date(epochMs);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function formatCheckpointLabel(epochMs: number): string {
  const date = new Date(epochMs);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export function D1TimeTravelSection({
  databaseId,
  databaseName,
}: {
  databaseId: string;
  databaseName: string;
}) {
  const { client, instanceId } = useAuth();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();
  const enabled = client !== null && instanceId !== null;

  const [currentBookmark, setCurrentBookmark] = useState<string | null>(null);
  const [restoreMode, setRestoreMode] = useState<"date" | "bookmark">("date");
  const [dateInput, setDateInput] = useState("");
  const [selectedCheckpointMs, setSelectedCheckpointMs] = useState<
    number | null
  >(null);
  const [bookmarkInput, setBookmarkInput] = useState("");
  const [confirmRestoreOpen, setConfirmRestoreOpen] = useState(false);

  const [restoreBackupId, setRestoreBackupId] = useState<string | null>(null);
  const [restoreBackupName, setRestoreBackupName] = useState("");

  const checkpoints = useQuery({
    queryKey: queryKeys.d1(instanceId, databaseId, "checkpoints"),
    queryFn: ({ signal }) =>
      client!.openCompute.d1.timeTravel.checkpoints(instanceId!, databaseId, {
        signal,
      }),
    enabled,
  });

  const backups = useQuery({
    queryKey: queryKeys.d1(instanceId, databaseId, "backups"),
    queryFn: ({ signal }) =>
      client!.openCompute.backups.d1.list(instanceId!, databaseId, { signal }),
    enabled,
  });

  const getBookmark = useMutation({
    mutationFn: () =>
      client!.d1.database.timeTravel.getBookmark(databaseId, {
        account_id: instanceId!,
      }),
    onSuccess: (result) => {
      setCurrentBookmark(result.bookmark ?? null);
      void checkpoints.refetch();
    },
    onError: (error) =>
      feedback.failure(error, "Unable to retrieve a bookmark."),
  });

  const createBackup = useMutation({
    mutationFn: () =>
      client!.openCompute.backups.d1.create(instanceId!, databaseId),
    onSuccess: async () => {
      await backups.refetch();
      feedback.success("D1 backup created.");
    },
    onError: (error) => feedback.failure(error, "Unable to create backup."),
  });

  const restoreBackup = useMutation({
    mutationFn: () =>
      client!.openCompute.backups.d1.restore(instanceId!, restoreBackupId!, {
        name: restoreBackupName.trim(),
      }),
    onSuccess: async () => {
      setRestoreBackupId(null);
      setRestoreBackupName("");
      await queryClient.invalidateQueries({
        queryKey: queryKeys.d1(instanceId),
      });
      feedback.success("D1 backup restored to a new database.");
    },
    onError: (error) => feedback.failure(error, "Unable to restore backup."),
  });

  const checkpointTimes = checkpoints.data?.checkpoints_ms ?? [];
  const canRestore =
    restoreMode === "bookmark"
      ? bookmarkInput.trim().length > 0
      : dateInput.trim().length > 0;

  return (
    <div className="grid gap-6">
      <div className="grid gap-5 lg:grid-cols-2">
        <Card>
          <CardHeader>
            <div>
              <CardTitle>Current bookmark</CardTitle>
              <CardDescription>
                Fetch the current point-in-time bookmark before making schema or
                data changes.
              </CardDescription>
            </div>
          </CardHeader>
          <CardContent className="grid gap-4">
            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant="secondary"
                loading={getBookmark.isPending}
                onClick={() => getBookmark.mutate()}
              >
                <IconHistory size={15} />
                Get current bookmark ID
              </Button>
            </div>

            {currentBookmark ? (
              <div className="border-line bg-subtle/60 flex flex-wrap items-center gap-2 rounded-lg border px-3 py-2">
                <code className="text-fg font-mono text-xs break-all">
                  {currentBookmark}
                </code>
                <CopyButton value={currentBookmark} label="Copy bookmark" />
              </div>
            ) : null}

            <div className="grid gap-2">
              <p className="text-fg-muted text-xs font-medium">
                {checkpointTimes.length} retained checkpoints
              </p>
              {checkpointTimes.length > 0 ? (
                <div className="flex flex-wrap gap-2">
                  {checkpointTimes.map((ms) => (
                    <Button
                      key={ms}
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setSelectedCheckpointMs(ms);
                        setDateInput(toLocalDateTimeValue(ms));
                        setRestoreMode("date");
                      }}
                    >
                      {formatCheckpointLabel(ms)}
                    </Button>
                  ))}
                </div>
              ) : null}
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <div>
              <CardTitle>Restore point-in-time state</CardTitle>
              <CardDescription>
                Rewind this database in place to a retained timestamp or
                bookmark ID.
              </CardDescription>
            </div>
          </CardHeader>
          <CardContent className="grid gap-4">
            <Tabs
              value={restoreMode}
              onValueChange={(next) =>
                setRestoreMode(next === "bookmark" ? "bookmark" : "date")
              }
              items={[
                { value: "date", label: "Date" },
                { value: "bookmark", label: "Bookmark" },
              ]}
            />

            {restoreMode === "date" ? (
              <Input
                label="Choose date and time"
                type="datetime-local"
                value={dateInput}
                onChange={(event) => {
                  setSelectedCheckpointMs(null);
                  setDateInput(event.target.value);
                }}
              />
            ) : (
              <Input
                label="Bookmark ID"
                placeholder="Paste a bookmark ID"
                value={bookmarkInput}
                onChange={(event) => setBookmarkInput(event.target.value)}
              />
            )}

            <div>
              <Button
                variant="danger"
                disabled={!canRestore}
                onClick={() => setConfirmRestoreOpen(true)}
              >
                Restore database
              </Button>
            </div>
          </CardContent>
        </Card>
      </div>

      <Section
        title="Backups"
        description="Create local snapshots and restore them into a new D1 database."
        actions={
          <Button
            variant="primary"
            loading={createBackup.isPending}
            onClick={() => createBackup.mutate()}
          >
            <IconDatabaseExport size={15} />
            Create backup
          </Button>
        }
      >
        {backups.isLoading ? (
          <LoadingState />
        ) : backups.error ? (
          <ErrorState
            error={backups.error}
            onRetry={() => void backups.refetch()}
          />
        ) : !backups.data?.length ? (
          <EmptyState
            title="No backups yet"
            description="Create a backup to snapshot this D1 database."
          />
        ) : (
          <BackupTable
            backups={backups.data}
            restoringId={restoreBackup.isPending ? restoreBackupId : null}
            onRestore={(backupId) => {
              setRestoreBackupId(backupId);
              setRestoreBackupName(`${databaseName}-restored`);
            }}
          />
        )}
      </Section>

      <ConfirmDialog
        open={confirmRestoreOpen}
        onOpenChange={setConfirmRestoreOpen}
        title={`Restore ${databaseName}?`}
        description={
          <span>
            {restoreMode === "bookmark"
              ? `Restore target: Bookmark ID ${bookmarkInput.trim()}`
              : `Restore target: Date ${dateInput.trim()}`}
            . This overwrites current database state in place.
          </span>
        }
        confirmLabel="Restore"
        tone="danger"
        requireMatch={databaseName}
        requireMatchLabel="Database name"
        onConfirm={async () => {
          if (!client || !instanceId) return;
          try {
            await client.d1.database.timeTravel.restore(databaseId, {
              account_id: instanceId,
              ...(restoreMode === "bookmark"
                ? { bookmark: bookmarkInput.trim() }
                : {
                    timestamp: new Date(
                      selectedCheckpointMs ?? dateInput,
                    ).toISOString(),
                  }),
            });
          } catch (error) {
            feedback.failure(error, "Unable to restore the database.");
            throw error;
          }
          await queryClient.invalidateQueries({
            queryKey: queryKeys.d1(instanceId, databaseId),
          });
          feedback.success("Database restored.");
        }}
      />

      <Dialog
        open={restoreBackupId !== null}
        onOpenChange={(open) => {
          if (!open) setRestoreBackupId(null);
        }}
        title="Restore D1 backup"
        description="Restore creates a new database from the selected snapshot."
        size="sm"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={restoreBackup.isPending}
              onClick={() => setRestoreBackupId(null)}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!restoreBackupName.trim() || restoreBackup.isPending}
              loading={restoreBackup.isPending}
              onClick={() => restoreBackup.mutate()}
            >
              Restore
            </Button>
          </>
        }
      >
        <Input
          label="New database name"
          value={restoreBackupName}
          onChange={(event) => setRestoreBackupName(event.target.value)}
          autoFocus
        />
      </Dialog>
    </div>
  );
}
