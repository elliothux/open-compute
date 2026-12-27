export type ShellDialect = "posix" | "powershell";

export interface DeployParams {
  repo: string;
  ref: string;
  subdir: string;
  template: string;
  name: string;
}

export interface SavedInstance {
  id: string;
  label: string;
  url: string;
}

const INSTANCES_STORAGE_KEY = "open-compute.deploy.instances.v1";

export const DEFAULT_LOCAL_INSTANCE: SavedInstance = {
  id: "local-default",
  label: "Local ocd",
  url: "http://127.0.0.1:8787",
};

const CONTROL_CHAR_PATTERN = /[\u0000-\u001F\u007F]/;
const TEMPLATE_ID_PATTERN = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const WORKER_NAME_PATTERN = /^[a-z0-9][a-z0-9-]{0,62}$/;

/** Strip whitespace and reject control characters from untrusted query/form fields. */
function cleanText(raw: string | null | undefined, maxLength = 256): string {
  if (!raw) return "";
  const trimmed = raw.trim();
  if (trimmed.length === 0 || trimmed.length > maxLength) return "";
  if (CONTROL_CHAR_PATTERN.test(trimmed)) return "";
  return trimmed;
}

/** Validate a public HTTPS Git repository URL with no embedded credentials. */
export function validateRepoUrl(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: false, error: "Enter a public HTTPS Git repository URL." };
  }
  if (CONTROL_CHAR_PATTERN.test(trimmed) || /\s/.test(trimmed)) {
    return {
      ok: false,
      error: "Repository URL must not contain spaces or control characters.",
    };
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return { ok: false, error: "Repository URL must be a valid HTTPS URL." };
  }
  if (parsed.protocol !== "https:") {
    return {
      ok: false,
      error: "Only public https:// Git repository URLs are supported.",
    };
  }
  if (parsed.username || parsed.password) {
    return {
      ok: false,
      error: "Repository URL must not contain embedded credentials.",
    };
  }
  if (!parsed.hostname || parsed.pathname === "/") {
    return {
      ok: false,
      error: "Repository URL must include a host and repository path.",
    };
  }
  parsed.hash = "";
  parsed.search = "";
  return { ok: true, value: parsed.toString() };
}

/** Validate an optional Git ref (branch, tag, or commit OID) against option injection. */
export function validateGitRef(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: "" };
  if (trimmed.length > 200 || CONTROL_CHAR_PATTERN.test(trimmed)) {
    return { ok: false, error: "Git ref contains invalid characters." };
  }
  if (trimmed.startsWith("-") || /\s/.test(trimmed) || trimmed.includes("..")) {
    return {
      ok: false,
      error: "Git ref must not start with '-' or contain whitespace or '..'.",
    };
  }
  return { ok: true, value: trimmed };
}

/** Validate an optional relative repository subdirectory without path traversal. */
export function validateSubdir(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: "" };
  if (trimmed.length > 240 || CONTROL_CHAR_PATTERN.test(trimmed)) {
    return { ok: false, error: "Subdirectory contains invalid characters." };
  }
  if (
    trimmed.startsWith("/") ||
    trimmed.startsWith("-") ||
    trimmed.includes("\\")
  ) {
    return {
      ok: false,
      error:
        "Subdirectory must be a relative path using '/' without leading '/' or '-'.",
    };
  }
  const segments = trimmed.split("/").filter((segment) => segment.length > 0);
  if (
    segments.some(
      (segment) => segment === "." || segment === ".." || segment.includes(":"),
    )
  ) {
    return {
      ok: false,
      error: "Subdirectory must stay inside the repository root.",
    };
  }
  return { ok: true, value: segments.join("/") };
}

/** Validate an optional template ID. */
export function validateTemplateId(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: "" };
  if (!TEMPLATE_ID_PATTERN.test(trimmed)) {
    return {
      ok: false,
      error:
        "Template ID must use lowercase letters, digits, hyphens, or underscores.",
    };
  }
  return { ok: true, value: trimmed };
}

