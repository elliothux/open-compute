import { cn } from "./cn";

export function LoadingState({
  rows = 4,
  className,
}: {
  rows?: number;
  className?: string;
}) {
  return (
    <div
      aria-busy="true"
      aria-label="Loading"
      className={cn("grid gap-3", className)}
    >
      {Array.from({ length: rows }, (_, index) => (
        <div
          key={index}
          className="border-line bg-subtle/70 h-12 animate-pulse rounded-lg border"
        />
      ))}
    </div>
  );
}
