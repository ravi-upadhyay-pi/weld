use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

/// Unified manifest filename used for repositories and workspaces.
pub const MANIFEST_FILE: &str = "WELD";

/// Controls whether repository change detection prefers an OS watcher or pure VCS delta checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