/** Validate an optional Worker script name override. */
export function validateWorkerName(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: "" };
  if (!WORKER_NAME_PATTERN.test(trimmed)) {
    return {
      ok: false,
      error: "Worker name must use lowercase letters, digits, and hyphens.",
    };
  }
  return { ok: true, value: trimmed };
}

/** Validate and normalize an operator instance base URL (never allows embedded credentials or query tokens). */
export function normalizeInstanceUrl(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: false, error: "Enter an open-compute instance URL." };
  }
  if (CONTROL_CHAR_PATTERN.test(trimmed) || /\s/.test(trimmed)) {
    return {
      ok: false,
      error: "Instance URL must not contain spaces or control characters.",
    };
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return {
      ok: false,
      error:
        "Instance URL must include http:// or https:// (for example http://127.0.0.1:8787).",
    };
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return {
      ok: false,
      error: "Instance URL must use http:// or https://.",
    };
  }
  if (parsed.username || parsed.password) {
    return {
      ok: false,
      error: "Instance URL must not include embedded credentials.",
    };
  }
  if (!parsed.hostname) {
    return { ok: false, error: "Instance URL must include a hostname." };
  }
  let pathname = parsed.pathname.replace(/\/+$/, "");
  if (pathname === "/operator" || pathname.startsWith("/operator/")) {
    pathname = "";
  }
  return { ok: true, value: `${parsed.origin}${pathname}` };
}

/** Extract only allowlisted deploy params from a query string (drops any token/auth parameters). */
export function parseDeploySearchParams(search: string): DeployParams {
  const params = new URLSearchParams(search);
  return {
    repo: cleanText(params.get("repo"), 512),
    ref: cleanText(params.get("ref"), 200),
    subdir: cleanText(params.get("subdir"), 240),
    template: cleanText(params.get("template"), 64),
    name: cleanText(params.get("name"), 64),
  };
}

/** Return true when both a Git repository URL and a template ID are supplied. */
export function hasConflictingSources(params: DeployParams): boolean {
  return params.repo.trim().length > 0 && params.template.trim().length > 0;
}

/** Build a Dashboard deep link `<instance>/operator/deploy?...` with zero tokens or auto-deploy flags. */
export function buildInstanceDeployUrl(
  instanceUrl: string,
  params: DeployParams,
): string | null {
  if (hasConflictingSources(params)) return null;
  const normalizedInstance = normalizeInstanceUrl(instanceUrl);
  if (!normalizedInstance.ok) return null;

  const query = new URLSearchParams();
  if (params.template.trim()) {
    const template = validateTemplateId(params.template);
    if (!template.ok) return null;
    query.set("template", template.value);
  }
  if (params.repo.trim()) {
    const repo = validateRepoUrl(params.repo);
    if (!repo.ok) return null;
    query.set("repo", repo.value);
  }
  if (!query.has("template") && !query.has("repo")) {
    return null;
  }

  const ref = validateGitRef(params.ref);
  if (!ref.ok) return null;
  if (ref.value) query.set("ref", ref.value);

  const subdir = validateSubdir(params.subdir);
  if (!subdir.ok) return null;
  if (subdir.value) query.set("subdir", subdir.value);

  const name = validateWorkerName(params.name);
  if (!name.ok) return null;
  if (name.value) query.set("name", name.value);

  const base = normalizedInstance.value.replace(/\/+$/, "");
  return `${base}/operator/deploy?${query.toString()}`;
}

const SAFE_UNQUOTED_POSIX = /^[A-Za-z0-9_./:@%+=,-]+$/;
const SAFE_UNQUOTED_POWERSHELL = /^[A-Za-z0-9_./:@+-]+$/;

/** Quote one CLI argument safely for POSIX shells or PowerShell. */
function quoteShellArg(value: string, dialect: ShellDialect): string {
  if (dialect === "powershell") {
    if (value.length > 0 && SAFE_UNQUOTED_POWERSHELL.test(value)) {
      return value;
    }
    return `'${value.replaceAll("'", "''")}'`;
  }
  if (value.length > 0 && SAFE_UNQUOTED_POSIX.test(value)) {
    return value;
  }
  return `'${value.replaceAll("'", "'\\''")}'`;
}

