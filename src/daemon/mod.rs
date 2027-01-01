#[cfg(unix)]
mod client;
#[cfg(unix)]
mod paths;
mod protocol;
#[cfg(unix)]
mod server;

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
use crate::fs_util::non_empty_env_os;

pub use crate::daemon::protocol::CommandResponse;
pub use crate::daemon::protocol::PreparedRun;

/// Outcome of waiting for workspace edits through the resident daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonWaitResult {
    Changed,
    Cancelled,
}

/// Returns true when this CLI invocation should execute through the resident workspace daemon.
pub fn is_daemon_eligible(args: &CliArgs) -> bool {
    daemon_ineligible_reason(args).is_none() && supports_daemon_command(&args.command)
}

/// Returns the human-readable reason daemon execution is disallowed for `args`, if any.
pub(crate) fn daemon_ineligible_reason(args: &CliArgs) -> Option<&'static str> {
    if !cfg!(unix) {
        return Some("on non-Unix platforms");
    }
    if args.no_daemon {
        return Some("with --no-daemon");
    }
    if env_truthy("WELD_NO_DAEMON") {
        return Some("when WELD_NO_DAEMON is set");
    }
    if env_truthy("WELD_VERIFY_CAS") {
        return Some("when WELD_VERIFY_CAS is set");
    }
    if non_empty_env_os("GIT_DIR").is_some() {
        return Some("when GIT_DIR is set");
    }
    if non_empty_env_os("GIT_WORK_TREE").is_some() {
        return Some("when GIT_WORK_TREE is set");
    }
    None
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

pub(super) fn supports_daemon_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Build { .. }
            | Command::Test { .. }
            | Command::Run { .. }
            | Command::Install {
                git: None,
                list: false,
                ..
            }
            | Command::Uquery { .. }
            | Command::Cquery { .. }
            | Command::Aquery { .. }
            | Command::Clean { stale: Some(_) }
    )
}
