import { useState, type ReactNode } from "react";
import { Alert } from "./alert";
import { Button } from "./button";
import { Dialog } from "./dialog";
import { Input } from "./input";

export interface ConfirmDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description: ReactNode;
  confirmLabel?: string;
  cancelLabel?: string;
  tone?: "danger" | "primary";
  requireMatch?: string;
  requireMatchLabel?: string;
  loading?: boolean;
  error?: string | null;
  onConfirm: () => void | Promise<void>;
}

export function ConfirmDialog({
  open,
  onOpenChange,
  title,
  description,
  confirmLabel = "Confirm",
  cancelLabel = "Cancel",
  tone = "danger",
  requireMatch,
  requireMatchLabel,
  loading = false,
  error,
  onConfirm,
}: ConfirmDialogProps) {
  const [typed, setTyped] = useState("");
  const [internalLoading, setInternalLoading] = useState(false);
  const [internalError, setInternalError] = useState<string | null>(null);

  const busy = loading || internalLoading;
  const matched = requireMatch === undefined || typed.trim() === requireMatch;
  const displayError = error ?? internalError;

  function close() {
    if (busy) return;
    setTyped("");
    setInternalError(null);
    onOpenChange(false);
  }

  async function handleConfirm() {
    if (busy || !matched) return;
    setInternalError(null);
    setInternalLoading(true);
    try {
      await onConfirm();
      setTyped("");
      onOpenChange(false);
    } catch (caught) {
      setInternalError(
        caught instanceof Error ? caught.message : "The action failed.",
      );
    } finally {
      setInternalLoading(false);
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) close();
        else onOpenChange(true);
      }}
      role="alertdialog"
      size="sm"
      title={title}
      description={description}
      footer={
        <>
          <Button variant="secondary" disabled={busy} onClick={close}>
            {cancelLabel}
          </Button>
          <Button
            variant={tone === "danger" ? "danger" : "primary"}
            disabled={!matched || busy}
            onClick={() => void handleConfirm()}
          >
            {busy ? "Working…" : confirmLabel}
          </Button>
        </>
      }
    >
      <div className="grid gap-3">
        {requireMatch !== undefined ? (
          <Input
            label={requireMatchLabel ?? `Type "${requireMatch}" to confirm`}
            placeholder={requireMatch}
            value={typed}
            onChange={(event) => setTyped(event.target.value)}
            autoFocus
          />
        ) : null}
        {displayError ? <Alert tone="danger">{displayError}</Alert> : null}
      </div>
    </Dialog>
  );
}