/** Build a shell-safe `ocd deploy` or `ocd templates deploy` CLI fallback command. */
export function buildCliDeployCommand(
  params: DeployParams,
  dialect: ShellDialect,
): string | null {
  if (hasConflictingSources(params)) return null;
  const q = (value: string) => quoteShellArg(value, dialect);
  const name = validateWorkerName(params.name);
  if (!name.ok) return null;

  if (params.template.trim() && !params.repo.trim()) {
    const template = validateTemplateId(params.template);
    if (!template.ok) return null;
    const args = ["ocd", "templates", "deploy", q(template.value)];
    if (name.value) {
      args.push("--name", q(name.value));
    }
    return args.join(" ");
  }

  const repo = validateRepoUrl(params.repo);
  if (!repo.ok) return null;
  const ref = validateGitRef(params.ref);
  if (!ref.ok) return null;
  const subdir = validateSubdir(params.subdir);
  if (!subdir.ok) return null;

  const args = ["ocd", "deploy", q(repo.value)];
  if (ref.value) {
    args.push("--ref", q(ref.value));
  }
  if (subdir.value) {
    args.push("--subdir", q(subdir.value));
  }
  if (name.value) {
    args.push("--name", q(name.value));
  }
  return args.join(" ");
}

/** Build a canonical shareable https://open-compute.dev/deploy/ URL for README badges. */
export function buildShareableDeployLink(params: DeployParams): string | null {
  if (hasConflictingSources(params)) return null;
  const query = new URLSearchParams();
  if (params.template.trim()) {
    const template = validateTemplateId(params.template);
    if (!template.ok) return null;
    query.set("template", template.value);
  }
  if (params.repo.trim()) {
    const repo = validateRepoUrl(params.repo);
    if (!repo.ok) return null;
    query.set("repo", repo.value);
  }
  if (!query.has("template") && !query.has("repo")) return null;

  const ref = validateGitRef(params.ref);
  if (!ref.ok) return null;
  if (ref.value) query.set("ref", ref.value);

  const subdir = validateSubdir(params.subdir);
  if (!subdir.ok) return null;
  if (subdir.value) query.set("subdir", subdir.value);

  const name = validateWorkerName(params.name);
  if (!name.ok) return null;
  if (name.value) query.set("name", name.value);

  return `https://open-compute.dev/deploy/?${query.toString()}`;
}

/** Read browser-local saved ocd instances (website-only storage; never sent to a remote server). */
export function readSavedInstances(): SavedInstance[] {
  if (typeof window === "undefined") return [DEFAULT_LOCAL_INSTANCE];
  try {
    const raw = window.localStorage.getItem(INSTANCES_STORAGE_KEY);
    if (!raw) return [DEFAULT_LOCAL_INSTANCE];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [DEFAULT_LOCAL_INSTANCE];
    const seen = new Set<string>();
    const valid: SavedInstance[] = [];
    for (const item of parsed) {
      if (item === null || typeof item !== "object") continue;
      const record = item as Record<string, unknown>;
      if (typeof record.url !== "string") continue;
      const normalized = normalizeInstanceUrl(record.url);
      if (!normalized.ok || seen.has(normalized.value)) continue;
      seen.add(normalized.value);
      const label =
        typeof record.label === "string" && record.label.trim().length > 0
          ? record.label.trim().slice(0, 64)
          : new URL(normalized.value).host;
      const id =
        typeof record.id === "string" && record.id.trim().length > 0
          ? record.id.trim().slice(0, 64)
          : normalized.value;
      valid.push({ id, label, url: normalized.value });
    }
    return valid.length > 0 ? valid : [DEFAULT_LOCAL_INSTANCE];
  } catch {
    return [DEFAULT_LOCAL_INSTANCE];
  }
}

/** Persist browser-local saved ocd instances. */
export function writeSavedInstances(instances: readonly SavedInstance[]): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(
      INSTANCES_STORAGE_KEY,
      JSON.stringify(instances),
    );
  } catch {
    // Ignore storage quota or private-mode write failures cleanly.
  }
}
