import {
  IconAlertTriangle,
  IconArrowUpRight,
  IconCheck,
  IconGitBranch,
  IconGitCommit,
  IconKey,
  IconLoader2,
  IconPlayerStop,
  IconRefresh,
  IconRocket,
  IconTemplate,
  IconTerminal2,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useMemo, useState, type FormEvent } from "react";
import { Alert } from "../components/ui/alert";
import { Badge, type BadgeTone } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "../components/ui/card";
import { CodeViewer } from "../components/ui/code-viewer";
import { CopyButton } from "../components/ui/copy-button";
import {
  DefinitionList,
  EmptyState,
  ErrorState,
  PageHeader,
  Section,
} from "../components/ui/empty-state";
import { Input } from "../components/ui/input";
import { Select } from "../components/ui/select";
import { LoadingState } from "../components/ui/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { formatTimestamp, shortId } from "../lib/format";
import { createV4HttpError } from "../lib/management-client";
import {
  createAuthHeaders,
  getInstanceGeneration,
  isCurrentInstanceGeneration,
  notifyUnauthorized,
  sanitizeSafeDeployRepoUrl,
  useAuth,
} from "../lib/operator-auth";
import { queryKeys } from "../lib/query-keys";
import { useMutationFeedback } from "../lib/toast-store";

export type DeployBuildMode = "direct_upload" | "local_build" | "broker_build";
type DeployPlanBuildModeInput = "auto" | DeployBuildMode;
type DeployExecuteBuildModeInput = "auto" | "direct_upload" | "broker_build";

interface DeployPlanBinding {
  name: string;
  kind: string;
  resource_name: string;
  action: "reuse" | "create";
  existing_id: string | null;
  resolved: boolean;
}

interface DeployPlanD1Migration {
  database_name: string;
  binding_name: string;
  migration_files: string[];
  has_existing_data: boolean;
  restore_point_warning: string;
}

interface DeployPlanCapabilityBlocker {
  code: string;
  capability: string;
  message: string;
  remediation: string;
}

export interface DeployPlan {
  schema_version: number;
  instance_id: string;
  source_url: string;
  git_ref: string;
  commit_oid: string;
  subdir: string;
  template_id: string | null;
  script_name: string;
  language:
    "javascript" | "typescript" | "rust" | "python" | "assets_only" | "unknown";
  build_mode: DeployBuildMode;
  broker_available: boolean;
  can_execute_on_server: boolean;
  cli_command: string;
  bindings: DeployPlanBinding[];
  secret_names: string[];
  unresolved_fields: string[];
  d1_migrations: DeployPlanD1Migration[];
  required_capabilities: string[];
  capability_blockers: DeployPlanCapabilityBlocker[];
  warnings: string[];
}

interface DeployCreatedResource {
  kind: string;
  name: string;
  id: string;
}

export interface DeployExecuteResult {
  operation_id: string;
  state: "planned" | "building" | "publishing" | "succeeded" | "failed";
  script_name: string;
  worker_id: string | null;
  version_id: string | null;
  deployment_id: string | null;
  commit_oid: string;
  subdir: string;
  build_mode: DeployBuildMode;
  build_uuid: string | null;
  url: string | null;
  artifact_remote_url: string | null;
  created_resources: DeployCreatedResource[];
  warnings: string[];
}

export interface DeployOperationSummary {
  operation_id: string;
  source_url: string;
  commit_oid: string;
  subdir: string;
  script_name: string;
  state: string;
  version_id: string | null;
  error_code: string | null;
  created_resources: DeployCreatedResource[];
  created_at_ms: number;
  updated_at_ms: number;
}

export interface BuildJobSummary {
  build_uuid: string;
  status: string;
  commit_oid?: string | null;
  branch?: string | null;
  version_id?: string | null;
  preview_route_id?: string | null;
  error_code?: string | null;
}

export interface BuildLogsResponse {
  build_uuid: string;
  status: string;
  lines: string[];
  truncated: boolean;
}

export interface DeployPlanRequestBody {
  source_url?: string;
  git_ref?: string;
  subdir?: string;
  script_name?: string;
  template_id?: string;
  build_mode?: DeployPlanBuildModeInput;
}

export interface DeployExecuteRequestBody {
  source_url?: string;
  git_ref?: string;
  commit_oid?: string;
  subdir?: string;
  script_name?: string;
  template_id?: string;
  build_mode?: DeployExecuteBuildModeInput;
  secrets?: Record<string, string>;
  operation_id?: string;
  acknowledge_d1_migrations?: boolean;
}

export interface DeploySearchParams {
  repo?: string | undefined;
  ref?: string | undefined;
  subdir?: string | undefined;
  template?: string | undefined;
  name?: string | undefined;
  operation?: string | undefined;
  build?: string | undefined;
  mode?: DeployPlanBuildModeInput | undefined;
}

const VALID_BUILD_MODE_INPUTS = new Set<DeployPlanBuildModeInput>([
  "auto",
  "direct_upload",
  "local_build",
  "broker_build",
]);

function readCleanBuildMode(
  raw: unknown,
): DeployPlanBuildModeInput | undefined {
  if (
    typeof raw === "string" &&
    VALID_BUILD_MODE_INPUTS.has(raw as DeployPlanBuildModeInput)
  ) {
    return raw as DeployPlanBuildModeInput;
  }
  return undefined;
}

interface CloudflareV4Envelope<T> {
  success: boolean;
  errors?: Array<{ code?: number; message?: string }>;
  result?: T;
}

const CONTROL_CHAR_PATTERN = /[\u0000-\u001F\u007F]/;
const SAFE_UNQUOTED_POSIX = /^[A-Za-z0-9_./:@%+=,-]+$/;
const ACTIVE_STATES = new Set([
  "planned",
  "queued",
  "initializing",
  "running",
  "building",
  "publishing",
]);

function readCleanSearchParam(
  raw: unknown,
  maxLength = 512,
): string | undefined {
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  if (
    trimmed.length === 0 ||
    trimmed.length > maxLength ||
    CONTROL_CHAR_PATTERN.test(trimmed)
  ) {
    return undefined;
  }
  return trimmed;
}

