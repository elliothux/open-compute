import { useTheme } from "../lib/theme-store";
import { cn } from "./ui/cn";

export function BrandLogo({
  variant = "wordmark",
  className,
}: {
  variant?: "wordmark" | "mark";
  className?: string;
}) {
  const { resolved } = useTheme();
  const tone = resolved === "dark" ? "white" : "black";
  const base = `${import.meta.env.BASE_URL}brand`;

  if (variant === "wordmark") {
    return (
      <span className={cn("inline-flex items-center gap-2.5", className)}>
        <img
          src={`${base}/logo-${tone}.svg`}
          alt=""
          className="size-7 shrink-0"
          draggable={false}
        />
        <img
          src={`${base}/logo-text-${tone}.svg`}
          alt="open-compute"
          className="h-7 w-auto"
          draggable={false}
        />
      </span>
    );
  }

  return (
    <img
      src={`${base}/logo-${tone}.svg`}
      alt="open-compute"
      className={className ?? "size-7"}
      draggable={false}
    />
  );
}
