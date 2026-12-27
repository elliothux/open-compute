import { useMemo, useState, type FormEvent } from "react";
import {
  buildCliDeployCommand,
  buildInstanceDeployUrl,
  buildShareableDeployLink,
  DEFAULT_LOCAL_INSTANCE,
  hasConflictingSources,
  normalizeInstanceUrl,
  parseDeploySearchParams,
  readSavedInstances,
  validateGitRef,
  validateRepoUrl,
  validateSubdir,
  validateTemplateId,
  validateWorkerName,
  writeSavedInstances,
  type DeployParams,
  type SavedInstance,
  type ShellDialect,
} from "./_deploy-utils";

const INITIAL_PARAMS: DeployParams = {
  repo: "",
  ref: "",
  subdir: "",
  template: "",
  name: "",
};

export function DeployLauncher() {
  const [params, setParams] = useState<DeployParams>(() =>
    typeof window === "undefined"
      ? INITIAL_PARAMS
      : parseDeploySearchParams(window.location.search),
  );
  const [instances, setInstances] = useState<SavedInstance[]>(() =>
    readSavedInstances(),
  );
  const [selectedUrl, setSelectedUrl] = useState<string>(
    () => readSavedInstances()[0]?.url ?? DEFAULT_LOCAL_INSTANCE.url,
  );
  const [newLabel, setNewLabel] = useState("");
  const [newUrl, setNewUrl] = useState("");
  const [instanceError, setInstanceError] = useState<string | null>(null);
  const [shellDialect, setShellDialect] = useState<ShellDialect>("posix");
  const [copiedTarget, setCopiedTarget] = useState<"cli" | "badge" | null>(
    null,
  );

  const validation = useMemo(() => {
    const hasRepo = params.repo.trim().length > 0;
    const hasTemplate = params.template.trim().length > 0;
    const sourceConflict = hasConflictingSources(params);
    const repoCheck = hasRepo
      ? validateRepoUrl(params.repo)
      : { ok: true as const, value: "" };
    const templateCheck = hasTemplate
      ? validateTemplateId(params.template)
      : { ok: true as const, value: "" };
    const refCheck = validateGitRef(params.ref);
    const subdirCheck = validateSubdir(params.subdir);
    const nameCheck = validateWorkerName(params.name);
    const instanceCheck = normalizeInstanceUrl(selectedUrl);
    return {
      hasSource: hasRepo || hasTemplate,
      sourceConflict,
      sourceConflictError: sourceConflict
        ? "Choose either a Git repository URL or a template ID, not both."
        : null,
      repoError: repoCheck.ok ? null : repoCheck.error,
      templateError: templateCheck.ok ? null : templateCheck.error,
      refError: refCheck.ok ? null : refCheck.error,
      subdirError: subdirCheck.ok ? null : subdirCheck.error,
      nameError: nameCheck.ok ? null : nameCheck.error,
      instanceError: instanceCheck.ok ? null : instanceCheck.error,
    };
  }, [params, selectedUrl]);

  const deepLink = useMemo(
    () => buildInstanceDeployUrl(selectedUrl, params),
    [selectedUrl, params],
  );
  const cliCommand = useMemo(
    () => buildCliDeployCommand(params, shellDialect),
    [params, shellDialect],
  );
  const shareableLink = useMemo(
    () => buildShareableDeployLink(params),
    [params],
  );
  const badgeMarkdown = shareableLink
    ? `[![Deploy to open-compute](https://open-compute.dev/favicon.svg)](${shareableLink})`
    : null;

  function handleAddInstance(event: FormEvent) {
    event.preventDefault();
    setInstanceError(null);
    const normalized = normalizeInstanceUrl(newUrl);
    if (!normalized.ok) {
      setInstanceError(normalized.error);
      return;
    }
    const label = newLabel.trim() || new URL(normalized.value).host;
    const existing = instances.find((item) => item.url === normalized.value);
    const next = existing
      ? instances.map((item) =>
          item.url === normalized.value ? { ...item, label } : item,
        )
      : [
          ...instances,
          {
            id: `inst-${Date.now()}`,
            label,
            url: normalized.value,
          },
        ];
    setInstances(next);
    writeSavedInstances(next);
    setSelectedUrl(normalized.value);
    setNewLabel("");
    setNewUrl("");
  }

  function handleRemoveInstance(targetUrl: string) {
    const remaining = instances.filter((item) => item.url !== targetUrl);
    const next = remaining.length > 0 ? remaining : [DEFAULT_LOCAL_INSTANCE];
    setInstances(next);
    writeSavedInstances(next);
    if (selectedUrl === targetUrl && next[0]) {
      setSelectedUrl(next[0].url);
    }
  }

  async function handleCopy(text: string, target: "cli" | "badge") {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedTarget(target);
      window.setTimeout(() => {
        setCopiedTarget((current) => (current === target ? null : current));
      }, 2000);
    } catch {
      setCopiedTarget(null);
    }
  }

  const selectedInstance = instances.find((item) => item.url === selectedUrl);

  return (
    <div className="deploy-grid">
      <section className="deploy-card" aria-labelledby="deploy-source-heading">
        <div className="deploy-card__header">
          <div>
            <p className="deploy-kicker">Step 1 · Source</p>
            <h2 id="deploy-source-heading">Repository or template</h2>
          </div>
          <span className="deploy-pill">Read-only review first</span>
        </div>

        <p className="deploy-muted">
          Review the exact source that will be handed to your self-hosted{" "}
          <code>ocd</code> dashboard. Opening this page or clicking the handoff
          link never triggers a deployment automatically.
        </p>

        <div className="deploy-fields">
          <label className="deploy-field">
            <span>Public HTTPS Git repository</span>
            <input
              type="url"
              value={params.repo}
              onChange={(event) =>
                setParams((current) => ({
                  ...current,
                  repo: event.target.value,
                }))
              }
              placeholder="https://github.com/org/worker-app"
              autoComplete="off"
              spellCheck={false}
            />
            {validation.repoError ? (
              <span role="alert" className="deploy-error">
                {validation.repoError}
              </span>
            ) : null}
          </label>

          <div className="deploy-fields-row">
            <label className="deploy-field">
              <span>Ref (branch, tag, or commit)</span>
              <input
                type="text"
                value={params.ref}
                onChange={(event) =>
                  setParams((current) => ({
                    ...current,
                    ref: event.target.value,
                  }))
                }
                placeholder="main"
                autoComplete="off"
                spellCheck={false}
              />
              {validation.refError ? (
                <span role="alert" className="deploy-error">
                  {validation.refError}
                </span>
              ) : null}
            </label>

            <label className="deploy-field">
              <span>Subdirectory (optional)</span>
              <input
                type="text"
                value={params.subdir}
                onChange={(event) =>
                  setParams((current) => ({
                    ...current,
                    subdir: event.target.value,
                  }))
                }
                placeholder="apps/worker"
                autoComplete="off"
                spellCheck={false}
              />
              {validation.subdirError ? (
                <span role="alert" className="deploy-error">
                  {validation.subdirError}
                </span>
              ) : null}
            </label>
          </div>

          <div className="deploy-fields-row">
            <label className="deploy-field">
              <span>Template ID (optional)</span>
              <input
                type="text"
                value={params.template}
                onChange={(event) =>
                  setParams((current) => ({
                    ...current,
                    template: event.target.value,
                  }))
                }
                placeholder="kv-counter"
                autoComplete="off"
                spellCheck={false}
              />
              {validation.templateError ? (
                <span role="alert" className="deploy-error">
                  {validation.templateError}
                </span>
              ) : null}
            </label>

            <label className="deploy-field">
              <span>Worker name override (optional)</span>
              <input
                type="text"
                value={params.name}
                onChange={(event) =>
                  setParams((current) => ({
                    ...current,
                    name: event.target.value,
                  }))
                }
                placeholder="my-worker"
                autoComplete="off"
                spellCheck={false}
              />
              {validation.nameError ? (
                <span role="alert" className="deploy-error">
                  {validation.nameError}
                </span>
              ) : null}
            </label>
          </div>
          {validation.sourceConflictError ? (
            <p role="alert" className="deploy-error">
              {validation.sourceConflictError}
            </p>
          ) : null}
        </div>
      </section>

      <section
        className="deploy-card"
        aria-labelledby="deploy-instance-heading"
      >
        <div className="deploy-card__header">
          <div>
            <p className="deploy-kicker">Step 2 · Target instance</p>
            <h2 id="deploy-instance-heading">Choose your ocd instance</h2>
          </div>
          <span className="deploy-pill">Stored in browser only</span>
        </div>

        <p className="deploy-muted">
          Saved instance URLs live only in this browser&apos;s local storage and
          are never sent to <code>open-compute.dev</code>. No tokens or secrets
          are ever placed in redirect links.
        </p>

        <div
          className="deploy-instance-list"
          role="radiogroup"
          aria-label="Saved open-compute instances"
        >
          {instances.map((item) => {
            const active = item.url === selectedUrl;
            return (
              <div
                key={item.url}
                className={
                  active
                    ? "deploy-instance deploy-instance--active"
                    : "deploy-instance"
                }
              >
                <label className="deploy-instance__select">
                  <input
                    type="radio"
                    name="ocd-instance"
                    checked={active}
                    onChange={() => setSelectedUrl(item.url)}
                  />
                  <span className="deploy-instance__meta">
                    <strong>{item.label}</strong>
                    <code>{item.url}</code>
                  </span>
                </label>
                {instances.length > 1 ||
                item.url !== DEFAULT_LOCAL_INSTANCE.url ? (
                  <button
                    type="button"
                    className="deploy-text-btn"
                    onClick={() => handleRemoveInstance(item.url)}
                    aria-label={`Remove ${item.label}`}
                  >
                    Remove
                  </button>
                ) : null}
              </div>
            );
          })}
        </div>

        <form className="deploy-add-form" onSubmit={handleAddInstance}>
          <label className="deploy-field">
            <span>Label</span>
            <input
              type="text"
              value={newLabel}
              onChange={(event) => setNewLabel(event.target.value)}
              placeholder="Production homelab"
              autoComplete="off"
            />
          </label>
          <label className="deploy-field">
            <span>Instance URL</span>
            <input
              type="url"
              value={newUrl}
              onChange={(event) => setNewUrl(event.target.value)}
              placeholder="https://ocd.example.com"
              autoComplete="off"
              spellCheck={false}
            />
          </label>
          <button type="submit" className="deploy-btn deploy-btn--secondary">
            Save instance
          </button>
        </form>
        {instanceError ? (
          <p role="alert" className="deploy-error">
            {instanceError}
          </p>
        ) : null}
      </section>

      <section
        className="deploy-card deploy-card--wide"
        aria-labelledby="deploy-handoff-heading"
      >
        <div className="deploy-card__header">
          <div>
            <p className="deploy-kicker">Step 3 · Review &amp; hand off</p>
            <h2 id="deploy-handoff-heading">
              Open Dashboard wizard or run CLI
            </h2>
          </div>
          <span className="deploy-pill">Zero tokens in URL</span>
        </div>

        <dl className="deploy-summary">
          <div>
            <dt>Target instance</dt>
            <dd>
              <strong>{selectedInstance?.label ?? "Custom"}</strong>{" "}
              <code>{selectedUrl}</code>
            </dd>
          </div>
          <div>
            <dt>Source</dt>
            <dd>
              {validation.sourceConflict ? (
                <span role="alert" className="deploy-error">
                  {validation.sourceConflictError}
                </span>
              ) : params.repo.trim() ? (
                <code>{params.repo.trim()}</code>
              ) : params.template.trim() ? (
                <code>template:{params.template.trim()}</code>
              ) : (
                <span className="deploy-muted">
                  Enter a repository URL or template ID above.
                </span>
              )}
            </dd>
          </div>
          {params.ref.trim() ? (
            <div>
              <dt>Ref</dt>
              <dd>
                <code>{params.ref.trim()}</code>
              </dd>
            </div>
          ) : null}
          {params.subdir.trim() ? (
            <div>
              <dt>Subdirectory</dt>
              <dd>
                <code>{params.subdir.trim()}</code>
              </dd>
            </div>
          ) : null}
        </dl>

        <div className="deploy-actions">
          {deepLink ? (
            <a
              href={deepLink}
              rel="noopener noreferrer"
              className="deploy-btn deploy-btn--primary"
            >
              Open in Dashboard Deploy Wizard →
            </a>
          ) : (
            <button
              type="button"
              disabled
              className="deploy-btn deploy-btn--primary"
            >
              Open in Dashboard Deploy Wizard →
            </button>
          )}
          {deepLink ? (
            <code className="deploy-link-preview">{deepLink}</code>
          ) : null}
        </div>

        <div className="deploy-cli-box">
          <div className="deploy-cli-box__head">
            <div>
              <h3>CLI fallback (shell-safe)</h3>
              <p className="deploy-muted">
                Prefer local builds or terminal review? Copy the quoted{" "}
                <code>ocd</code> command for your shell.
              </p>
            </div>
            <div className="deploy-segmented" role="group" aria-label="Shell">
              <button
                type="button"
                className={shellDialect === "posix" ? "is-active" : undefined}
                onClick={() => setShellDialect("posix")}
              >
                bash / zsh
              </button>
              <button
                type="button"
                className={
                  shellDialect === "powershell" ? "is-active" : undefined
                }
                onClick={() => setShellDialect("powershell")}
              >
                PowerShell
              </button>
            </div>
          </div>

          <div className="deploy-code-row">
            <pre>
              <code>
                {cliCommand ??
                  "# Enter a valid https:// repository URL or template ID to generate a command"}
              </code>
            </pre>
            <button
              type="button"
              className="deploy-btn deploy-btn--secondary"
              disabled={!cliCommand}
              onClick={() => {
                if (cliCommand) void handleCopy(cliCommand, "cli");
              }}
            >
              {copiedTarget === "cli" ? "Copied" : "Copy command"}
            </button>
          </div>
        </div>

        {badgeMarkdown ? (
          <details className="deploy-badge-details">
            <summary>
              Embed static “Deploy to open-compute” README badge
            </summary>
            <div className="deploy-code-row">
              <pre>
                <code>{badgeMarkdown}</code>
              </pre>
              <button
                type="button"
                className="deploy-btn deploy-btn--secondary"
                onClick={() => void handleCopy(badgeMarkdown, "badge")}
              >
                {copiedTarget === "badge" ? "Copied" : "Copy Markdown"}
              </button>
            </div>
          </details>
        ) : null}
      </section>
    </div>
  );
}
