import {
  IconAlertCircle,
  IconAlertTriangle,
  IconCircleCheck,
  IconInfoCircle,
  IconX,
} from "@tabler/icons-react";
import { dismissToast, useToasts, type ToastTone } from "../../lib/toast-store";
import { cn } from "./cn";

const toneStyles: Record<ToastTone, string> = {
  info: "border-info/30 bg-elevated text-fg",
  success: "border-success/30 bg-elevated text-fg",
  warning: "border-warning/30 bg-elevated text-fg",
  danger: "border-danger/40 bg-elevated text-fg",
};

const iconMap: Record<ToastTone, typeof IconInfoCircle> = {
  info: IconInfoCircle,
  success: IconCircleCheck,
  warning: IconAlertTriangle,
  danger: IconAlertCircle,
};

const iconColor: Record<ToastTone, string> = {
  info: "text-info",
  success: "text-success",
  warning: "text-warning",
  danger: "text-danger",
};

export function ToastViewport() {
  const items = useToasts();
  if (items.length === 0) return null;

  return (
    <div
      aria-live="polite"
      aria-label="Notifications"
      className="pointer-events-none fixed right-4 bottom-4 z-[70] flex w-full max-w-sm flex-col gap-2"
    >
      {items.map((item) => {
        const Icon = iconMap[item.tone];
        return (
          <div
            key={item.id}
            role={item.tone === "danger" ? "alert" : "status"}
            className={cn(
              "pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-3 shadow-lg",
              toneStyles[item.tone],
            )}
          >
            <Icon
              size={18}
              className={cn("mt-0.5 shrink-0", iconColor[item.tone])}
              aria-hidden="true"
            />
            <div className="min-w-0 flex-1">
              <div className="text-fg text-sm font-medium">{item.title}</div>
              {item.description ? (
                <div className="text-fg-muted mt-0.5 text-xs">
                  {item.description}
                </div>
              ) : null}
            </div>
            <button
              type="button"
              aria-label="Dismiss notification"
              onClick={() => dismissToast(item.id)}
              className="text-fg-muted hover:bg-subtle hover:text-fg rounded p-0.5"
            >
              <IconX size={14} />
            </button>
          </div>
        );
      })}
    </div>
  );
}
