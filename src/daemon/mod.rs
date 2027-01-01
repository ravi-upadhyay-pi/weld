#[cfg(unix)]
mod client;
#[cfg(unix)]
mod paths;
pub mod protocol;
#[cfg(unix)]
mod server;

use std::env;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
#[cfg(not(unix))]
use anyhow::bail;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::DaemonCommand;
use crate::cli::progress::ProgressReporter;
use crate::fs_util::env_truthy;

pub use crate::daemon::protocol::ClientRequest;
pub use crate::daemon::protocol::CommandResponse;
pub use crate::daemon::protocol::DaemonMeta;
pub use crate::daemon::protocol::PreparedRun;
pub use crate::daemon::protocol::ServerFrame;

/// Outcome of waiting for workspace edits through the resident daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonWaitResult {
    Changed,
    Cancelled,
}

/// Returns true when this CLI invocation should execute through the resident workspace daemon.
pub fn is_daemon_eligible(args: &CliArgs) -> bool {
    if !cfg!(unix) || args.no_daemon {
        return false;
    }
    if env_truthy("WELD_NO_DAEMON")
        || env_truthy("WELD_VERIFY_CAS")
        || env_non_empty("GIT_DIR")
        || env_non_empty("GIT_WORK_TREE")
    {
        return false;
    }
    matches!(
        args.command,
        Command::Build { .. }
            | Command::Test { .. }
            | Command::Run { .. }
            | Command::Uquery { .. }
            | Command::Cquery { .. }
            | Command::Aquery { .. }
            | Command::Clean { stale: Some(_) }
    )
}

/// Dispatches `weld daemon <start|stop|status|serve>`.
pub fn handle_daemon_command(command: &DaemonCommand, repo_root: &Path, json: bool) -> Result<u8> {
    #[cfg(unix)]
    {
        client::handle_daemon_command(command, repo_root, json)
    }
    #[cfg(not(unix))]
    {
        let _ = (command, repo_root, json);
        bail!("weld daemon is only supported on Unix platforms")
    }
}

/// Runs a CLI command against the repo's resident daemon, auto-starting or restarting it as needed.
pub fn run_command_via_daemon(
    repo_root: &Path,
    raw_args: &[String],
    cwd: &Path,
    stream_events: bool,
    progress: &ProgressReporter,
) -> Result<CommandResponse> {
    #[cfg(unix)]
    {
        client::run_command_via_daemon(repo_root, raw_args, cwd, stream_events, progress)
    }
    #[cfg(not(unix))]
    {
        let _ = (repo_root, raw_args, cwd, stream_events, progress);
        bail!("weld daemon is only supported on Unix platforms")
    }
}

/// Stops any running daemon registered for `repo_root` and waits briefly for shutdown.
pub fn stop_if_running(repo_root: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        client::stop_if_running(repo_root)
    }
    #[cfg(not(unix))]
    {
        let _ = repo_root;
        Ok(())
    }
}

/// Flushes a live daemon's warm graph overlay and CAS stamps to SQLite, returning true if flushed.
pub fn flush_if_running(repo_root: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        client::flush_if_running(repo_root)
    }
    #[cfg(not(unix))]
    {
        let _ = repo_root;
        Ok(false)
    }
}

/// Waits for debounced OS-watcher file edits via the repo's resident daemon.
pub fn wait_for_changes_via_daemon(
    repo_root: &Path,
    debounce_ms: u64,
    cancel: &AtomicBool,
) -> Result<DaemonWaitResult> {
    #[cfg(unix)]
    {
        client::wait_for_changes_via_daemon(repo_root, debounce_ms, cancel)
    }
    #[cfg(not(unix))]
    {
        let _ = (repo_root, debounce_ms, cancel);
        bail!("--watch is only supported on Unix platforms")
    }
}

fn env_non_empty(name: &str) -> bool {
    env::var_os(name).is_some_and(|val| !val.is_empty())
}
