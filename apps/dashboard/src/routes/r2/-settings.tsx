import { IconTrash } from "@tabler/icons-react";
import { useState } from "react";
import { Alert } from "../../components/ui/alert";
import { Button } from "../../components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "../../components/ui/card";
import { ConfirmDialog } from "../../components/ui/confirm-dialog";
import { DefinitionList } from "../../components/ui/empty-state";
import { formatBytes, formatDateTime } from "../../lib/format";

type SettingsSectionId = "general" | "storage-class" | "delete";

export function R2BucketSettings({
  bucketId,
  storageClass,
  creationDate,
  objectCount,
  sizeBytes,
  usageLoading,
  onDeleteBucket,
}: {
  bucketId: string;
  storageClass: string;
  creationDate?: string;
  objectCount?: number;
  sizeBytes?: number | null;
  usageLoading: boolean;
  onDeleteBucket: () => Promise<void>;
}) {
  const [activeSection, setActiveSection] =
    useState<SettingsSectionId>("general");
  const [deleteOpen, setDeleteOpen] = useState(false);

  const canDelete = !usageLoading && objectCount === 0;

  return (
    <div className="grid gap-6 lg:grid-cols-[220px_1fr]">
      <nav
        aria-label="Bucket settings sections"
        className="flex flex-row gap-1 overflow-x-auto lg:flex-col"
      >
        {(
          [
            ["general", "General"],
            ["storage-class", "Default storage class"],
            ["delete", "Delete bucket"],
          ] as const
        ).map(([id, label]) => (
          <a
            key={id}
            href={`#r2-settings-${id}`}
            aria-current={activeSection === id ? "location" : undefined}
            onClick={(event) => {
              event.preventDefault();
              setActiveSection(id);
              document
                .getElementById(`r2-settings-${id}`)
                ?.scrollIntoView({ behavior: "smooth", block: "nearest" });
            }}
            className={`shrink-0 rounded-lg px-3 py-2 text-sm font-medium transition-colors ${
              activeSection === id
                ? "bg-accent-soft text-accent"
                : "text-fg-muted hover:bg-subtle hover:text-fg"
            }`}
          >
            {label}
          </a>
        ))}
      </nav>

      <div className="grid min-w-0 gap-5">
        <section id="r2-settings-general">
          <Card>
            <CardHeader>
              <CardTitle>
                <h2 className="text-base font-semibold">General</h2>
              </CardTitle>
            </CardHeader>
            <CardContent>
              <DefinitionList
                items={[
                  { label: "Bucket name", value: bucketId },
                  {
                    label: "Objects",
                    value:
                      objectCount !== undefined ? String(objectCount) : "—",
                  },
                  {
                    label: "Size",
                    value:
                      sizeBytes !== undefined
                        ? formatBytes(sizeBytes ?? 0)
                        : "—",
                  },
                  {
                    label: "Created",
                    value: formatDateTime(creationDate),
                  },
                ]}
              />
            </CardContent>
          </Card>
        </section>

        <section id="r2-settings-storage-class">
          <Card>
            <CardHeader>
              <CardTitle>
                <h2 className="text-base font-semibold">
                  Default storage class
                </h2>
              </CardTitle>
            </CardHeader>
            <CardContent className="grid gap-2">
              <p className="text-fg text-sm font-medium">{storageClass}</p>
              <p className="text-fg-muted text-xs">
                Objects uploaded without an explicit storage class inherit this
                bucket default.
              </p>
            </CardContent>
          </Card>
        </section>

        <section id="r2-settings-delete">
          <Card>
            <CardHeader>
              <CardTitle>
                <h2 className="text-base font-semibold">Delete bucket</h2>
              </CardTitle>
              <Button
                variant="danger"
                size="sm"
                disabled={!canDelete}
                onClick={() => setDeleteOpen(true)}
              >
                <IconTrash size={14} />
                Delete
              </Button>
            </CardHeader>
            <CardContent className="grid gap-3">
              <p className="text-fg-muted text-sm">
                A bucket must be empty before it can be deleted.
              </p>
              {!usageLoading && (objectCount ?? 0) > 0 ? (
                <Alert tone="warning">
                  Remove all {objectCount} object
                  {objectCount === 1 ? "" : "s"} in this bucket before deleting
                  it.
                </Alert>
              ) : null}
            </CardContent>
          </Card>
        </section>
      </div>

      <ConfirmDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title={`Delete ${bucketId}`}
        description="Deleting an empty R2 bucket permanently removes it from this instance."
        confirmLabel="Delete"
        tone="danger"
        requireMatch={bucketId}
        requireMatchLabel="Bucket name"
        onConfirm={onDeleteBucket}
      />
    </div>
  );
}
