import { Tabs as BaseTabs } from "@base-ui/react/tabs";
import type { ReactNode } from "react";
import { cn } from "./cn";

export interface TabItem {
  value: string;
  label: string;
  badge?: ReactNode;
}

export function Tabs({
  items,
  value,
  onValueChange,
  className,
}: {
  items: readonly TabItem[];
  value: string;
  onValueChange: (value: string) => void;
  className?: string;
}) {
  return (
    <BaseTabs.Root
      value={value}
      onValueChange={(next) => {
        if (typeof next === "string") onValueChange(next);
      }}
      className={cn("w-full", className)}
    >
      <BaseTabs.List className="border-line flex items-center gap-1 overflow-x-auto border-b">
        {items.map((item) => (
          <BaseTabs.Tab
            key={item.value}
            value={item.value}
            className={cn(
              "focus-visible:ring-accent/30 relative inline-flex shrink-0 cursor-pointer items-center gap-2 border-b-2 px-3.5 py-2.5 text-sm font-medium whitespace-nowrap transition-colors outline-none focus-visible:rounded-t-md focus-visible:ring-2",
              item.value === value
                ? "border-accent text-fg"
                : "text-fg-muted hover:border-line-strong hover:text-fg border-transparent",
            )}
          >
            <span>{item.label}</span>
            {item.badge !== undefined ? item.badge : null}
          </BaseTabs.Tab>
        ))}
      </BaseTabs.List>
    </BaseTabs.Root>
  );
}
