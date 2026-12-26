import { Menu } from "@base-ui/react/menu";
import { IconArrowDown, IconDotsVertical } from "@tabler/icons-react";
import { formatDistanceToNow } from "date-fns";
import { useState, type FormEvent } from "react";
import { shortId } from "../../lib/format";
import { Alert } from "../ui/alert";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";
import { CopyButton } from "../ui/copy-button";
import { Dialog } from "../ui/dialog";
import { Section } from "../ui/empty-state";
import { Textarea } from "../ui/input";

export interface WorkerVersionRow {
  id: string;
  createdOn: string;
  message?: string;
}

export function WorkerVersionHistory({
  versions,
  activeVersionId,
  pending,
  onPromote,
}: {
  versions: readonly WorkerVersionRow[];
  activeVersionId?: string | null;
  pending: boolean;
  onPromote: (id: string, message: string) => Promise<void>;
}) {
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [message, setMessage] = useState("Promote version to 100%");
  const [error, setError] = useState<string | null>(null);

  const selected = versions.find((version) => version.id === selectedId);
  const active = versions.find((version) => version.id === activeVersionId);

  function close() {
    if (!pending) {
      setSelectedId(null);
      setError(null);
    }
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (!selected || pending) return;
    setError(null);
    try {
      await onPromote(selected.id, message.trim());
      setSelectedId(null);
    } catch (cause) {
      setError(
        cause instanceof Error
          ? cause.message
          : "Unable to promote the version.",
      );
    }
  }

  return (
    <Section
      title="Version history"
      description="Versions track changes to your Worker's code and configuration. Promote a saved version to make it live."
    >
      <Card className="divide-line divide-y overflow-hidden">
        {versions.length > 0 ? (
          versions.map((version) => {
            const isActive = version.id === activeVersionId;
            const created = new Date(version.createdOn);
            return (
              <div
                key={version.id}
                className="relative flex min-h-14 flex-wrap items-center gap-2.5 px-4 py-2.5"
              >
                {isActive ? (
                  <span
                    aria-hidden="true"
                    className="bg-accent absolute inset-y-2.5 left-1.5 w-1 rounded-full"
                  />
                ) : null}
                <code className="text-fg font-mono text-xs" title={version.id}>
                  {shortId(version.id)}
                </code>
                <CopyButton
                  value={version.id}
                  label={`Copy version ID ${version.id}`}
                />
                <span className="text-fg min-w-0 flex-1 truncate text-sm">
                  {version.message ||
                    (isActive ? "Deployed version" : "Saved version")}
                </span>
                <Badge tone={isActive ? "success" : "neutral"}>
                  {isActive ? "Active" : "Saved"}
                </Badge>
                <time
                  className="text-fg-muted text-xs"
                  dateTime={version.createdOn}
                  title={
                    Number.isNaN(created.getTime())
                      ? undefined
                      : created.toLocaleString()
                  }
                >
                  {Number.isNaN(created.getTime())
                    ? version.createdOn
                    : formatDistanceToNow(created, { addSuffix: true })}
                </time>
                {!isActive ? (
                  <Menu.Root>
                    <Menu.Trigger
                      aria-label={`Actions for version ${version.id}`}
                      className="text-fg-muted hover:bg-subtle hover:text-fg inline-flex size-8 cursor-pointer items-center justify-center rounded-md"
                    >
                      <IconDotsVertical size={15} />
                    </Menu.Trigger>
                    <Menu.Portal>
                      <Menu.Positioner
                        align="end"
                        sideOffset={4}
                        className="z-[60]"
                      >
                        <Menu.Popup className="border-line bg-elevated min-w-44 rounded-lg border p-1 shadow-lg outline-none">
                          <Menu.Item
                            onClick={() => {
                              setSelectedId(version.id);
                              setMessage("Promote version to 100%");
                              setError(null);
                            }}
                            className="text-fg data-[highlighted]:bg-subtle flex cursor-pointer items-center rounded-md px-2.5 py-2 text-sm outline-none"
                          >
                            Promote version
                          </Menu.Item>
                        </Menu.Popup>
                      </Menu.Positioner>
                    </Menu.Portal>
                  </Menu.Root>
                ) : null}
              </div>
            );
          })
        ) : (
          <p className="text-fg-muted px-4 py-5 text-sm">No versions found.</p>
        )}
      </Card>

      <Dialog
        open={selectedId !== null}
        onOpenChange={(open) => {
          if (!open) close();
        }}
        size="md"
        title="Promote version"
        description="Deploy the selected Worker version to 100% of traffic."
      >
        <form className="grid gap-4" onSubmit={(e) => void handleSubmit(e)}>
          <div className="grid gap-2.5">
            <Card className="overflow-hidden">
              <div className="border-line bg-subtle/60 text-fg-muted border-b px-3.5 py-2 text-xs font-medium">
                Current deployed version
              </div>
              <div className="flex flex-wrap items-center gap-3 px-3.5 py-2.5 text-sm">
                <code className="font-mono text-xs">
                  {active ? shortId(active.id) : "None"}
                </code>
                {active?.message ? <span>{active.message}</span> : null}
              </div>
            </Card>
            <IconArrowDown
              size={18}
              className="text-fg-muted mx-auto"
              aria-hidden="true"
            />
            <Card className="overflow-hidden">
              <div className="border-line bg-subtle/60 text-fg-muted border-b px-3.5 py-2 text-xs font-medium">
                Promoting to 100%
              </div>
              <div className="flex flex-wrap items-center gap-3 px-3.5 py-2.5 text-sm">
                <code className="font-mono text-xs">
                  {selected ? shortId(selected.id) : ""}
                </code>
                {selected?.message ? <span>{selected.message}</span> : null}
              </div>
            </Card>
          </div>

          <Textarea
            label="Message (optional)"
            maxLength={50}
            value={message}
            onChange={(event) => setMessage(event.target.value)}
            description={`${50 - message.length} characters remaining`}
            className="min-h-16"
          />

          {error ? <Alert tone="danger">{error}</Alert> : null}

          <div className="flex justify-end gap-2 pt-2">
            <Button variant="secondary" disabled={pending} onClick={close}>
              Cancel
            </Button>
            <Button
              type="submit"
              variant="primary"
              disabled={pending || !selected}
            >
              {pending ? "Promoting…" : "Promote version"}
            </Button>
          </div>
        </form>
      </Dialog>
    </Section>
  );
}
