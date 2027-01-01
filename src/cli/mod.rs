pub mod progress;
pub mod render;
pub mod ui;

use std::path::PathBuf;
use std::str::FromStr;

use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;

use crate::model::CacheUploadScope;
use crate::model::PersistencePolicy;
use crate::model::SandboxMode;
use crate::model::UiMode;
use crate::model::WatcherMode;

/// Semantic version string shared by CLI `--version` and daemon binary checks.
pub const WELD_VERSION: &str = "0.2.0";

/// Build, test, run, and query Starlark targets using a persistent local graph.
#[derive(Debug, Parser)]
#[command(
    name = "weld",
    version = WELD_VERSION,
    after_help = "Targets: //:app, //pkg:name, :local, //pkg/..., //..., @repo//..."
)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Command,
    /// Use this repository instead of searching from the working directory.
    #[arg(long = "repo", global = true, value_name = "DIR")]
    pub repo_override: Option<PathBuf>,
    /// Maximum number of parallel worker threads.
    #[arg(short = 'j', long = "jobs", global = true, value_name = "N")]
    pub jobs: Option<usize>,
    /// Override a configuration value (`section.key=value`).
    #[arg(
        short = 'c',
        long = "config",
        global = true,
        value_name = "SECTION.KEY=VALUE"
    )]
    pub config_overrides: Vec<String>,
    /// Override an external repository with a local checkout (`REPO=PATH`).
    #[arg(long = "override", global = true, value_name = "REPO=PATH")]
    pub repo_overrides: Vec<String>,
    /// Connect to a remote REAPI v2 cache endpoint (`host:port`).
    #[arg(long = "remote-cache", global = true, value_name = "ADDR")]
    pub remote_cache: Option<String>,
    /// Upload locally executed action results to the remote REAPI v2 cache.
    #[arg(long = "remote-cache-upload", global = true)]
    pub remote_cache_upload: bool,
    /// Control which executed actions upload results to the remote REAPI v2 cache (`frontier` or `all`).
    #[arg(long = "remote-cache-upload-scope", global = true, value_enum)]
    pub remote_cache_upload_scope: Option<CacheUploadScopeArg>,
    /// Require `WELD.lock` to cover all external Git dependencies without updates.
    #[arg(long, global = true)]
    pub locked: bool,
    /// Disable network access for Git fetches and remote cache requests.
    #[arg(long, global = true)]
    pub offline: bool,
    /// Run directly in the current process instead of using a resident workspace daemon.
    #[arg(long = "no-daemon", global = true)]
    pub no_daemon: bool,
    /// Print a machine-readable result on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Control CLI progress, colors, and summary formatting on stderr.
    #[arg(long, global = true, value_enum)]
    pub ui: Option<UiArg>,
    /// Control when graph state and CAS stamps are flushed to SQLite.
    #[arg(long, global = true, value_enum)]
    pub persistence: Option<PersistenceArg>,
    /// Select workspace change detection backend (`auto`, `os`, or `vcs`).
    #[arg(long, global = true, value_enum)]
    pub watcher: Option<WatcherArg>,
    /// Control whether local action execution uses OS sandboxing (`auto` or `off`).
    #[arg(long, global = true, value_enum)]
    pub sandbox: Option<SandboxArg>,
    /// Write incremental build counters to a separate file.
    #[arg(long, global = true, value_name = "FILE")]
    pub stats_json: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Materialize the requested outputs without running tests.
    Build {
        #[arg(required = true, value_name = "TARGET")]
        targets: Vec<String>,
        /// Print `<label> <path>` lines for materialized outputs.
        #[arg(long = "show-outputs", alias = "show-output")]
        show_outputs: bool,
        /// Copy a single materialized file output atomically to `PATH`.
        #[arg(long = "out", value_name = "PATH")]
        out: Option<PathBuf>,
        /// Skip writing outputs under `weld-out/gen` while still running actions and validations.
        #[arg(
            long = "no-materialize",
            conflicts_with_all = ["materialize", "out", "show_outputs"]
        )]
        no_materialize: bool,
        /// Materialize outputs under `weld-out/gen`, overriding `build(materialize = False)`.
        #[arg(long = "materialize")]
        materialize: bool,
        /// Watch workspace files and rebuild incrementally when inputs change.
        #[arg(long)]
        watch: bool,
    },
    /// Run the selected tests and report cached and fresh results.
    Test {
        #[arg(required = true, value_name = "TARGET")]
        targets: Vec<String>,
        /// Select an exact case ID in a mapped test target.
        #[arg(long = "case", value_name = "ID")]
        case_filter: Option<String>,
        /// Filter mapped test cases by substring.
        #[arg(long = "filter", value_name = "SUBSTR")]
        filter: Option<String>,
        /// Ignore previously passing test results.
        #[arg(long)]
        rerun: bool,
        /// Watch workspace files and rerun affected tests when inputs change.
        #[arg(long)]
        watch: bool,
    },
    /// Build and run an executable. Pass arguments after `--`.
    Run {
        target: String,
        /// Rebuild and restart (or notify) the executable when workspace files change.
        #[arg(long)]
        watch: bool,
        /// Stream JSON rebuild notifications to the running process stdin instead of restarting.
        #[arg(long = "watch-notify", requires = "watch")]
        watch_notify: bool,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Build and install a runnable target into a bin directory.
    Install {
        /// Target label to build and install (required unless `--list` is set).
        #[arg(required_unless_present = "list", value_name = "TARGET")]
        target: Option<String>,
        /// Fetch and install from a remote Git repository URL.
        #[arg(long, value_name = "URL")]
        git: Option<String>,
        /// Git commit SHA, tag, or branch to install (requires `--git`).
        #[arg(long, value_name = "REV", requires = "git")]
        rev: Option<String>,
        /// Subdirectory inside the Git repository containing the target repo (requires `--git`).
        #[arg(long, value_name = "PATH", requires = "git")]
        subdir: Option<String>,
        /// Override the installed binary name.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Override the destination bin directory.
        #[arg(long = "bin-dir", value_name = "DIR")]
        bin_dir: Option<PathBuf>,
        /// Replace an existing unmanaged file or conflicting installed tool.
        #[arg(long)]
        force: bool,
        /// List installed tools from the install manifest.
        #[arg(
            long,
            conflicts_with_all = ["target", "git", "rev", "subdir", "name", "bin_dir", "force"]
        )]
        list: bool,
    },
    /// Remove a previously installed tool and its bundle directory.
    Uninstall {
        /// Installed tool name to remove.
        name: String,
    },
    /// Query declared targets and dependencies (`deps`, `rdeps`, `kind`, `set`).
    Uquery { expr: String },
    /// Query configured targets and resolved dependencies (respects `select()` and skips incompatible targets).
    Cquery { expr: String },
    /// Query declared actions (`deps`, `rdeps`, `kind`, `inputs`, `outputs`, `set`).
    Aquery { expr: String },
    /// Remove local build outputs and cached graph state under `weld-out/`.
    Clean {
        /// Remove stale or unreferenced cache entries instead of wiping `weld-out/`.
        #[arg(
            long = "stale",
            value_name = "DAYS",
            num_args = 0..=1,
            default_missing_value = "config"
        )]
        stale: Option<StaleCleanArg>,
    },
    /// Resolve external repositories and write deterministic JSON `WELD.lock`.
    Lock,
    /// Inspect repository metadata declared in `WELD`.
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Inspect multi-repo workspace members and dependency conflicts.
    #[command(subcommand)]
    Workspace(WorkspaceCommand),
    /// Transfer a graph checkpoint separately from artifact storage.
    #[command(subcommand)]
    State(StateCommand),
    /// Manage the resident local workspace daemon.
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Start the resident workspace daemon in the background if not already running.
    Start,
    /// Stop the running workspace daemon if present.
    Stop,
    /// Print status information for the workspace daemon.
    Status,
    /// Internal server loop executed by spawned daemon processes.
    #[command(hide = true)]
    Serve,
}