/** Validate and strip any unsafe or non-allowlisted deploy search parameters. */
export function sanitizeDeploySearch(
  search: Record<string, unknown>,
): DeploySearchParams {
  const result: DeploySearchParams = {};
  const rawRepo = readCleanSearchParam(search.repo, 512);
  const repo = rawRepo
    ? (sanitizeSafeDeployRepoUrl(rawRepo) ?? undefined)
    : undefined;
  const ref = readCleanSearchParam(search.ref, 200);
  const subdir = readCleanSearchParam(search.subdir, 240);
  const template = readCleanSearchParam(search.template, 64);
  const name = readCleanSearchParam(search.name, 64);
  const operation = readCleanSearchParam(search.operation, 128);
  const build = readCleanSearchParam(search.build, 128);
  const mode = readCleanBuildMode(search.mode);
  if (repo) result.repo = repo;
  if (ref) result.ref = ref;
  if (subdir) result.subdir = subdir;
  if (template) result.template = template;
  if (name) result.name = name;
  if (operation) result.operation = operation;
  if (build) result.build = build;
  if (mode && mode !== "auto") result.mode = mode;
  return result;
}

/** Quote a single POSIX shell argument safely for CLI fallback copy blocks. */
export function quotePosixArg(value: string): string {
  if (value.length > 0 && SAFE_UNQUOTED_POSIX.test(value)) {
    return value;
  }
  return `'${value.replaceAll("'", "'\\''")}'`;
}

/** Build a shell-safe fallback `ocd deploy` / `ocd templates deploy` command when server execution is unavailable. */
export function buildFallbackCliCommand(input: {
  cliCommand?: string | null;
  sourceUrl?: string | null;
  gitRef?: string | null;
  subdir?: string | null;
  scriptName?: string | null;
  templateId?: string | null;
}): string {
  if (input.cliCommand && input.cliCommand.trim().length > 0) {
    return input.cliCommand.trim();
  }
  const templateId = input.templateId?.trim() ?? "";
  const sourceUrl = input.sourceUrl?.trim() ?? "";
  const gitRef = input.gitRef?.trim() ?? "";
  const subdir = input.subdir?.trim() ?? "";
  const scriptName = input.scriptName?.trim() ?? "";

  if (templateId && !sourceUrl) {
    const parts = ["ocd", "templates", "deploy", quotePosixArg(templateId)];
    if (scriptName) parts.push("--name", quotePosixArg(scriptName));
    return parts.join(" ");
  }

  const parts = ["ocd", "deploy", quotePosixArg(sourceUrl || "<git-repo-url>")];
  if (gitRef) parts.push("--ref", quotePosixArg(gitRef));
  if (subdir) parts.push("--subdir", quotePosixArg(subdir));
  if (scriptName) parts.push("--name", quotePosixArg(scriptName));
  return parts.join(" ");
}

/** Check whether a DeployPlan can run directly on the server without blockers or missing D1 acknowledgment. */
export function evaluateDeployReadiness(
  plan: DeployPlan,
  acknowledgeD1Migrations: boolean,
): { ready: boolean; reason: string | null } {
  if (plan.capability_blockers.length > 0) {
    return {
      ready: false,
      reason:
        plan.capability_blockers[0]?.message ??
        "Instance capability blockers must be resolved before deploying.",
    };
  }
  if (!plan.can_execute_on_server || plan.build_mode === "local_build") {
    return {
      ready: false,
      reason: plan.broker_available
        ? "This project requires local CLI execution."
        : "Container Broker is unavailable for server builds. Run the shell-safe ocd deploy command locally instead.",
    };
  }
  if (plan.d1_migrations.length > 0 && !acknowledgeD1Migrations) {
    return {
      ready: false,
      reason:
        "Acknowledge the D1 migration restore-point warning before deploying.",
    };
  }
  return { ready: true, reason: null };
}

/** Check whether a deploy or build state is still in progress. */
export function isDeployStateActive(state: string | null | undefined): boolean {
  if (!state) return false;
  return ACTIVE_STATES.has(state.toLowerCase());
}

async function requestV4Json<T>(
  token: string,
  path: string,
  init: { method: "GET" | "POST"; body?: unknown; signal?: AbortSignal },
): Promise<T> {
  const headers: Record<string, string> = {
    ...createAuthHeaders(token),
  };
  const requestInit: RequestInit = {
    method: init.method,
    credentials: "same-origin",
    headers,
    ...(init.signal ? { signal: init.signal } : {}),
  };
  if (init.body !== undefined) {
    headers["content-type"] = "application/json";
    requestInit.body = JSON.stringify(init.body);
  }
  const generation = getInstanceGeneration();
  const response = await fetch(path, requestInit);
  if (response.status === 401) {
    notifyUnauthorized(generation);
  }
  const rawText = await response.text();
  let parsed: CloudflareV4Envelope<T> | null = null;
  if (rawText.trim().length > 0) {
    try {
      parsed = JSON.parse(rawText) as CloudflareV4Envelope<T>;
    } catch {
      parsed = null;
    }
  }
  if (!response.ok || !parsed?.success || parsed.result === undefined) {
    const apiMessage = parsed?.errors
      ?.map((item) => item.message)
      .filter((msg): msg is string => Boolean(msg && msg.trim()))
      .join("; ");
    throw createV4HttpError(
      response.status,
      apiMessage || `Request failed with HTTP ${response.status}.`,
      parsed ?? undefined,
      response.headers,
    );
  }
  return parsed.result;
}

