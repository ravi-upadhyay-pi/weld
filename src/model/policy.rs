use anyhow::Result;
use anyhow::bail;
use clap::ValueEnum;
use serde::Deserialize;
use serde::Serialize;

/// Unified manifest filename used for repositories and workspaces.
pub const MANIFEST_FILE: &str = "WELD";

/// Default age threshold (in days) after which unreferenced CAS blobs are stale.
pub const DEFAULT_STALE_CAS_DAYS: u32 = 14;

/// Default maximum number of graph nodes retained in the resident daemon.
pub const DEFAULT_DAEMON_MAX_NODES: usize = 50_000;

/// Controls whether local action execution uses OS sandboxing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    Auto,
    Off,
}

/// Parses a sandbox mode string (`auto` or `off`).
pub fn parse_sandbox_mode(raw: &str) -> Result<SandboxMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(SandboxMode::Auto),
        "off" => Ok(SandboxMode::Off),
        _ => bail!("invalid sandbox mode '{raw}': expected auto or off"),
    }
}

/// Controls which executed `Run` actions upload results to the remote action cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum CacheUploadScope {
    #[default]
    Frontier,
    All,
}

/// Parses a remote cache upload scope string (`frontier` or `all`).
pub fn parse_cache_upload_scope(raw: &str) -> Result<CacheUploadScope> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "frontier" => Ok(CacheUploadScope::Frontier),
        "all" => Ok(CacheUploadScope::All),
        _ => bail!("invalid cache upload scope '{raw}': expected frontier or all"),
    }
}

/// Controls which local CAS blobs and action-cache entries are retained across builds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CasRetention {
    #[default]
    All,
    Frontier,
}

/// Parses a local CAS retention mode string (`all` or `frontier`).
pub fn parse_cas_retention(raw: &str) -> Result<CasRetention> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(CasRetention::All),
        "frontier" => Ok(CasRetention::Frontier),
        _ => bail!("invalid cas retention mode '{raw}': expected all or frontier"),
    }
}

/// Optional storage and daemon retention overrides declared in configuration files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    pub stale_cas_days: Option<u32>,
    pub prune_cas_on_graph_prune: Option<bool>,
    pub daemon_max_nodes: Option<usize>,
    pub cas_retention: Option<CasRetention>,
}

/// Effective storage and daemon retention settings after applying defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedStorageConfig {
    pub stale_cas_days: u32,
    pub prune_cas_on_graph_prune: bool,
    pub daemon_max_nodes: usize,
    pub cas_retention: CasRetention,
}

impl StorageConfig {
    /// Overlays any fields set on `overlay` onto `self` without clearing unspecified fields.
    pub fn merge(&mut self, overlay: &StorageConfig) {
        if let Some(days) = overlay.stale_cas_days {
            self.stale_cas_days = Some(days);
        }
        if let Some(prune) = overlay.prune_cas_on_graph_prune {
            self.prune_cas_on_graph_prune = Some(prune);
        }
        if let Some(max_nodes) = overlay.daemon_max_nodes {
            self.daemon_max_nodes = Some(max_nodes);
        }
        if let Some(retention) = overlay.cas_retention {
            self.cas_retention = Some(retention);
        }
    }

    /// Resolves optional overrides into concrete values using default thresholds.
    pub fn resolve(&self) -> ResolvedStorageConfig {
        ResolvedStorageConfig {
            stale_cas_days: self.stale_cas_days.unwrap_or(DEFAULT_STALE_CAS_DAYS),
            prune_cas_on_graph_prune: self.prune_cas_on_graph_prune.unwrap_or(false),
            daemon_max_nodes: self.daemon_max_nodes.unwrap_or(DEFAULT_DAEMON_MAX_NODES),
            cas_retention: self.cas_retention.unwrap_or_default(),
        }
    }
}

/// Controls CLI presentation style across terminals, AI agents, and CI environments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum UiMode {
    #[default]
    Auto,
    Interactive,
    Agent,
    Ci,
    Quiet,
}

/// Parses a UI mode string (`auto`, `interactive`, `agent`, `ci`, or `quiet`).
pub fn parse_ui_mode(raw: &str) -> Result<UiMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(UiMode::Auto),
        "interactive" => Ok(UiMode::Interactive),
        "agent" => Ok(UiMode::Agent),
        "ci" => Ok(UiMode::Ci),
        "quiet" => Ok(UiMode::Quiet),
        _ => bail!("invalid ui mode '{raw}': expected auto, interactive, agent, ci, or quiet"),
    }
}

/// Controls whether repository change detection prefers an OS watcher or pure VCS delta checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum WatcherMode {
    #[default]
    Auto,
    Os,
    Vcs,
}

/// Parses a watcher mode string (`auto`, `os`, or `vcs`).
pub fn parse_watcher_mode(raw: &str) -> Result<WatcherMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(WatcherMode::Auto),
        "os" => Ok(WatcherMode::Os),
        "vcs" => Ok(WatcherMode::Vcs),
        _ => bail!("invalid watcher mode '{raw}': expected auto, os, or vcs"),
    }
}

/// Resolves effective watcher mode using precedence: CLI flag > `WELD_WATCHER` > manifest > `Auto`.
pub fn resolve_watcher_mode(
    cli: Option<WatcherMode>,
    env_val: Option<&str>,
    manifest: Option<WatcherMode>,
) -> Result<WatcherMode> {
    if let Some(mode) = cli {
        return Ok(mode);
    }
    if let Some(raw) = env_val
        && !raw.trim().is_empty()
    {
        return parse_watcher_mode(raw);
    }
    Ok(manifest.unwrap_or(WatcherMode::Auto))
}

/// Controls when dirty graph mutations and CAS stamps are flushed to SQLite.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PersistencePolicy {
    #[default]
    Always,
    OnDemand,
    OnSuccess,
}

/// Parses a persistence policy string (`always`, `on_demand`/`on-demand`, `on_success`/`on-success`).
pub fn parse_persistence_policy(raw: &str) -> Result<PersistencePolicy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "always" => Ok(PersistencePolicy::Always),
        "on_demand" | "on-demand" => Ok(PersistencePolicy::OnDemand),
        "on_success" | "on-success" => Ok(PersistencePolicy::OnSuccess),
        _ => bail!("invalid persistence mode '{raw}': expected always, on_demand, or on_success"),
    }
}

/// Outcome metadata inspected by a `PersistenceTrigger` after a command completes.
#[derive(Debug, Clone, Copy)]
pub struct PersistenceEvent<'a> {
    pub command_ok: bool,
    pub force_persist: bool,
    pub command_name: &'a str,
}

/// Pluggable policy determining whether dirty workspace state flushes after a command.
pub trait PersistenceTrigger: Send + Sync {
    fn should_flush(&self, event: PersistenceEvent<'_>) -> bool;
}

impl PersistenceTrigger for PersistencePolicy {
    fn should_flush(&self, event: PersistenceEvent<'_>) -> bool {
        if event.force_persist {
            return true;
        }
        match self {
            Self::Always => true,
            Self::OnSuccess => event.command_ok,
            Self::OnDemand => false,
        }
    }
}
