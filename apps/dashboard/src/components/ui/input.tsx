import { IconSearch, IconX } from "@tabler/icons-react";
import {
  useId,
  type InputHTMLAttributes,
  type TextareaHTMLAttributes,
} from "react";
import { cn } from "./cn";

export interface InputProps extends InputHTMLAttributes<HTMLInputElement> {
  label?: string | undefined;
  description?: string | undefined;
  error?: string | undefined;
}

export function Input({
  id,
  label,
  description,
  error,
  className,
  ...props
}: InputProps) {
  const generatedId = useId();
  const inputId = id ?? generatedId;
  return (
    <div className="grid min-w-0 gap-1.5">
      {label ? (
        <label htmlFor={inputId} className="text-fg text-sm font-medium">
          {label}
        </label>
      ) : null}
      <input
        id={inputId}
        aria-invalid={error ? true : undefined}
        className={cn(
          "bg-surface text-fg placeholder:text-fg-muted focus:border-accent focus:ring-accent/25 h-9 w-full min-w-0 rounded-lg border px-3 text-sm focus:ring-2 focus:outline-none disabled:cursor-not-allowed disabled:opacity-50",
          error ? "border-danger" : "border-line-strong",
          className,
        )}
        {...props}
      />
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

export interface TextareaProps extends TextareaHTMLAttributes<HTMLTextAreaElement> {
  label?: string | undefined;
  description?: string | undefined;
  error?: string | undefined;
}

export function Textarea({
  id,
  label,
  description,
  error,
  className,
  ...props
}: TextareaProps) {
  const generatedId = useId();
  const areaId = id ?? generatedId;
  return (
    <div className="grid min-w-0 gap-1.5">
      {label ? (
        <label htmlFor={areaId} className="text-fg text-sm font-medium">
          {label}
        </label>
      ) : null}
      <textarea
        id={areaId}
        aria-invalid={error ? true : undefined}
        className={cn(
          "bg-surface text-fg placeholder:text-fg-muted focus:border-accent focus:ring-accent/25 min-h-24 w-full min-w-0 rounded-lg border px-3 py-2 text-sm focus:ring-2 focus:outline-none disabled:cursor-not-allowed disabled:opacity-50",
          error ? "border-danger" : "border-line-strong",
          className,
        )}
        {...props}
      />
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

export interface SearchInputProps extends Omit<
  InputHTMLAttributes<HTMLInputElement>,
  "type" | "onChange"
> {
  value: string;
  onChange: (value: string) => void;
}

export function SearchInput({
  value,
  onChange,
  placeholder = "Search",
  className,
  ...props
}: SearchInputProps) {
  return (
    <div className={cn("relative flex min-w-0 items-center", className)}>
      <IconSearch
        size={15}
        aria-hidden="true"
        className="text-fg-muted pointer-events-none absolute left-2.5"
      />
      <input
        type="text"
        value={value}
        placeholder={placeholder}
        onChange={(event) => onChange(event.target.value)}
        className="border-line-strong bg-surface text-fg placeholder:text-fg-muted focus:border-accent focus:ring-accent/25 h-9 w-full min-w-0 rounded-lg border pr-8 pl-8 text-sm focus:ring-2 focus:outline-none"
        {...props}
      />
      {value ? (
        <button
          type="button"
          aria-label="Clear search"
          onClick={() => onChange("")}
          className="text-fg-muted hover:bg-subtle hover:text-fg absolute right-2 rounded p-0.5"
        >
          <IconX size={14} />
        </button>
      ) : null}
    </div>
  );
}