/** Build a deploy execute payload with mutually exclusive template_id vs source_url. */
export function buildDeployExecuteBody(params: {
  plan: Pick<
    DeployPlan,
    | "template_id"
    | "source_url"
    | "git_ref"
    | "subdir"
    | "commit_oid"
    | "script_name"
    | "build_mode"
    | "d1_migrations"
    | "secret_names"
  >;
  acknowledgeD1: boolean;
  secretValues: Record<string, string>;
  retryOperationId?: string | undefined;
}): DeployExecuteRequestBody {
  const { plan, acknowledgeD1, secretValues, retryOperationId } = params;
  const nonEmptySecrets: Record<string, string> = {};
  for (const secretName of plan.secret_names) {
    const value = secretValues[secretName];
    if (value && value.length > 0) {
      nonEmptySecrets[secretName] = value;
    }
  }
  const body: DeployExecuteRequestBody = {
    commit_oid: plan.commit_oid,
    script_name: plan.script_name,
    build_mode:
      plan.build_mode === "direct_upload" ? "direct_upload" : "broker_build",
    acknowledge_d1_migrations:
      plan.d1_migrations.length === 0 ? true : acknowledgeD1,
  };
  const trimmedTemplateId = plan.template_id?.trim() ?? "";
  if (trimmedTemplateId.length > 0) {
    body.template_id = trimmedTemplateId;
  } else {
    if (plan.source_url) body.source_url = plan.source_url;
    if (plan.git_ref) body.git_ref = plan.git_ref;
    if (plan.subdir) body.subdir = plan.subdir;
  }
  if (Object.keys(nonEmptySecrets).length > 0) {
    body.secrets = nonEmptySecrets;
  }
  if (retryOperationId) {
    body.operation_id = retryOperationId;
  }
  return body;
}

export async function requestDeployPlan(
  token: string,
  instanceId: string,
  body: DeployPlanRequestBody,
  signal?: AbortSignal,
): Promise<DeployPlan> {
  return requestV4Json<DeployPlan>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/deploy/plan`,
    { method: "POST", body, ...(signal ? { signal } : {}) },
  );
}

export async function executeDeploy(
  token: string,
  instanceId: string,
  body: DeployExecuteRequestBody,
  signal?: AbortSignal,
): Promise<DeployExecuteResult> {
  return requestV4Json<DeployExecuteResult>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/deploy/execute`,
    { method: "POST", body, ...(signal ? { signal } : {}) },
  );
}

export async function listDeployOperations(
  token: string,
  instanceId: string,
  signal?: AbortSignal,
): Promise<DeployOperationSummary[]> {
  return requestV4Json<DeployOperationSummary[]>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/deploy/operations`,
    { method: "GET", ...(signal ? { signal } : {}) },
  );
}

export async function getDeployOperation(
  token: string,
  instanceId: string,
  operationId: string,
  signal?: AbortSignal,
): Promise<DeployOperationSummary> {
  return requestV4Json<DeployOperationSummary>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/open-compute/deploy/operations/${encodeURIComponent(operationId)}`,
    { method: "GET", ...(signal ? { signal } : {}) },
  );
}

export async function getBuildJob(
  token: string,
  instanceId: string,
  buildUuid: string,
  signal?: AbortSignal,
): Promise<BuildJobSummary> {
  return requestV4Json<BuildJobSummary>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/builds/jobs/${encodeURIComponent(buildUuid)}`,
    { method: "GET", ...(signal ? { signal } : {}) },
  );
}

export async function getBuildLogs(
  token: string,
  instanceId: string,
  buildUuid: string,
  signal?: AbortSignal,
): Promise<BuildLogsResponse> {
  return requestV4Json<BuildLogsResponse>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/builds/jobs/${encodeURIComponent(buildUuid)}/logs`,
    { method: "GET", ...(signal ? { signal } : {}) },
  );
}

export async function cancelBuildJob(
  token: string,
  instanceId: string,
  buildUuid: string,
): Promise<BuildJobSummary> {
  return requestV4Json<BuildJobSummary>(
    token,
    `/client/v4/accounts/${encodeURIComponent(instanceId)}/builds/jobs/${encodeURIComponent(buildUuid)}/cancel`,
    { method: "POST", body: {} },
  );
}

function buildModeLabel(mode: DeployBuildMode): string {
  switch (mode) {
    case "direct_upload":
      return "Direct upload (no build step)";
    case "broker_build":
      return "Container Broker isolated build";
    case "local_build":
      return "Local CLI build required";
  }
}

function stateBadgeTone(state: string): BadgeTone {
  switch (state.toLowerCase()) {
    case "succeeded":
      return "success";
    case "failed":
    case "canceled":
      return "danger";
    case "building":
    case "publishing":
    case "running":
    case "initializing":
    case "queued":
      return "info";
    default:
      return "neutral";
  }
}

export const Route = createFileRoute("/deploy")({
  validateSearch: (search: Record<string, unknown>) =>
    sanitizeDeploySearch(search),
  component: DeployWizardRoute,
});

function DeployWizardRoute() {
  const search = Route.useSearch();
  const { instanceId } = useAuth();
  const routeKey = `${instanceId ?? "none"}|${search.repo ?? ""}|${search.ref ?? ""}|${search.subdir ?? ""}|${search.template ?? ""}|${search.name ?? ""}`;
  return <DeployWizard key={routeKey} initialSearch={search} />;
}

