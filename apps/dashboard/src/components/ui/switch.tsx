import { Switch as BaseSwitch } from "@base-ui/react/switch";
import { cn } from "./cn";

export function Switch({
  checked,
  disabled = false,
  "aria-label": ariaLabel,
  onCheckedChange,
  className,
}: {
  checked: boolean;
  disabled?: boolean;
  "aria-label": string;
  onCheckedChange: (checked: boolean) => void;
  className?: string;
}) {
  return (
    <BaseSwitch.Root
      checked={checked}
      disabled={disabled}
      aria-label={ariaLabel}
      onCheckedChange={onCheckedChange}
      className={cn(
        "focus-visible:outline-accent relative inline-flex h-6 w-11 shrink-0 cursor-pointer items-center rounded-full border border-transparent transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 disabled:cursor-not-allowed disabled:opacity-50",
        checked ? "bg-accent" : "bg-line-strong",
        className,
      )}
    >
      <BaseSwitch.Thumb
        className={cn(
          "pointer-events-none block size-4.5 rounded-full bg-white shadow-xs transition-transform",
          checked ? "translate-x-5.5" : "translate-x-0.5",
        )}
      />
    </BaseSwitch.Root>
  );
}
