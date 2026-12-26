import { IconRefresh, IconX } from "@tabler/icons-react";
import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";
import { createPortal } from "react-dom";
import { formatBytes } from "../../lib/format";
import { formatApiError } from "../../lib/management-client";
import { BrandLogo } from "../brand-logo";
import { Alert } from "./alert";
import { Button } from "./button";
import { Card } from "./card";
import { cn } from "./cn";
import { SearchInput } from "./input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "./table";

export function PageHeader({
  title,
  description,
  actions,
  className,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        "mb-6 flex flex-wrap items-start justify-between gap-4",
        className,
      )}
    >
      <div className="min-w-0 space-y-1">
        <h1 className="text-fg text-2xl font-semibold tracking-tight">
          {title}
        </h1>
        {description ? (
          <p className="text-fg-muted text-sm">{description}</p>
        ) : null}
      </div>
      {actions ? (
        <div className="flex flex-wrap items-center gap-2">{actions}</div>
      ) : null}
    </div>
  );
}

export function Section({
  title,
  description,
  actions,
  children,
  className,
}: {
  title: string;
  description?: string;
  actions?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <section className={cn("grid gap-3", className)}>
      <div className="flex flex-wrap items-end justify-between gap-2">
        <div className="min-w-0">
          <h2 className="text-fg text-base font-semibold">{title}</h2>
          {description ? (
            <p className="text-fg-muted mt-0.5 text-xs">{description}</p>
          ) : null}
        </div>
        {actions ? (
          <div className="flex items-center gap-2">{actions}</div>
        ) : null}
      </div>
      {children}
    </section>
  );
}

export function CatalogToolbar({
  value,
  onChange,
  onRefresh,
  refreshing = false,
  placeholder = "Search",
  actions,
}: {
  value: string;
  onChange: (value: string) => void;
  onRefresh?: () => void;
  refreshing?: boolean;
  placeholder?: string;
  actions?: ReactNode;
}) {
  return (
    <div className="mb-4 flex flex-wrap items-center gap-2">
      <SearchInput
        value={value}
        onChange={onChange}
        placeholder={placeholder}
        aria-label={placeholder}
        className="min-w-48 flex-1"
      />
      {onRefresh ? (
        <Button variant="secondary" disabled={refreshing} onClick={onRefresh}>
          <IconRefresh size={15} className={cn(refreshing && "animate-spin")} />
          Refresh
        </Button>
      ) : null}
      {actions}
    </div>
  );
}

export function EmptyState({
  icon,
  title,
  description,
  action,
  className,
}: {
  icon?: ReactNode;
  title: string;
  description?: string;
  action?: ReactNode;
  className?: string;
}) {
  return (
    <Card
      className={cn(
        "flex flex-col items-center justify-center gap-2.5 px-6 py-12 text-center",
        className,
      )}
    >
      {icon ? <div className="text-fg-muted">{icon}</div> : null}
      <h3 className="text-fg text-base font-semibold">{title}</h3>
      {description ? (
        <p className="text-fg-muted max-w-md text-sm">{description}</p>
      ) : null}
      {action ? <div className="mt-2">{action}</div> : null}
    </Card>
  );
}

export function ErrorState({
  error,
  title = "Unable to load resource",
  onRetry,
}: {
  error: unknown;
  title?: string;
  onRetry?: () => void;
}) {
  return (
    <Alert tone="danger" title={title}>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <span>{formatApiError(error, "Unable to load data.")}</span>
        {onRetry ? (
          <Button variant="secondary" size="sm" onClick={onRetry}>
            Retry
          </Button>
        ) : null}
      </div>
    </Alert>
  );
}

export function DefinitionList({
  items,
  className,
}: {
  items: readonly { label: string; value: ReactNode }[];
  className?: string;
}) {
  return (
    <dl
      className={cn(
        "grid gap-x-6 gap-y-3 sm:grid-cols-2 lg:grid-cols-3",
        className,
      )}
    >
      {items.map((item) => (
        <div key={item.label} className="min-w-0 space-y-0.5">
          <dt className="text-fg-muted text-xs font-medium">{item.label}</dt>
          <dd className="text-fg text-sm font-medium break-words">
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

export interface BackupRow {
  id: string;
  state: string;
  size?: number;
  created_on: string;
}

export function BackupTable({
  backups,
  onRestore,
  restoringId,
}: {
  backups: readonly BackupRow[];
  onRestore: (backupId: string) => void;
  restoringId?: string | null;
}) {
  return (
    <Card className="overflow-hidden">
      <Table className="min-w-xl">
        <TableHeader>
          <TableRow>
            <TableHead>Backup</TableHead>
            <TableHead>State</TableHead>
            <TableHead>Size</TableHead>
            <TableHead>Created</TableHead>
            <TableHead className="w-28 text-right">
              <span className="sr-only">Actions</span>
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {backups.map((backup) => (
            <TableRow key={backup.id}>
              <TableCell className="font-mono text-xs">{backup.id}</TableCell>
              <TableCell>{backup.state}</TableCell>
              <TableCell>{formatBytes(backup.size)}</TableCell>
              <TableCell>
                {new Date(backup.created_on).toLocaleString()}
              </TableCell>
              <TableCell className="text-right">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={restoringId === backup.id}
                  onClick={() => onRestore(backup.id)}
                >
                  {restoringId === backup.id ? "Restoring…" : "Restore"}
                </Button>
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </Card>
  );
}

export function CreateStepper({
  title,
  steps,
  current,
  onClose,
  children,
}: {
  title: string;
  steps: readonly string[];
  current: number;
  onClose: () => void;
  children: ReactNode;
}) {
  const content = (
    <div className="bg-canvas fixed inset-0 z-50 overflow-y-auto">
      <header className="border-line bg-surface flex h-15 items-center justify-between border-b px-5">
        <Link
          to="/"
          aria-label="Account home"
          className="text-fg flex items-center gap-2 font-semibold"
        >
          <BrandLogo variant="mark" className="size-7" />
          <span>open-compute</span>
        </Link>
        <Button
          variant="ghost"
          size="icon"
          aria-label="Close"
          onClick={onClose}
        >
          <IconX size={18} />
        </Button>
      </header>
      <main className="mx-auto grid max-w-6xl content-start gap-6 px-5 py-8 md:grid-cols-4 md:gap-8 md:px-8 md:py-12">
        <div className="border-line order-1 md:border-r md:border-dotted md:pr-6">
          <h1 className="text-fg text-lg font-semibold">{title}</h1>
        </div>
        <div className="order-3 min-w-0 md:order-2 md:col-span-2">
          {children}
        </div>
        <aside
          className="border-line order-2 md:order-3 md:border-l md:border-dotted md:pl-6"
          aria-label="Create progress"
        >
          <ol className="grid gap-2.5 text-sm">
            {steps.map((step, index) => (
              <li
                key={step}
                className={cn(
                  "flex items-center gap-2",
                  index === current ? "text-fg font-semibold" : "text-fg-muted",
                )}
              >
                <span
                  aria-hidden="true"
                  className={cn(
                    "size-2 rounded-full",
                    index === current ? "bg-accent" : "bg-line-strong",
                  )}
                />
                <span>{step}</span>
              </li>
            ))}
          </ol>
        </aside>
      </main>
    </div>
  );

  if (typeof document === "undefined") return content;
  return createPortal(content, document.body);
}
