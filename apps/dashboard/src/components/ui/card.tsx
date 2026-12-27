import type { HTMLAttributes, ReactNode } from "react";
import { cn } from "./cn";

export function Card({ className, ...props }: HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        "border-line bg-surface rounded-xl border shadow-xs",
        className,
      )}
      {...props}
    />
  );
}

export function CardHeader({
  className,
  ...props
}: HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        "border-line flex flex-wrap items-center justify-between gap-2 border-b px-4 py-3",
        className,
      )}
      {...props}
    />
  );
}

export function CardTitle({
  className,
  ...props
}: HTMLAttributes<HTMLHeadingElement>) {
  return (
    <h3 className={cn("text-fg text-sm font-semibold", className)} {...props} />
  );
}

export function CardDescription({
  className,
  ...props
}: HTMLAttributes<HTMLParagraphElement>) {
  return <p className={cn("text-fg-muted text-xs", className)} {...props} />;
}

export function CardContent({
  className,
  ...props
}: HTMLAttributes<HTMLDivElement>) {
  return <div className={cn("p-4", className)} {...props} />;
}

export function CardFooter({
  className,
  ...props
}: HTMLAttributes<HTMLDivElement>) {
  return (
    <div
      className={cn(
        "border-line bg-subtle/50 flex flex-wrap items-center justify-between gap-2 border-t px-4 py-3",
        className,
      )}
      {...props}
    />
  );
}

export function StatCard({
  label,
  value,
  detail,
  className,
}: {
  label: string;
  value: ReactNode;
  detail?: ReactNode;
  className?: string;
}) {
  return (
    <Card className={cn("px-4 py-3.5", className)}>
      <div className="text-fg-muted text-xs font-medium">{label}</div>
      <div className="text-fg mt-1 text-2xl font-semibold tracking-tight">
        {value}
      </div>
      {detail !== undefined ? (
        <div className="text-fg-muted mt-1 text-xs">{detail}</div>
      ) : null}
    </Card>
  );
}
