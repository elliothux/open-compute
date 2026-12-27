import { Select as BaseSelect } from "@base-ui/react/select";
import { IconCheck, IconChevronDown } from "@tabler/icons-react";
import { useId } from "react";
import { cn } from "./cn";

interface SelectOption {
  label: string;
  value: string;
  disabled?: boolean;
}

export interface SelectProps {
  id?: string;
  label?: string;
  "aria-label"?: string;
  description?: string;
  error?: string;
  placeholder?: string;
  value: string;
  options: readonly SelectOption[];
  disabled?: boolean;
  className?: string;
  onValueChange: (value: string) => void;
}

export function Select({
  id,
  label,
  "aria-label": ariaLabel,
  description,
  error,
  placeholder = "Select an option",
  value,
  options,
  disabled = false,
  className,
  onValueChange,
}: SelectProps) {
  const generatedId = useId();
  const labelId = `${id ?? generatedId}-label`;
  const selected = options.find((option) => option.value === value);

  return (
    <div className={cn("grid min-w-0 gap-1.5", className)}>
      {label ? (
        <span id={labelId} className="text-fg text-sm font-medium">
          {label}
        </span>
      ) : null}
      <BaseSelect.Root
        value={value}
        disabled={disabled}
        onValueChange={(next) => {
          onValueChange(typeof next === "string" ? next : "");
        }}
      >
        <BaseSelect.Trigger
          id={id}
          aria-label={ariaLabel}
          aria-labelledby={label && !ariaLabel ? labelId : undefined}
          className={cn(
            "bg-surface text-fg hover:bg-subtle/50 focus-visible:border-accent focus-visible:ring-accent/25 flex h-9 w-full min-w-0 cursor-pointer items-center justify-between gap-2 rounded-lg border px-3 text-left text-sm transition-colors focus-visible:ring-2 focus-visible:outline-none disabled:cursor-not-allowed disabled:opacity-50",
            error ? "border-danger" : "border-line-strong",
          )}
        >
          <span
            className={cn(
              "min-w-0 flex-1 truncate",
              !selected && "text-fg-muted",
            )}
          >
            {selected ? selected.label : placeholder}
          </span>
          <BaseSelect.Icon className="text-fg-muted shrink-0">
            <IconChevronDown size={15} />
          </BaseSelect.Icon>
        </BaseSelect.Trigger>
        <BaseSelect.Portal>
          <BaseSelect.Positioner
            sideOffset={4}
            alignItemWithTrigger={false}
            className="z-[60]"
          >
            <BaseSelect.Popup className="border-line bg-elevated max-h-64 min-w-[var(--anchor-width)] overflow-y-auto rounded-lg border p-1 shadow-lg outline-none">
              <BaseSelect.List>
                {options.map((option) => (
                  <BaseSelect.Item
                    key={option.value}
                    value={option.value}
                    {...(option.disabled ? { disabled: true } : {})}
                    className="text-fg data-[highlighted]:bg-subtle flex cursor-pointer items-center justify-between gap-2 rounded-md px-2.5 py-2 text-sm outline-none data-[disabled]:cursor-not-allowed data-[disabled]:opacity-50 data-[selected]:font-medium"
                  >
                    <BaseSelect.ItemText className="min-w-0 flex-1 truncate">
                      {option.label}
                    </BaseSelect.ItemText>
                    <BaseSelect.ItemIndicator className="text-accent shrink-0">
                      <IconCheck size={14} />
                    </BaseSelect.ItemIndicator>
                  </BaseSelect.Item>
                ))}
              </BaseSelect.List>
            </BaseSelect.Popup>
          </BaseSelect.Positioner>
        </BaseSelect.Portal>
      </BaseSelect.Root>
      {description && !error ? (
        <span className="text-fg-muted text-xs">{description}</span>
      ) : null}
      {error ? (
        <span role="alert" className="text-danger text-xs">
          {error}
        </span>
      ) : null}
    </div>
  );
}
