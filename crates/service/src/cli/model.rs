use super::*;

/// Parsed command-line interface arguments.
#[derive(Debug, Parser)]
#[command(name = "ocd", version, about = "Open Compute daemon")]
pub struct Cli {
    /// Exact configuration path; relative values use the startup working directory.
    #[arg(long, global = true, conflicts_with = "instance")]
    pub config: Option<PathBuf>,
    /// Explicit `.env` file supplying instance configuration values; never auto-discovered.
    #[arg(long = "env-file", global = true)]
    pub env_file: Option<PathBuf>,
    /// Exact registered instance ID.
    #[arg(long, global = true, conflicts_with = "config")]
    pub instance: Option<InstanceSelector>,
    /// Select the system OCD scope instead of the current user's scope.
    #[arg(long, global = true, default_value_t = false)]
    pub system: bool,
    /// Skip upgrade reminder and asynchronous update-check refresh for this invocation.
    #[arg(long, global = true, default_value_t = false)]
    pub no_update_check: bool,
    /// Subcommand.
    #[command(subcommand)]
    pub command: Command,
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the independently operated restricted Container engine Broker.
    ContainerBroker {
        /// Broker TOML configuration; separate from an instance configuration.
        #[arg(long, conflicts_with_all = ["config", "env_file", "instance", "system"])]
        broker_config: PathBuf,
    },
    /// Start the platform process in the foreground.
    Run,
    /// Run one standalone foreground instance backed by an isolated private root.
    Portable {
        /// Absolute path to the private instance root directory.
        #[arg(long, conflicts_with_all = ["config", "env_file", "instance", "system"])]
        data_dir: PathBuf,
        /// Loopback bind address (`127.0.0.1:<port>` or `[::1]:<port>`).
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: String,
        /// Shut down gracefully when the exclusive stdin pipe closes (EOF).
        #[arg(long, default_value_t = false)]
        lifetime_stdin: bool,
    },
    /// Start the one managed daemon service in the selected scope.
    Start,
    /// Stop the one managed daemon service in the selected scope.
    Stop,
    /// Restart the one managed daemon service in the selected scope.
    Restart,
    /// Show the selected daemon scope status.
    Status {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show recent service logs.
    Logs {
        /// Follow log output when supported.
        #[arg(long)]
        follow: bool,
    },
    /// Open the operator Dashboard with a one-time login URL.
    Dashboard {
        /// Print the URL without launching a browser.
        #[arg(long)]
        no_open: bool,
        /// Emit versioned JSON (includes the short-lived URL only).
        #[arg(long)]
        json: bool,
    },
    /// Create a first-host configuration, secrets, and managed service.
    Setup {
        /// Apply recommended defaults without prompts.
        #[arg(long, default_value_t = false)]
        yes: bool,
    },
    /// List registered instances in the selected daemon scope.
    Instances {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Instance registration utilities.
    Instance {
        /// Instance subcommand.
        #[command(subcommand)]
        command: InstanceCommand,
    },
    /// Clean regenerable daemon or instance cache entries.
    Cache {
        /// Cache subcommand.
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Manage explicit remote open-compute Cf targets.
    Target {
        /// Target subcommand.
        #[command(subcommand)]
        command: TargetCommand,
    },
    /// Run the exact project-local Cf against one selected open-compute target.
    Cf {
        /// Explicit remote target name; mutually exclusive with --instance and --config.
        #[arg(long, conflicts_with_all = ["instance", "config"])]
        target: Option<open_compute_core::TargetName>,
        /// Project directory used as the executable resolution root and child cwd.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Cf command and its opaque trailing arguments.
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true, trailing_var_arg = true)]
        arguments: Vec<OsString>,
    },
    /// Offline Worker build utilities; these do not require platform configuration.
    Worker {
        /// Worker subcommand.
        #[command(subcommand)]
        command: WorkerCommand,
    },
    /// Configuration utilities.
    Config {
        /// Config subcommand.
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Inspect and operate the formally pinned managed Caddy.
    Caddy {
        /// Caddy subcommand.
        #[command(subcommand)]
        command: CaddyCommand,
    },
    /// Read-only (or explicit `--full`) environment checks.
    Doctor {
        /// Authorize object-storage canary and temporary workerd compile/start/stop.
        #[arg(long)]
        full: bool,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the versioned P1 product and release capability contract.
    Capabilities {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Offline full-platform snapshot operations.
    Backup {
        /// Backup subcommand.
        #[command(subcommand)]
        command: BackupCommand,
    },
    /// Generate a bounded, secret-scanned local support archive.
    SupportBundle {
        /// Absolute nonexistent output tar path.
        #[arg(long)]
        output: PathBuf,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Offline scheduler recovery utilities.
    Scheduler {
        /// Scheduler subcommand.
        #[command(subcommand)]
        command: SchedulerCommand,
    },
    /// Print the licenses included in this executable.
    Licenses,
    /// List or print an embedded operator runbook.
    Docs {
        /// Runbook name from the list, without the .md suffix.
        name: Option<String>,
    },
    /// Replace this install with a newer formal release, or run staged same-host migration steps.
    Upgrade {
        /// Optional staged migration subcommand (`plan`, `prepare`, `switch`, `recover`).
        #[command(subcommand)]
        command: Option<UpgradeCommand>,
        /// Exact stable `SemVer` to install; default is the latest stable release.
        #[arg(conflicts_with_all = ["restore"])]
        version: Option<String>,
        /// Resolve and verify only; do not replace the binary.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Replace the binary without restarting the scoped daemon.
        #[arg(long, default_value_t = false)]
        no_restart: bool,
        /// Restore the retained pre-upgrade binary and receipt after an interrupted upgrade.
        #[arg(long, default_value_t = false, conflicts_with_all = ["version", "dry_run", "no_restart"])]
        restore: bool,
    },
    /// Remove the receipt-owned program while preserving instance data by default.
    Uninstall {
        /// Also irreversibly delete local state for every owned instance.
        #[arg(long, default_value_t = false)]
        purge: bool,
        /// Confirm a destructive non-interactive purge.
        #[arg(long, default_value_t = false, requires = "purge")]
        yes: bool,
        /// Print the resolved operation without mutating anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Irreversibly delete one exact registered local instance.
    Purge {
        /// Confirm a destructive non-interactive purge.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Print the resolved deletion plan without mutating anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Deploy a Git repository or verified starter template through the unified P29 pipeline.
    Deploy {
        /// Public HTTPS Git URL or local Git repository/project path.
        source: Option<String>,
        /// Branch, tag, or exact 40-char commit OID.
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Relative subdirectory inside the repository.
        #[arg(long)]
        subdir: Option<String>,
        /// Worker script name override.
        #[arg(long)]
        name: Option<String>,
        /// Starter template ID from the signed catalog.
        #[arg(long)]
        template: Option<String>,
        /// Build mode: `auto`, `direct_upload`, `local_build`, or `broker_build`.
        #[arg(long, default_value = "auto")]
        build_mode: String,
        /// Emit the read-only `DeployPlan` without mutating resources or deploying.
        #[arg(long, default_value_t = false)]
        plan: bool,
        /// Confirm execution of the resolved `DeployPlan`.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Emit versioned JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Secret environment variable name(s) to forward via the secret API (never pass values on argv).
        #[arg(long = "secret-env")]
        secret_env: Vec<String>,
        /// Running `ocd` base URL (e.g. `http://127.0.0.1:8787`).
        #[arg(long)]
        api_url: Option<String>,
        /// Target account/instance public ID on the `ocd` server.
        #[arg(long)]
        account_id: Option<String>,
        /// Environment variable holding the `ocd` API Bearer token (default `OPEN_COMPUTE_API_TOKEN`).
        #[arg(long)]
        token_env: Option<String>,
    },
    /// Inspect, sync, and deploy starter templates from the signed Ed25519 catalog.
    Templates {
        /// Template catalog subcommand.
        #[command(subcommand)]
        command: TemplatesCommand,
    },
    /// Detached update-check helper (not for interactive use).
    #[command(name = "__update_check", hide = true)]
    UpdateCheck,
    /// Read-only target-binary upgrade compatibility check.
    #[command(name = "__upgrade_preflight", hide = true)]
    UpgradePreflight {
        /// Emit structured JSON preflight diagnostics.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

/// `ocd upgrade` 4-step same-host migration subcommands.
#[derive(Clone, Debug, Subcommand)]
pub enum UpgradeCommand {
    /// Read-only compatibility plan across every registered instance in scope (or `--config`).
    Plan {
        /// Emit versioned JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Stage and verify copy-based migration in an isolated directory, emitting an `operation_id`.
    Prepare {
        /// Optional explicit isolated staging parent directory.
        #[arg(long)]
        staging_dir: Option<PathBuf>,
        /// Emit versioned JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Quiesce writes, re-verify, and cut over using one verified `operation_id`.
    Switch {
        /// Verified `operation_id` returned by `ocd upgrade prepare`.
        #[arg(long)]
        operation_id: String,
        /// Emit versioned JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Idempotently recover or roll back an interrupted pre-write cutover by `operation_id`.
    Recover {
        /// Verified `operation_id` returned by `ocd upgrade prepare`.
        #[arg(long)]
        operation_id: String,
        /// Emit versioned JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

/// `ocd caddy` subcommands.
#[derive(Clone, Debug, Subcommand)]
pub enum CaddyCommand {
    /// Print the embedded Caddy version and pin without materializing it.
    Version,
    /// Print the exact module inventory from the embedded Caddy.
    ListModules,
    /// Format one operator Caddyfile to stdout without modifying it.
    Fmt {
        /// Operator-owned Caddyfile.
        file: PathBuf,
    },
    /// Validate the complete platform and operator Caddy configuration.
    Validate,
    /// Atomically apply the managed Caddy config through the running scoped daemon.
    Reload,
    /// Print secret-free managed Caddy and TLS state.
    Status,
}

/// `ocd target` subcommands.
#[derive(Debug, Subcommand)]
pub enum TargetCommand {
    /// Add one explicit remote target.
    Add {
        /// Unique local target name.
        name: open_compute_core::TargetName,
        /// Remote origin followed by `/client/v4`.
        #[arg(long)]
        api_base_url: open_compute_core::TargetApiBaseUrl,
        /// Remote open-compute `InstanceId`.
        #[arg(long)]
        instance_id: open_compute_core::InstanceId,
        /// Absolute owner-only deployer token file.
        #[arg(long)]
        token_file: PathBuf,
    },
    /// List registered targets without reading credentials.
    List {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one target without reading its credential.
    Show {
        /// Exact target name.
        name: open_compute_core::TargetName,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Test authentication, account discovery, and capabilities.
    Test {
        /// Exact target name.
        name: open_compute_core::TargetName,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove one target record without deleting its token file.
    Remove {
        /// Exact target name.
        name: open_compute_core::TargetName,
    },
}

/// `ocd cache` subcommands.
#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Remove unpinned, regenerable entries from the selected cache scope.
    Clean {
        /// Include the daemon cache and every registered instance cache.
        #[arg(long, conflicts_with = "instance")]
        all: bool,
        /// Preview eligible entries without changing files or creating directories.
        #[arg(long)]
        dry_run: bool,
    },
}

/// `ocd instance` subcommands.
#[derive(Debug, Subcommand)]
pub enum InstanceCommand {
    /// Create and register a new instance through the running scoped daemon.
    Setup {
        /// Optional display name; the default config location uses `default` when absent.
        #[arg(long)]
        name: Option<open_compute_core::InstanceName>,
        /// Explicit instance data directory, independent of the config path.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Accept the displayed defaults without an interactive prompt.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Persist startup intent in ocd.toml.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        autostart: bool,
        /// Start the instance immediately after registration.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        start: bool,
    },
    /// Start one registered instance in the running scoped daemon.
    Start {
        /// Registered instance ID or unique display name.
        selector: InstanceSelector,
    },
    /// Stop one registered instance without changing autostart.
    Stop {
        /// Registered instance ID or unique display name.
        selector: InstanceSelector,
    },
    /// Restart one registered instance without changing autostart.
    Restart {
        /// Registered instance ID or unique display name.
        selector: InstanceSelector,
    },
    /// Register an initialized instance config with the running scoped daemon.
    Add,
    /// Stop and remove one registration without deleting config or data.
    Remove {
        /// Registered instance ID or unique display name.
        selector: Option<InstanceSelector>,
    },
}

/// `ocd config` subcommands.
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Write a complete starter TOML to stdout, without initializing files or secrets.
    Init {
        /// Absolute data directory to put in the generated configuration.
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Static parse and validation only.
    Check {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the public gateway DNS records and required inbound ports.
    GatewayDnsPlan {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Probe public UDP/TCP 53 forwarding and authoritative ACME SOA/NS answers.
    GatewayChallengeProbe {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify public gateway DNS through public resolvers and the parent authority.
    GatewayDnsVerify {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
        /// Public recursive DNS server address; repeat to require multiple resolvers.
        #[arg(long)]
        resolver: Vec<std::net::SocketAddr>,
    },
    /// Verify the managed Worker wildcard certificate and HTTPS route.
    GatewayTlsProbe {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ocd worker` developer-tool subcommands.
#[derive(Debug, Subcommand)]
pub enum WorkerCommand {
    /// Read versioned build JSON on stdin and write a canonical binary bundle to stdout.
    Bundle,
}

/// `ocd backup` subcommands.
#[derive(Debug, Subcommand)]
pub enum BackupCommand {
    /// Create and fully verify a committed offline snapshot.
    Create {
        /// Bounded human-readable audit label.
        #[arg(long)]
        name: String,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// List authenticated committed snapshots for this platform.
    List {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect one authenticated committed snapshot.
    Inspect {
        /// `UUIDv7` snapshot identity.
        #[arg(long = "snapshot")]
        snapshot_id: String,
        /// Stream and hash every owned object and immutable reference.
        #[arg(long)]
        verify: bool,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete the exact authenticated owned objects for one snapshot.
    Delete {
        /// `UUIDv7` snapshot identity.
        #[arg(long = "snapshot")]
        snapshot_id: String,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Generate an authenticated retention dry-run plan without deleting objects.
    RetentionPlan {
        /// Retain this many newest committed snapshots unconditionally.
        #[arg(long)]
        keep_last: u32,
        /// Delete only snapshots at least this old, in seconds.
        #[arg(long)]
        max_age_seconds: Option<u64>,
        /// Retain snapshots with this exact label; may be repeated.
        #[arg(long = "keep-label")]
        keep_labels: Vec<String>,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove exact-layout incomplete uploads older than the configured grace period.
    CleanupIncomplete {
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove object bytes from one exact failed fresh-host restore staging identity.
    CleanupRestore {
        /// `UUIDv7` suffix reported by the retained failure receipt.
        #[arg(long = "staging")]
        staging_id: String,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Record that the documented post-restore product smoke completed successfully.
    AttestRestoreSmoke {
        /// Snapshot restored by the receipt being attested.
        #[arg(long = "snapshot")]
        snapshot_id: String,
        /// Explicit operator assertion that every documented smoke step passed.
        #[arg(long)]
        passed: bool,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restore one exact-release snapshot into a fresh data directory.
    Restore {
        /// `UUIDv7` snapshot identity.
        #[arg(long = "snapshot")]
        snapshot_id: String,
        /// Emit versioned JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ocd scheduler` subcommands.
#[derive(Debug, Subcommand)]
pub enum SchedulerCommand {
    /// Quarantine an uninspectable scheduler database and create an empty replacement.
    RecoverCorrupt {
        /// Unique directory name created below `data/diagnostics/scheduler-recovery/`.
        #[arg(long)]
        backup_name: String,
    },
}

/// `ocd templates` subcommands.
#[derive(Debug, Subcommand)]
pub enum TemplatesCommand {
    /// List verified templates from the offline or synced Ed25519-signed catalog.
    List {
        /// Filter by category (e.g. `storage`, `database`).
        #[arg(long)]
        category: Option<String>,
        /// Free-text search query across template IDs, names, and summaries.
        #[arg(long)]
        query: Option<String>,
        /// Show only templates compatible with this `ocd` release.
        #[arg(long, default_value_t = false)]
        compatible_only: bool,
        /// Emit versioned JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show detailed metadata and binding requirements for one template.
    Show {
        /// Template ID (e.g. `kv-counter`, `d1-tasks`, `r2-files`).
        id: String,
        /// Emit versioned JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Explicitly fetch and Ed25519-verify the remote signed catalog with `ETag` support.
    Sync {
        /// Optional override URL for `catalog.json` (verifies `<url>.sig`).
        #[arg(long)]
        url: Option<String>,
        /// Emit versioned JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Plan or deploy a starter template through the unified P29 deploy pipeline.
    Deploy {
        /// Template ID (e.g. `kv-counter`, `d1-tasks`, `r2-files`).
        id: String,
        /// Optional Worker script name override.
        #[arg(long)]
        name: Option<String>,
        /// Emit the read-only `DeployPlan` without mutating resources.
        #[arg(long = "plan", default_value_t = false)]
        plan_only: bool,
        /// Confirm execution of the resolved `DeployPlan`.
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Emit versioned JSON output.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Running `ocd` base URL (e.g. `http://127.0.0.1:8787`).
        #[arg(long)]
        api_url: Option<String>,
        /// Target account/instance public ID on the `ocd` server.
        #[arg(long)]
        account_id: Option<String>,
        /// Environment variable holding the `ocd` API Bearer token.
        #[arg(long)]
        token_env: Option<String>,
    },
}