#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// Parse `WELD` and print its resolved declaration.
    Inspect {
        /// Directory containing `WELD` (defaults to current repo root).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Inspect a workspace `WELD` manifest, member paths, and cross-member pin conflicts.
    Status {
        /// Workspace root directory (defaults to nearest ancestor with a workspace `WELD`).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum StateCommand {
    /// Export a consistent checkpoint to a new file.
    Save { file: PathBuf },
    /// Seed an empty checkout from a trusted checkpoint.
    Restore { file: PathBuf },
    /// Flush any pending daemon graph overlay and CAS stamps to SQLite.
    Flush,
}

/// Parsed argument value for `weld clean --stale [DAYS]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleCleanArg {
    ConfigDefault,
    Days(u32),
}

impl FromStr for StaleCleanArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.eq_ignore_ascii_case("config") {
            return Ok(Self::ConfigDefault);
        }
        raw.parse::<u32>().map(Self::Days).map_err(|_| {
            format!("invalid --stale value '{raw}': expected non-negative integer days")
        })
    }
}

/// Controls which executed actions upload results to the remote REAPI v2 cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CacheUploadScopeArg {
    Frontier,
    All,
}

impl From<CacheUploadScopeArg> for CacheUploadScope {
    fn from(value: CacheUploadScopeArg) -> Self {
        match value {
            CacheUploadScopeArg::Frontier => Self::Frontier,
            CacheUploadScopeArg::All => Self::All,
        }
    }
}

/// Controls when dirty graph state and CAS stamps are persisted to SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PersistenceArg {
    Always,
    OnDemand,
    OnSuccess,
}

impl From<PersistenceArg> for PersistencePolicy {
    fn from(arg: PersistenceArg) -> Self {
        match arg {
            PersistenceArg::Always => Self::Always,
            PersistenceArg::OnDemand => Self::OnDemand,
            PersistenceArg::OnSuccess => Self::OnSuccess,
        }
    }
}

/// Selects OS filesystem watching vs Git delta reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WatcherArg {
    Auto,
    Os,
    Vcs,
}

impl From<WatcherArg> for WatcherMode {
    fn from(arg: WatcherArg) -> Self {
        match arg {
            WatcherArg::Auto => Self::Auto,
            WatcherArg::Os => Self::Os,
            WatcherArg::Vcs => Self::Vcs,
        }
    }
}

/// Controls whether local action execution uses OS sandboxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SandboxArg {
    Auto,
    Off,
}

impl From<SandboxArg> for SandboxMode {
    fn from(arg: SandboxArg) -> Self {
        match arg {
            SandboxArg::Auto => Self::Auto,
            SandboxArg::Off => Self::Off,
        }
    }
}

/// Controls CLI presentation style across terminals, AI agents, and CI environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum UiArg {
    Auto,
    Interactive,
    Agent,
    Ci,
    Quiet,
}

impl From<UiArg> for UiMode {
    fn from(arg: UiArg) -> Self {
        match arg {
            UiArg::Auto => Self::Auto,
            UiArg::Interactive => Self::Interactive,
            UiArg::Agent => Self::Agent,
            UiArg::Ci => Self::Ci,
            UiArg::Quiet => Self::Quiet,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit_cli.rs"]
mod tests;
