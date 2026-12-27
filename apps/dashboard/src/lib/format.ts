import { format, formatDistance, isValid, parseISO, toDate } from "date-fns";

export interface Clock {
  now(): number;
}

const systemClock: Clock = {
  now: () => Date.now(),
};

const BYTE_UNITS = ["B", "kB", "MB", "GB", "TB"] as const;
const DATE_FORMAT = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
const DATE_TIME_FORMAT = new Intl.DateTimeFormat(undefined, {
  dateStyle: "medium",
  timeStyle: "short",
});

function asDate(value: string | number | Date | null | undefined): Date | null {
  if (value === null || value === undefined || value === "") return null;
  const date = value instanceof Date ? value : new Date(value);
  return Number.isFinite(date.getTime()) ? date : null;
}

function epochDate(epochMs: number): Date | null {
  if (!Number.isFinite(epochMs)) return null;
  const value = toDate(epochMs);
  return isValid(value) ? value : null;
}

export function formatBytes(value: number | undefined | null): string {
  if (value === undefined || value === null || !Number.isFinite(value)) {
    return "—";
  }
  const bytes = Math.max(0, value);
  const unit = Math.min(
    Math.floor(Math.log(Math.max(bytes, 1)) / Math.log(1024)),
    BYTE_UNITS.length - 1,
  );
  const amount = bytes / 1024 ** unit;
  return `${unit === 0 ? amount.toFixed(0) : amount.toFixed(1)} ${BYTE_UNITS[unit]}`;
}

export function formatDate(
  value: string | number | Date | null | undefined,
): string {
  const date = asDate(value);
  return date ? DATE_FORMAT.format(date) : "—";
}

export function formatDateTime(
  value: string | number | Date | null | undefined,
): string {
  const date = asDate(value);
  return date ? DATE_TIME_FORMAT.format(date) : "—";
}

export function formatTimestamp(epochMs: number | undefined | null): string {
  if (epochMs === undefined || epochMs === null) return "—";
  const value = epochDate(epochMs);
  return value === null ? "—" : format(value, "MMM d, yyyy HH:mm:ss");
}

export function formatRelative(
  epochMs: number | undefined | null,
  clock: Clock = systemClock,
): string {
  if (epochMs === undefined || epochMs === null) return "—";
  const value = epochDate(epochMs);
  const now = epochDate(clock.now());
  return value === null || now === null
    ? "—"
    : formatDistance(value, now, { addSuffix: true });
}

export function normalizeRfc3339(value: string | number): string | null {
  const parsed = typeof value === "number" ? epochDate(value) : parseISO(value);
  return parsed === null || !isValid(parsed) ? null : parsed.toISOString();
}

export function currentEpochMs(clock: Clock = systemClock): number {
  return clock.now();
}

export function shortId(id: string, head = 8, tail = 6): string {
  if (id.length <= head + tail + 1) return id;
  return `${id.slice(0, head)}…${id.slice(-tail)}`;
}

/** Latest compatibility date that workerd can accept on the current UTC day. */
export function latestCompatibilityDate(
  binaryMaximum: string,
  today = new Date().toISOString().slice(0, 10),
): string {
  return binaryMaximum < today ? binaryMaximum : today;
}

/** Extract page-based pagination metadata from a v4 list envelope safely. */
export function readPaginationInfo(
  response: unknown,
  fallbackCount: number,
): { totalPages: number; totalCount: number } {
  const info =
    response !== null &&
    typeof response === "object" &&
    "result_info" in response &&
    response.result_info !== null &&
    typeof response.result_info === "object"
      ? (response.result_info as Record<string, unknown>)
      : null;
  const totalPages =
    typeof info?.total_pages === "number" &&
    Number.isFinite(info.total_pages) &&
    info.total_pages >= 1
      ? Math.floor(info.total_pages)
      : 1;
  const totalCount =
    typeof info?.total_count === "number" && Number.isFinite(info.total_count)
      ? Math.floor(info.total_count)
      : fallbackCount;
  return { totalPages, totalCount };
}

/** Extract cursor pagination metadata from a v4 list envelope safely. */
export function readCursorInfo(response: unknown): {
  cursor: string | undefined;
  totalCount: number | undefined;
} {
  const info =
    response !== null &&
    typeof response === "object" &&
    "result_info" in response &&
    response.result_info !== null &&
    typeof response.result_info === "object"
      ? (response.result_info as Record<string, unknown>)
      : null;
  const cursor =
    typeof info?.cursor === "string" && info.cursor.length > 0
      ? info.cursor
      : undefined;
  const totalCount =
    typeof info?.total_count === "number" && Number.isFinite(info.total_count)
      ? Math.floor(info.total_count)
      : undefined;
  return { cursor, totalCount };
}
