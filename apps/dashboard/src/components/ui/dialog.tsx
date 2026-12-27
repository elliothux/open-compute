import { AlertDialog as BaseAlertDialog } from "@base-ui/react/alert-dialog";
import { Dialog as BaseDialog } from "@base-ui/react/dialog";
import { IconX } from "@tabler/icons-react";
import type { ReactNode } from "react";
import { Button } from "./button";
import { cn } from "./cn";

type DialogSize = "sm" | "md" | "lg" | "xl";

const sizeClasses: Record<DialogSize, string> = {
  sm: "max-w-md",
  md: "max-w-lg",
  lg: "max-w-2xl",
  xl: "max-w-4xl",
};

export interface DialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: ReactNode;
  description?: ReactNode;
  size?: DialogSize;
  role?: "dialog" | "alertdialog";
  hideClose?: boolean;
  closeDisabled?: boolean;
  className?: string;
  bodyClassName?: string;
  footer?: ReactNode;
  children: ReactNode;
}

export function Dialog({
  open,
  onOpenChange,
  title,
  description,
  size = "md",
  role = "dialog",
  hideClose = false,
  closeDisabled = false,
  className,
  bodyClassName,
  footer,
  children,
}: DialogProps) {
  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && closeDisabled) return;
    onOpenChange(nextOpen);
  };

  if (role === "alertdialog") {
    return (
      <BaseAlertDialog.Root open={open} onOpenChange={handleOpenChange}>
        <BaseAlertDialog.Portal>
          <BaseAlertDialog.Backdrop className="fixed inset-0 z-50 bg-black/50 backdrop-blur-[1px]" />
          <BaseAlertDialog.Popup
            className={cn(
              "border-line bg-surface fixed top-1/2 left-1/2 z-50 flex max-h-[calc(100dvh-2rem)] w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-xl border shadow-xl outline-none",
              sizeClasses[size],
              className,
            )}
          >
            <div className="border-line flex items-start justify-between gap-3 border-b px-5 py-4">
              <div className="min-w-0">
                <BaseAlertDialog.Title className="text-fg text-base font-semibold">
                  {title}
                </BaseAlertDialog.Title>
                {description ? (
                  <BaseAlertDialog.Description className="text-fg-muted mt-1 text-sm">
                    {description}
                  </BaseAlertDialog.Description>
                ) : (
                  <BaseAlertDialog.Description className="sr-only">
                    Confirmation dialog
                  </BaseAlertDialog.Description>
                )}
              </div>
              {!hideClose ? (
                <Button
                  variant="ghost"
                  size="icon"
                  aria-label="Close"
                  disabled={closeDisabled}
                  onClick={() => handleOpenChange(false)}
                >
                  <IconX size={16} />
                </Button>
              ) : null}
            </div>
            <div
              className={cn(
                "min-h-0 flex-1 overflow-y-auto px-5 py-4",
                bodyClassName,
              )}
            >
              {children}
            </div>
            {footer ? (
              <div className="border-line bg-subtle/60 flex flex-wrap items-center justify-end gap-2 border-t px-5 py-3.5">
                {footer}
              </div>
            ) : null}
          </BaseAlertDialog.Popup>
        </BaseAlertDialog.Portal>
      </BaseAlertDialog.Root>
    );
  }

  return (
    <BaseDialog.Root open={open} onOpenChange={handleOpenChange}>
      <BaseDialog.Portal>
        <BaseDialog.Backdrop className="fixed inset-0 z-50 bg-black/50 backdrop-blur-[1px]" />
        <BaseDialog.Popup
          className={cn(
            "border-line bg-surface fixed top-1/2 left-1/2 z-50 flex max-h-[calc(100dvh-2rem)] w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-xl border shadow-xl outline-none",
            sizeClasses[size],
            className,
          )}
        >
          <div className="border-line flex items-start justify-between gap-3 border-b px-5 py-4">
            <div className="min-w-0">
              <BaseDialog.Title className="text-fg text-base font-semibold">
                {title}
              </BaseDialog.Title>
              {description ? (
                <BaseDialog.Description className="text-fg-muted mt-1 text-sm">
                  {description}
                </BaseDialog.Description>
              ) : (
                <BaseDialog.Description className="sr-only">
                  Dialog
                </BaseDialog.Description>
              )}
            </div>
            {!hideClose ? (
              <Button
                variant="ghost"
                size="icon"
                aria-label="Close"
                disabled={closeDisabled}
                onClick={() => handleOpenChange(false)}
              >
                <IconX size={16} />
              </Button>
            ) : null}
          </div>
          <div
            className={cn(
              "min-h-0 flex-1 overflow-y-auto px-5 py-4",
              bodyClassName,
            )}
          >
            {children}
          </div>
          {footer ? (
            <div className="border-line bg-subtle/60 flex flex-wrap items-center justify-end gap-2 border-t px-5 py-3.5">
              {footer}
            </div>
          ) : null}
        </BaseDialog.Popup>
      </BaseDialog.Portal>
    </BaseDialog.Root>
  );
}