function DeployWizard({
  initialSearch,
}: {
  initialSearch: DeploySearchParams;
}) {
  const { token, instanceId } = useAuth();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const feedback = useMutationFeedback();

  const [sourceUrl, setSourceUrl] = useState(initialSearch.repo ?? "");
  const [gitRef, setGitRef] = useState(initialSearch.ref ?? "");
  const [subdir, setSubdir] = useState(initialSearch.subdir ?? "");
  const [templateId, setTemplateId] = useState(initialSearch.template ?? "");
  const [scriptName, setScriptName] = useState(initialSearch.name ?? "");
  const initialBuildMode: DeployPlanBuildModeInput =
    initialSearch.mode ?? "auto";
  const [buildMode, setBuildMode] =
    useState<DeployPlanBuildModeInput>(initialBuildMode);

  const initialHasConflict = Boolean(
    initialSearch.repo?.trim() && initialSearch.template?.trim(),
  );
  const initialHasSource =
    !initialHasConflict &&
    Boolean(initialSearch.repo?.trim() || initialSearch.template?.trim());
  const [sourceError, setSourceError] = useState<string | null>(
    initialHasConflict
      ? "Specify either a Git repository URL or a template ID, not both."
      : null,
  );
  const [submittedPlanInput, setSubmittedPlanInput] =
    useState<DeployPlanRequestBody | null>(() => {
      if (!initialHasSource) return null;
      const body: DeployPlanRequestBody = { build_mode: initialBuildMode };
      if (initialSearch.repo) body.source_url = initialSearch.repo;
      if (initialSearch.ref) body.git_ref = initialSearch.ref;
      if (initialSearch.subdir) body.subdir = initialSearch.subdir;
      if (initialSearch.template) body.template_id = initialSearch.template;
      if (initialSearch.name) body.script_name = initialSearch.name;
      return body;
    });

  const [secretValues, setSecretValues] = useState<Record<string, string>>({});
  const [acknowledgeD1, setAcknowledgeD1] = useState(false);
  const [lastExecuteResult, setLastExecuteResult] =
    useState<DeployExecuteResult | null>(null);
  const [activeOperationId, setActiveOperationId] = useState<string | null>(
    initialSearch.operation ?? null,
  );
  const [activeBuildUuid, setActiveBuildUuid] = useState<string | null>(
    initialSearch.build ?? null,
  );

  const planQuery = useQuery({
    queryKey: queryKeys.product(
      instanceId,
      "deploy",
      "plan",
      submittedPlanInput,
    ),
    queryFn: ({ signal }) =>
      requestDeployPlan(token!, instanceId!, submittedPlanInput!, signal),
    enabled:
      token !== null && instanceId !== null && submittedPlanInput !== null,
    retry: false,
  });

  const operationQuery = useQuery({
    queryKey: queryKeys.product(
      instanceId,
      "deploy",
      "operation",
      activeOperationId,
    ),
    queryFn: ({ signal }) =>
      getDeployOperation(token!, instanceId!, activeOperationId!, signal),
    enabled:
      token !== null && instanceId !== null && activeOperationId !== null,
    refetchInterval: (query) =>
      isDeployStateActive(query.state.data?.state) ? 2_000 : false,
  });

  const buildJobQuery = useQuery({
    queryKey: queryKeys.product(
      instanceId,
      "deploy",
      "build-job",
      activeBuildUuid,
    ),
    queryFn: ({ signal }) =>
      getBuildJob(token!, instanceId!, activeBuildUuid!, signal),
    enabled: token !== null && instanceId !== null && activeBuildUuid !== null,
    refetchInterval: (query) =>
      isDeployStateActive(query.state.data?.status) ? 2_000 : false,
  });

  const buildLogsQuery = useQuery({
    queryKey: queryKeys.product(
      instanceId,
      "deploy",
      "build-logs",
      activeBuildUuid,
    ),
    queryFn: ({ signal }) =>
      getBuildLogs(token!, instanceId!, activeBuildUuid!, signal),
    enabled: token !== null && instanceId !== null && activeBuildUuid !== null,
    refetchInterval: (query) =>
      isDeployStateActive(query.state.data?.status) ? 2_000 : false,
  });

  const recentOperationsQuery = useQuery({
    queryKey: queryKeys.product(instanceId, "deploy", "operations"),
    queryFn: ({ signal }) => listDeployOperations(token!, instanceId!, signal),
    enabled: token !== null && instanceId !== null,
    retry: false,
  });

  const executeMutation = useMutation({
    mutationFn: async ({
      plan,
      retryOperationId,
    }: {
      plan: DeployPlan;
      retryOperationId?: string;
    }) => {
      const generation = getInstanceGeneration();
      const body = buildDeployExecuteBody({
        plan,
        acknowledgeD1,
        secretValues,
        retryOperationId,
      });
      const result = await executeDeploy(token!, instanceId!, body);
      return { result, generation };
    },
    onSuccess: async ({ result, generation }) => {
      // Clear secret values from component memory immediately after submit.
      setSecretValues({});
      if (!isCurrentInstanceGeneration(generation)) return;
      setLastExecuteResult(result);
      setActiveOperationId(result.operation_id);
      setActiveBuildUuid(result.build_uuid);

      const nextSearch: DeploySearchParams = {};
      if (templateId.trim()) {
        nextSearch.template = templateId.trim();
      } else {
        const safeRepo = sanitizeSafeDeployRepoUrl(sourceUrl);
        if (safeRepo) nextSearch.repo = safeRepo;
      }
      if (gitRef.trim()) nextSearch.ref = gitRef.trim();
      if (subdir.trim()) nextSearch.subdir = subdir.trim();
      if (scriptName.trim()) nextSearch.name = scriptName.trim();
      if (buildMode !== "auto") nextSearch.mode = buildMode;
      nextSearch.operation = result.operation_id;
      if (result.build_uuid) nextSearch.build = result.build_uuid;
      void navigate({ to: "/deploy", search: nextSearch, replace: true });

      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: queryKeys.product(instanceId, "deploy", "operations"),
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeys.workers(instanceId),
        }),
      ]);
      if (!isCurrentInstanceGeneration(generation)) return;
      feedback.success(
        result.state === "succeeded"
          ? `Deployed ${result.script_name}.`
          : `Started deploy operation ${shortId(result.operation_id)}.`,
      );
    },
    onError: (error) => {
      feedback.failure(error, "Unable to execute deploy.");
    },
  });

  const cancelBuildMutation = useMutation({
    mutationFn: async (buildUuid: string) => {
      const generation = getInstanceGeneration();
      const result = await cancelBuildJob(token!, instanceId!, buildUuid);
      return { result, generation };
    },
    onSuccess: async ({ generation }) => {
      if (!isCurrentInstanceGeneration(generation)) return;
      await Promise.all([
        buildJobQuery.refetch(),
        buildLogsQuery.refetch(),
        operationQuery.refetch(),
      ]);
      if (!isCurrentInstanceGeneration(generation)) return;
      feedback.info("Build cancellation requested.");
    },
    onError: (error) => {
      feedback.failure(error, "Unable to cancel build.");
    },
  });

  function handleInspectSubmit(event: FormEvent) {
    event.preventDefault();
    const trimmedRepo = sourceUrl.trim();
    const trimmedTemplate = templateId.trim();
    if (trimmedRepo && trimmedTemplate) {
      const message =
        "Specify either a Git repository URL or a template ID, not both.";
      setSourceError(message);
      feedback.failure(new Error(message));
      return;
    }
    if (!trimmedRepo && !trimmedTemplate) {
      const message =
        "Enter a public HTTPS Git repository URL or a template ID.";
      setSourceError(message);
      feedback.failure(new Error(message));
      return;
    }
    let validatedRepo: string | null = null;
    if (trimmedRepo) {
      validatedRepo = sanitizeSafeDeployRepoUrl(trimmedRepo);
      if (!validatedRepo) {
        const message =
          "Repository URL must be a credential-free https:// URL without query parameters or fragments, or an artifacts:<namespace>/<repository> reference.";
        setSourceError(message);
        feedback.failure(new Error(message));
        return;
      }
    }
    setSourceError(null);
    const nextBody: DeployPlanRequestBody = { build_mode: buildMode };
    const nextSearch: DeploySearchParams = {};
    if (validatedRepo) {
      nextBody.source_url = validatedRepo;
      nextSearch.repo = validatedRepo;
    }
    if (gitRef.trim()) {
      nextBody.git_ref = gitRef.trim();
      nextSearch.ref = gitRef.trim();
    }
    if (subdir.trim()) {
      nextBody.subdir = subdir.trim();
      nextSearch.subdir = subdir.trim();
    }
    if (trimmedTemplate) {
      nextBody.template_id = trimmedTemplate;
      nextSearch.template = trimmedTemplate;
    }
    if (scriptName.trim()) {
      nextBody.script_name = scriptName.trim();
      nextSearch.name = scriptName.trim();
    }
    if (buildMode !== "auto") {
      nextSearch.mode = buildMode;
    }
    setAcknowledgeD1(false);
    setSubmittedPlanInput(nextBody);
    void navigate({ to: "/deploy", search: nextSearch, replace: true });
  }

  const plan = planQuery.data ?? null;
  const readiness = useMemo(
    () => (plan ? evaluateDeployReadiness(plan, acknowledgeD1) : null),
    [acknowledgeD1, plan],
  );
  const cliFallback = useMemo(
    () =>
      buildFallbackCliCommand({
        cliCommand: plan?.cli_command ?? null,
        sourceUrl: plan?.source_url ?? sourceUrl,
        gitRef: plan?.git_ref ?? gitRef,
        subdir: plan?.subdir ?? subdir,
        scriptName: plan?.script_name ?? scriptName,
        templateId: plan?.template_id ?? templateId,
      }),
    [gitRef, plan, scriptName, sourceUrl, subdir, templateId],
  );

  const effectiveState =
    buildJobQuery.data?.status ??
    operationQuery.data?.state ??
    lastExecuteResult?.state ??
    null;
  const effectiveVersionId =
    buildJobQuery.data?.version_id ??
    operationQuery.data?.version_id ??
    lastExecuteResult?.version_id ??
    null;
  const effectiveScriptName =
    operationQuery.data?.script_name ??
    lastExecuteResult?.script_name ??
    plan?.script_name ??
    null;
  const effectiveWorkerTarget =
    lastExecuteResult?.worker_id ?? effectiveScriptName;
  const effectiveCreatedResources =
    operationQuery.data?.created_resources ??
    lastExecuteResult?.created_resources ??
    [];
  const effectiveErrorCode =
    buildJobQuery.data?.error_code ?? operationQuery.data?.error_code ?? null;
  const canCancelBuild =
    activeBuildUuid !== null && isDeployStateActive(effectiveState);

  return (
    <div className="grid gap-8">
      <PageHeader
        title="Deploy from Git or template"
        description="Inspect a read-only deploy plan before creating resources, applying D1 migrations, or publishing a Worker version."
        actions={
          <Link
            to="/templates"
            className="border-line bg-surface text-fg hover:bg-subtle inline-flex h-9 items-center gap-2 rounded-lg border px-3.5 text-sm font-medium shadow-xs"
          >
            <IconTemplate size={16} />
            Browse templates
          </Link>
        }
      />

      <Section
        title="Source"
        description="Provide a public HTTPS Git repository or a signed catalog template ID. Inspection is read-only and never executes repository code."
      >
        <Card>
          <form onSubmit={handleInspectSubmit}>
            <CardContent className="grid gap-4">
              {sourceError ? <Alert tone="danger">{sourceError}</Alert> : null}
              <div className="grid gap-4 md:grid-cols-2">
                <Input
                  label="Git repository URL"
                  type="text"
                  inputMode="url"
                  autoComplete="off"
                  value={sourceUrl}
                  onChange={(event) => {
                    setSourceUrl(event.target.value);
                    if (sourceError) setSourceError(null);
                  }}
                  placeholder="https://github.com/org/worker-app"
                  description="Public https:// URL without credentials, query, or fragment (or artifacts:<namespace>/<repo>)."
                />
                <Input
                  label="Template ID"
                  value={templateId}
                  onChange={(event) => {
                    setTemplateId(event.target.value);
                    if (sourceError) setSourceError(null);
                  }}
                  placeholder="kv-counter"
                  description="Optional signed catalog template ID (leave Git URL blank to use template source)."
                />
              </div>

              <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
                <Input
                  label="Git ref"
                  value={gitRef}
                  onChange={(event) => setGitRef(event.target.value)}
                  placeholder="main"
                  description="Branch, tag, or commit OID."
                />
                <Input
                  label="Subdirectory"
                  value={subdir}
                  onChange={(event) => setSubdir(event.target.value)}
                  placeholder="apps/worker"
                  description="Optional relative path inside repository."
                />
                <Input
                  label="Worker name"
                  value={scriptName}
                  onChange={(event) => setScriptName(event.target.value)}
                  placeholder="Auto-detect from config"
                  description="Optional Worker script name override."
                />
                <Select
                  label="Build mode"
                  value={buildMode}
                  onValueChange={(value) =>
                    setBuildMode(value as DeployPlanBuildModeInput)
                  }
                  options={[
                    { label: "Auto (recommended)", value: "auto" },
                    { label: "Direct upload", value: "direct_upload" },
                    {
                      label: "Container Broker build",
                      value: "broker_build",
                    },
                    { label: "Local CLI plan only", value: "local_build" },
                  ]}
                  description="Server builds require a qualified Container Broker."
                />
              </div>
            </CardContent>
            <CardFooter>
              <span className="text-fg-muted text-xs">
                Target instance:{" "}
                <code className="font-mono text-[0.9em]">
                  {instanceId ?? "—"}
                </code>
              </span>
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="submit"
                  variant="primary"
                  loading={planQuery.isFetching}
                >
                  <IconRefresh size={15} />
                  {plan ? "Refresh deploy plan" : "Inspect & preview plan"}
                </Button>
              </div>
            </CardFooter>
          </form>
        </Card>
      </Section>

      {planQuery.isLoading ? (
        <LoadingState rows={4} />
      ) : planQuery.error ? (
        <ErrorState
          title="Unable to inspect deploy plan"
          error={planQuery.error}
          onRetry={() => void planQuery.refetch()}
        />
      ) : plan ? (
        <Section
          title="Deploy plan"
          description="Unified P29.1 plan evaluated against this instance's live capabilities. Review before confirming."
        >
          <div className="grid gap-4">
            {plan.capability_blockers.length > 0 ? (
              <Alert tone="danger" title="Capability blockers detected">
                <ul className="mt-1 grid gap-1.5 text-sm">
                  {plan.capability_blockers.map((blocker) => (
                    <li key={`${blocker.code}-${blocker.capability}`}>
                      <span className="font-medium">{blocker.capability}:</span>{" "}
                      {blocker.message}{" "}
                      <span className="text-fg-muted">
                        ({blocker.remediation})
                      </span>
                    </li>
                  ))}
                </ul>
              </Alert>
            ) : null}

            {plan.unresolved_fields.length > 0 ? (
              <Alert tone="warning" title="Unresolved dynamic configuration">
                Static inspection marked these fields as unresolved without
                executing untrusted config code:{" "}
                <span className="font-mono text-[0.9em]">
                  {plan.unresolved_fields.join(", ")}
                </span>
                .
              </Alert>
            ) : null}

            {plan.warnings.length > 0 ? (
              <Alert tone="warning" title="Plan warnings">
                <ul className="mt-1 list-disc pl-4 text-sm">
                  {plan.warnings.map((warning) => (
                    <li key={warning}>{warning}</li>
                  ))}
                </ul>
              </Alert>
            ) : null}

            <Card>
              <CardHeader>
                <div>
                  <CardTitle>{plan.script_name}</CardTitle>
                  <CardDescription>{plan.source_url}</CardDescription>
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge tone="accent">{plan.language}</Badge>
                  <Badge
                    tone={
                      plan.build_mode === "local_build"
                        ? "warning"
                        : plan.build_mode === "broker_build"
                          ? "info"
                          : "success"
                    }
                  >
                    {buildModeLabel(plan.build_mode)}
                  </Badge>
                  <Badge tone={plan.broker_available ? "success" : "neutral"}>
                    {plan.broker_available
                      ? "Container Broker ready"
                      : "Container Broker unavailable"}
                  </Badge>
                </div>
              </CardHeader>
              <CardContent>
                <DefinitionList
                  items={[
                    {
                      label: "Target instance",
                      value: (
                        <code className="font-mono text-[0.9em]">
                          {plan.instance_id}
                        </code>
                      ),
                    },
                    {
                      label: "Pinned commit",
                      value: (
                        <span className="inline-flex items-center gap-1.5">
                          <IconGitCommit
                            size={14}
                            className="text-fg-muted shrink-0"
                          />
                          <code className="font-mono text-[0.9em]">
                            {shortId(plan.commit_oid, 10, 6)}
                          </code>
                          <CopyButton
                            value={plan.commit_oid}
                            label="Copy OID"
                          />
                        </span>
                      ),
                    },
                    {
                      label: "Ref / subdirectory",
                      value: (
                        <span className="inline-flex items-center gap-1.5">
                          <IconGitBranch
                            size={14}
                            className="text-fg-muted shrink-0"
                          />
                          <span>
                            {plan.git_ref || "HEAD"}
                            {plan.subdir ? ` · ${plan.subdir}` : ""}
                          </span>
                        </span>
                      ),
                    },
                    {
                      label: "Required capabilities",
                      value:
                        plan.required_capabilities.length > 0
                          ? plan.required_capabilities.join(", ")
                          : "Core Workers runtime",
                    },
                    ...(plan.template_id
                      ? [
                          {
                            label: "Template",
                            value: (
                              <code className="font-mono text-[0.9em]">
                                {plan.template_id}
                              </code>
                            ),
                          },
                        ]
                      : []),
                  ]}
                />
              </CardContent>
            </Card>

            <Card className="overflow-hidden">
              <CardHeader>
                <div>
                  <CardTitle>Bindings &amp; resource provisioning</CardTitle>
                  <CardDescription>
                    Existing resources are reused by durable identity; new
                    resources are tracked for provable cleanup on failure.
                  </CardDescription>
                </div>
                <Badge tone="neutral">{plan.bindings.length} bindings</Badge>
              </CardHeader>
              {plan.bindings.length > 0 ? (
                <Table className="min-w-xl">
                  <TableHeader>
                    <TableRow>
                      <TableHead>Binding</TableHead>
                      <TableHead>Kind</TableHead>
                      <TableHead>Resource</TableHead>
                      <TableHead>Action</TableHead>
                      <TableHead>Existing ID</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {plan.bindings.map((binding) => (
                      <TableRow key={`${binding.name}-${binding.kind}`}>
                        <TableCell className="font-mono text-xs">
                          {binding.name}
                        </TableCell>
                        <TableCell>
                          <Badge tone="neutral">{binding.kind}</Badge>
                        </TableCell>
                        <TableCell>{binding.resource_name}</TableCell>
                        <TableCell>
                          <Badge
                            tone={
                              !binding.resolved
                                ? "warning"
                                : binding.action === "reuse"
                                  ? "info"
                                  : "accent"
                            }
                          >
                            {!binding.resolved
                              ? "Unresolved"
                              : binding.action === "reuse"
                                ? "Reuse"
                                : "Create"}
                          </Badge>
                        </TableCell>
                        <TableCell className="text-fg-muted font-mono text-xs">
                          {binding.existing_id
                            ? shortId(binding.existing_id)
                            : "—"}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              ) : (
                <CardContent>
                  <p className="text-fg-muted text-sm">
                    No storage or service bindings declared in this project.
                  </p>
                </CardContent>
              )}
            </Card>

            {plan.d1_migrations.length > 0 ? (
              <Card>
                <CardHeader>
                  <div className="flex items-center gap-2">
                    <IconAlertTriangle size={17} className="text-warning" />
                    <div>
                      <CardTitle>D1 migrations &amp; restore points</CardTitle>
                      <CardDescription>
                        Committed D1 schema changes do not roll back with a
                        Worker version pointer.
                      </CardDescription>
                    </div>
                  </div>
                </CardHeader>
                <CardContent className="grid gap-3">
                  {plan.d1_migrations.map((migration) => (
                    <Alert
                      key={`${migration.binding_name}-${migration.database_name}`}
                      tone="warning"
                      title={`${migration.database_name} (${migration.binding_name})`}
                    >
                      <p className="text-sm">
                        {migration.restore_point_warning}
                      </p>
                      <p className="text-fg-muted mt-1 text-xs">
                        {migration.has_existing_data
                          ? "Existing data detected · "
                          : "New or empty database · "}
                        Files:{" "}
                        <span className="font-mono">
                          {migration.migration_files.join(", ") || "pending"}
                        </span>
                      </p>
                    </Alert>
                  ))}
                  <label className="text-fg flex cursor-pointer items-start gap-2.5 text-sm">
                    <input
                      type="checkbox"
                      checked={acknowledgeD1}
                      onChange={(event) =>
                        setAcknowledgeD1(event.target.checked)
                      }
                      className="mt-1 size-4"
                    />
                    <span>
                      I have reviewed the D1 migration files and restore-point
                      guidance and want to apply migrations during deploy.
                    </span>
                  </label>
                </CardContent>
              </Card>
            ) : null}

            {plan.secret_names.length > 0 ? (
              <Card>
                <CardHeader>
                  <div className="flex items-center gap-2">
                    <IconKey size={16} className="text-fg-muted" />
                    <div>
                      <CardTitle>Secret bindings (names only)</CardTitle>
                      <CardDescription>
                        Secret values are sent directly to the Worker secret API
                        at deploy time and are never saved in URLs, logs, or
                        deploy records.
                      </CardDescription>
                    </div>
                  </div>
                </CardHeader>
                <CardContent className="grid gap-3 sm:grid-cols-2">
                  {plan.secret_names.map((secretName) => (
                    <Input
                      key={secretName}
                      label={secretName}
                      type="password"
                      autoComplete="new-password"
                      value={secretValues[secretName] ?? ""}
                      onChange={(event) =>
                        setSecretValues((current) => ({
                          ...current,
                          [secretName]: event.target.value,
                        }))
                      }
                      placeholder="Leave blank to keep existing secret"
                    />
                  ))}
                </CardContent>
              </Card>
            ) : null}

            <Card>
              <CardHeader>
                <div>
                  <CardTitle>Execute deployment</CardTitle>
                  <CardDescription>
                    {plan.can_execute_on_server &&
                    plan.build_mode !== "local_build"
                      ? "Deploy directly from this dashboard or copy the equivalent CLI command."
                      : "Server build execution is unavailable for this plan. Run the shell-safe CLI command locally."}
                  </CardDescription>
                </div>
              </CardHeader>
              <CardContent className="grid gap-4">
                {readiness && !readiness.ready && readiness.reason ? (
                  <Alert tone="warning" title="Server execution paused">
                    {readiness.reason}
                  </Alert>
                ) : null}

                <div className="flex flex-wrap items-center gap-3">
                  <Button
                    variant="primary"
                    size="lg"
                    disabled={!readiness?.ready || executeMutation.isPending}
                    loading={executeMutation.isPending}
                    onClick={() => executeMutation.mutate({ plan })}
                  >
                    <IconRocket size={16} />
                    Confirm &amp; deploy
                  </Button>
                  <span className="text-fg-muted text-xs">
                    Pinned to{" "}
                    <code className="font-mono text-[0.9em]">
                      {shortId(plan.commit_oid, 10, 6)}
                    </code>
                  </span>
                </div>

                <div className="grid gap-1.5">
                  <div className="text-fg flex items-center gap-1.5 text-xs font-medium">
                    <IconTerminal2 size={14} className="text-fg-muted" />
                    <span>CLI fallback command (shell-safe)</span>
                  </div>
                  <CodeViewer code={cliFallback} language="bash" copy />
                </div>
              </CardContent>
            </Card>
          </div>
        </Section>
      ) : null}

      {activeOperationId || lastExecuteResult ? (
        <Section
          title="Deployment progress"
          description="Live status for the active deploy operation and isolated build job. Reloading this page resumes tracking."
        >
          <Card>
            <CardHeader>
              <div className="flex flex-wrap items-center gap-2">
                {effectiveState && isDeployStateActive(effectiveState) ? (
                  <IconLoader2
                    size={15}
                    className="text-accent animate-spin"
                    aria-hidden="true"
                  />
                ) : null}
                <CardTitle>
                  {effectiveScriptName ?? "Deploy operation"}
                </CardTitle>
                {effectiveState ? (
                  <Badge tone={stateBadgeTone(effectiveState)}>
                    {effectiveState}
                  </Badge>
                ) : null}
              </div>
              <div className="flex flex-wrap items-center gap-2">
                {canCancelBuild && activeBuildUuid ? (
                  <Button
                    variant="danger"
                    size="sm"
                    loading={cancelBuildMutation.isPending}
                    onClick={() => cancelBuildMutation.mutate(activeBuildUuid)}
                  >
                    <IconPlayerStop size={14} />
                    Cancel build
                  </Button>
                ) : null}
                {plan &&
                (effectiveState === "failed" ||
                  effectiveState === "canceled") &&
                readiness?.ready ? (
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={executeMutation.isPending}
                    onClick={() =>
                      executeMutation.mutate({
                        plan,
                        ...(activeOperationId
                          ? { retryOperationId: activeOperationId }
                          : {}),
                      })
                    }
                  >
                    <IconRefresh size={14} />
                    Retry deploy
                  </Button>
                ) : null}
              </div>
            </CardHeader>
            <CardContent className="grid gap-4">
              {effectiveState === "succeeded" ? (
                <Alert tone="success" title="Worker deployed">
                  <div className="flex flex-wrap items-center gap-3 pt-1">
                    {effectiveWorkerTarget ? (
                      <Link
                        to="/workers/$workerId"
                        params={{ workerId: effectiveWorkerTarget }}
                        className="text-link inline-flex items-center gap-1 font-medium hover:underline"
                      >
                        <IconCheck size={14} />
                        Open Worker {effectiveWorkerTarget}
                      </Link>
                    ) : null}
                    {lastExecuteResult?.url ? (
                      <a
                        href={lastExecuteResult.url}
                        target="_blank"
                        rel="noreferrer"
                        className="text-link inline-flex items-center gap-1 font-medium hover:underline"
                      >
                        Visit live URL
                        <IconArrowUpRight size={14} />
                      </a>
                    ) : null}
                  </div>
                </Alert>
              ) : null}

              {effectiveState === "failed" || effectiveState === "canceled" ? (
                <Alert
                  tone="danger"
                  title={
                    effectiveState === "canceled"
                      ? "Build canceled"
                      : "Deploy failed"
                  }
                >
                  {effectiveErrorCode
                    ? `Error code: ${effectiveErrorCode}. Previously active Worker versions remain serving traffic.`
                    : "The deployment did not complete. Previously active Worker versions remain serving traffic."}
                </Alert>
              ) : null}

              <DefinitionList
                items={[
                  {
                    label: "Operation ID",
                    value: activeOperationId ? (
                      <code className="font-mono text-[0.9em]">
                        {activeOperationId}
                      </code>
                    ) : (
                      "—"
                    ),
                  },
                  {
                    label: "Version ID",
                    value: effectiveVersionId ? (
                      <code className="font-mono text-[0.9em]">
                        {effectiveVersionId}
                      </code>
                    ) : (
                      "—"
                    ),
                  },
                  {
                    label: "Commit",
                    value: (
                      <code className="font-mono text-[0.9em]">
                        {operationQuery.data?.commit_oid ??
                          lastExecuteResult?.commit_oid ??
                          "—"}
                      </code>
                    ),
                  },
                  ...(lastExecuteResult?.artifact_remote_url
                    ? [
                        {
                          label: "Artifacts Git remote",
                          value: (
                            <span className="inline-flex items-center gap-1.5">
                              <code className="font-mono text-[0.9em]">
                                {lastExecuteResult.artifact_remote_url}
                              </code>
                              <CopyButton
                                value={lastExecuteResult.artifact_remote_url}
                                label="Copy Git remote"
                              />
                            </span>
                          ),
                        },
                      ]
                    : []),
                ]}
              />

              {effectiveCreatedResources.length > 0 ? (
                <div className="grid gap-1.5">
                  <div className="text-fg text-xs font-medium">
                    Created resources
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {effectiveCreatedResources.map((resource) => (
                      <Badge
                        key={`${resource.kind}-${resource.id}`}
                        tone="info"
                      >
                        {resource.kind}: {resource.name} ({shortId(resource.id)}
                        )
                      </Badge>
                    ))}
                  </div>
                </div>
              ) : null}

              {buildLogsQuery.data ? (
                <div className="grid gap-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-fg text-xs font-medium">
                      Build logs (redacted)
                    </span>
                    {buildLogsQuery.data.truncated ? (
                      <Badge tone="warning">Log output truncated</Badge>
                    ) : null}
                  </div>
                  <CodeViewer
                    code={
                      buildLogsQuery.data.lines.join("\n") ||
                      "(Waiting for build log output…)"
                    }
                    language="text"
                    copy
                    maxHeightClassName="max-h-72"
                  />
                </div>
              ) : null}
            </CardContent>
          </Card>
        </Section>
      ) : null}

      <Section
        title="Recent deploy operations"
        description="History of git and template deploy operations on this instance."
      >
        {recentOperationsQuery.isLoading ? (
          <LoadingState rows={2} />
        ) : recentOperationsQuery.data &&
          recentOperationsQuery.data.length > 0 ? (
          <Card className="overflow-hidden">
            <Table className="min-w-xl">
              <TableHeader>
                <TableRow>
                  <TableHead>Worker</TableHead>
                  <TableHead>State</TableHead>
                  <TableHead>Commit</TableHead>
                  <TableHead>Version</TableHead>
                  <TableHead>Updated</TableHead>
                  <TableHead className="w-24 text-right">
                    <span className="sr-only">Action</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {recentOperationsQuery.data.slice(0, 10).map((op) => (
                  <TableRow key={op.operation_id}>
                    <TableCell className="font-medium">
                      {op.script_name}
                    </TableCell>
                    <TableCell>
                      <Badge tone={stateBadgeTone(op.state)}>{op.state}</Badge>
                    </TableCell>
                    <TableCell className="font-mono text-xs">
                      {shortId(op.commit_oid, 8, 6)}
                    </TableCell>
                    <TableCell className="text-fg-muted font-mono text-xs">
                      {op.version_id ? shortId(op.version_id) : "—"}
                    </TableCell>
                    <TableCell className="text-fg-muted text-xs">
                      {formatTimestamp(op.updated_at_ms)}
                    </TableCell>
                    <TableCell className="text-right">
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                          setActiveOperationId(op.operation_id);
                          setActiveBuildUuid(null);
                        }}
                      >
                        Inspect
                      </Button>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </Card>
        ) : (
          <EmptyState
            icon={<IconRocket size={26} />}
            title="No deploy operations yet"
            description="Inspect a Git repository above or pick a starter from the template catalog to run your first deployment."
            action={
              <Link
                to="/templates"
                className="bg-accent hover:bg-accent-hover inline-flex h-9 items-center gap-2 rounded-lg px-3.5 text-sm font-medium text-white"
              >
                <IconTemplate size={15} />
                Open templates
              </Link>
            }
          />
        )}
      </Section>
    </div>
  );
}
