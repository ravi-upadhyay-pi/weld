use std::env;
#[cfg(unix)]
use std::io::ErrorKind;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::mem;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Child;
#[cfg(unix)]
use std::process::Command as ProcessCommand;
use std::process::ExitCode;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::ptr;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
#[cfg(unix)]
use libc::SIGINT;
#[cfg(unix)]
use libc::SIGKILL;
#[cfg(unix)]
use libc::SIGTERM;
#[cfg(unix)]
use libc::c_int;
#[cfg(unix)]
use libc::sigaction;
#[cfg(unix)]
use libc::sigemptyset;
#[cfg(unix)]
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;

#[cfg(unix)]
use crate::ProgressFinishGuard;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::WatcherArg;
use crate::cli::progress::ProgressReporter;
#[cfg(unix)]
use crate::cli::render::print_command_output;
#[cfg(unix)]
use crate::cli::render::write_stats_json;
use crate::cli::ui::ResolvedUi;
use crate::cli::ui::UiContext;
#[cfg(unix)]
use crate::copy_single_output;
#[cfg(unix)]
use crate::daemon;
#[cfg(unix)]
use crate::daemon::DaemonWaitResult;
#[cfg(unix)]
use crate::daemon::PreparedRun;
use crate::fs_util::env_truthy;
use crate::model::CommandOutput;
use crate::model::WatcherMode;
use crate::model::resolve_watcher_mode;

#[cfg(unix)]
const WATCH_DEBOUNCE_MS: u64 = 50;
#[cfg(unix)]
const WATCH_EXIT_INTERRUPTED: u8 = 130;
#[cfg(unix)]
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(unix)]
const NOTIFY_EOF_GRACE: Duration = Duration::from_millis(500);
#[cfg(unix)]
const STOP_TERM_GRACE: Duration = Duration::from_secs(2);

#[cfg(unix)]
static WATCH_STOP: AtomicBool = AtomicBool::new(false);

/// Returns true when `command` requests continuous daemon-backed watching.
pub fn is_watch_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Build { watch: true, .. }
            | Command::Test { watch: true, .. }
            | Command::Run { watch: true, .. }
    )
}

/// Returns true when a succeeding rebuild observed zero suspect nodes, work, or materializations.
pub fn is_noop_watch_rebuild(prev_ok: Option<bool>, output: &CommandOutput) -> bool {
    prev_ok == Some(true)
        && output.ok
        && output.stats.nodes_marked_suspect == 0
        && output.stats.actions_executed == 0
        && output.stats.map_items_executed == 0
        && output.stats.starlark_build_evals == 0
        && output.stats.starlark_bzl_evals == 0
        && output.stats.artifacts_materialized == 0
}

/// Runs `build --watch`, `test --watch`, or `run --watch` until interrupted by `SIGINT`/`SIGTERM`.
pub fn run_watch_mode(
    parsed: &CliArgs,
    repo_root: &Path,
    cwd: &Path,
    ui_ctx: UiContext,
    stream_events: bool,
    progress: &ProgressReporter,
) -> Result<ExitCode> {
    validate_watch_args(parsed)?;
    #[cfg(not(unix))]
    {
        let _ = (repo_root, cwd, ui_ctx, stream_events, progress);
        bail!("--watch is only supported on Unix platforms");
    }
    #[cfg(unix)]
    {
        install_watch_signal_handlers();
        let raw_args: Vec<String> = env::args().collect();
        let daemon_args = strip_watch_flags(&raw_args);
        match &parsed.command {
            Command::Build { show_outputs, .. } => run_build_or_test_watch(
                parsed,
                repo_root,
                cwd,
                &daemon_args,
                ui_ctx,
                *show_outputs,
                stream_events,
                progress,
            ),
            Command::Test { .. } => run_build_or_test_watch(
                parsed,
                repo_root,
                cwd,
                &daemon_args,
                ui_ctx,
                false,
                stream_events,
                progress,
            ),
            Command::Run { watch_notify, .. } => run_target_watch(
                parsed,
                repo_root,
                cwd,
                &daemon_args,
                ui_ctx,
                stream_events,
                progress,
                *watch_notify,
            ),
            _ => bail!("--watch is only supported for build, test, and run"),
        }
    }
}

fn validate_watch_args(parsed: &CliArgs) -> Result<()> {
    ensure!(cfg!(unix), "--watch is only supported on Unix platforms");
    ensure!(!parsed.no_daemon, "--watch cannot be used with --no-daemon");
    ensure!(
        !env_truthy("WELD_NO_DAEMON"),
        "--watch cannot be used when WELD_NO_DAEMON is set"
    );
    ensure!(
        parsed.watcher != Some(WatcherArg::Vcs),
        "--watch cannot be used with --watcher=vcs"
    );
    let watcher_env = env::var("WELD_WATCHER").ok();
    let effective = resolve_watcher_mode(
        parsed.watcher.map(WatcherMode::from),
        watcher_env.as_deref(),
        None,
    )?;
    ensure!(
        effective != WatcherMode::Vcs,
        "--watch cannot be used when WELD_WATCHER=vcs"
    );
    Ok(())
}

#[cfg(unix)]
struct ManagedProcess {
    child: Child,
    notify: bool,
}

#[cfg(unix)]
impl Drop for ManagedProcess {
    fn drop(&mut self) {
        if self.notify {
            drop(self.child.stdin.take());
            if wait_child_exit(&mut self.child, NOTIFY_EOF_GRACE) {
                return;
            }
        }
        stop_process_group(&mut self.child, STOP_TERM_GRACE);
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_build_or_test_watch(
    parsed: &CliArgs,
    repo_root: &Path,
    cwd: &Path,
    daemon_args: &[String],
    ui_ctx: UiContext,
    show_outputs: bool,
    stream_events: bool,
    progress: &ProgressReporter,
) -> Result<ExitCode> {
    let mut prev_ok = None;
    loop {
        if WATCH_STOP.load(Ordering::Acquire) {
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
        progress.reset();
        let guard = ProgressFinishGuard::start(progress);
        let resp =
            daemon::run_command_via_daemon(repo_root, daemon_args, cwd, stream_events, progress)?;
        drop(guard);
        if WATCH_STOP.load(Ordering::Acquire) {
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
        match resp.decode_output()? {
            Some(output) => {
                let skip_print = !parsed.json && is_noop_watch_rebuild(prev_ok, &output);
                if !skip_print {
                    if let Some(stats_path) = &parsed.stats_json {
                        write_stats_json(stats_path, &output)?;
                    }
                    if output.ok
                        && let Command::Build {
                            out: Some(dest), ..
                        } = &parsed.command
                    {
                        copy_single_output(&output, dest)?;
                    }
                    print_command_output(
                        &output,
                        ui_ctx,
                        show_outputs,
                        progress.error_reported(),
                        Some(repo_root),
                    );
                }
                prev_ok = Some(output.ok);
            }
            None => {
                if let Some(err) = resp.error {
                    emit_watch_error(ui_ctx, progress, &err);
                }
                prev_ok = Some(false);
            }
        }
        if daemon::wait_for_changes_via_daemon(repo_root, WATCH_DEBOUNCE_MS, &WATCH_STOP)?
            == DaemonWaitResult::Cancelled
        {
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_target_watch(
    parsed: &CliArgs,
    repo_root: &Path,
    cwd: &Path,
    daemon_args: &[String],
    ui_ctx: UiContext,
    stream_events: bool,
    progress: &ProgressReporter,
    cli_watch_notify: bool,
) -> Result<ExitCode> {
    let mut active: Option<ManagedProcess> = None;
    let mut prev_ok = None;
    loop {
        if WATCH_STOP.load(Ordering::Acquire) {
            drop(active);
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
        progress.reset();
        let guard = ProgressFinishGuard::start(progress);
        let resp =
            daemon::run_command_via_daemon(repo_root, daemon_args, cwd, stream_events, progress)?;
        drop(guard);
        if WATCH_STOP.load(Ordering::Acquire) {
            drop(active);
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
        let decoded = resp.decode_output()?;
        match (resp.run_exec, decoded) {
            (Some(prepared), Some(output)) => {
                let notify_mode = prepared.watch_notify || cli_watch_notify;
                let unchanged = is_noop_watch_rebuild(prev_ok, &output)
                    && active
                        .as_ref()
                        .is_some_and(|proc_state| proc_state.notify == notify_mode);
                if !unchanged {
                    if let Some(stats_path) = &parsed.stats_json {
                        write_stats_json(stats_path, &output)?;
                    }
                    if notify_mode {
                        handle_notify_rebuild(&mut active, &prepared, &output, cwd)?;
                    } else {
                        drop(active.take());
                        active = Some(ManagedProcess {
                            child: spawn_restart_process(&prepared, cwd)?,
                            notify: false,
                        });
                    }
                }
                prev_ok = Some(true);
            }
            (_, maybe_output) => {
                let err_text = match &maybe_output {
                    Some(output) => {
                        print_command_output(
                            output,
                            ui_ctx,
                            false,
                            progress.error_reported(),
                            Some(repo_root),
                        );
                        output
                            .error
                            .clone()
                            .unwrap_or_else(|| "build failed".to_string())
                    }
                    None => {
                        let text = resp.error.unwrap_or_else(|| "build failed".to_string());
                        emit_watch_error(ui_ctx, progress, &text);
                        text
                    }
                };
                if let Some(proc_state) = active.as_mut()
                    && proc_state.notify
                {
                    let event = json!({
                        "event": "build_failed",
                        "ok": false,
                        "error": err_text,
                    });
                    if !write_notify_event(&mut proc_state.child, &event)? {
                        drop(active.take());
                    }
                }
                prev_ok = Some(false);
            }
        }
        if daemon::wait_for_changes_via_daemon(repo_root, WATCH_DEBOUNCE_MS, &WATCH_STOP)?
            == DaemonWaitResult::Cancelled
        {
            drop(active);
            return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
        }
    }
}

#[cfg(unix)]
fn handle_notify_rebuild(
    active: &mut Option<ManagedProcess>,
    prepared: &PreparedRun,
    output: &CommandOutput,
    cwd: &Path,
) -> Result<()> {
    if active.as_ref().is_some_and(|proc_state| !proc_state.notify) {
        drop(active.take());
    }
    if let Some(proc_state) = active.as_mut() {
        let outputs: Vec<&str> = output
            .materialized
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        let target = output.targets.first().map(String::as_str).unwrap_or("");
        let event = json!({
            "event": "rebuilt",
            "ok": true,
            "target": target,
            "outputs": outputs,
        });
        if write_notify_event(&mut proc_state.child, &event)? {
            return Ok(());
        }
        drop(active.take());
    }
    *active = Some(ManagedProcess {
        child: spawn_notify_process(prepared, cwd)?,
        notify: true,
    });
    Ok(())
}

#[cfg(unix)]
fn spawn_restart_process(prepared: &PreparedRun, cwd: &Path) -> Result<Child> {
    ProcessCommand::new(&prepared.program)
        .args(&prepared.fixed_args)
        .args(&prepared.run_args)
        .current_dir(cwd)
        .process_group(0)
        .spawn()
        .map_err(Into::into)
}

#[cfg(unix)]
fn spawn_notify_process(prepared: &PreparedRun, cwd: &Path) -> Result<Child> {
    ProcessCommand::new(&prepared.program)
        .args(&prepared.fixed_args)
        .args(&prepared.run_args)
        .current_dir(cwd)
        .env("WELD_WATCH", "1")
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(Into::into)
}

#[cfg(unix)]
fn write_notify_event(child: &mut Child, event: &Value) -> Result<bool> {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return Ok(false);
    }
    let Some(stdin) = child.stdin.as_mut() else {
        return Ok(false);
    };
    let mut payload = serde_json::to_vec(event)?;
    payload.push(b'\n');
    match stdin.write_all(&payload).and_then(|()| stdin.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
fn wait_child_exit(child: &mut Child, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
    }
}

#[cfg(unix)]
fn stop_process_group(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id() as i32;
    if pid > 1 {
        unsafe {
            libc::kill(-pid, SIGTERM);
        }
    }
    if wait_child_exit(child, grace) {
        return;
    }
    if pid > 1 {
        unsafe {
            libc::kill(-pid, SIGKILL);
        }
    }
    let _ = child.wait();
}

#[cfg(unix)]
fn emit_watch_error(ui_ctx: UiContext, progress: &ProgressReporter, err: &str) {
    if ui_ctx.mode == ResolvedUi::Json {
        println!("{}", json!({"ok": false, "error": err}));
    } else if !progress.error_reported() {
        eprintln!("error: {err}");
    }
}

#[cfg(unix)]
fn strip_watch_flags(raw_args: &[String]) -> Vec<String> {
    let mut stripped = Vec::with_capacity(raw_args.len());
    let mut after_separator = false;
    for arg in raw_args {
        if after_separator {
            stripped.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_separator = true;
            stripped.push(arg.clone());
            continue;
        }
        if arg == "--watch" || arg == "--watch-notify" {
            continue;
        }
        stripped.push(arg.clone());
    }
    stripped
}

#[cfg(unix)]
extern "C" fn handle_watch_signal(_sig: c_int) {
    WATCH_STOP.store(true, Ordering::Release);
}

#[cfg(unix)]
fn install_watch_signal_handlers() {
    WATCH_STOP.store(false, Ordering::Release);
    let mut action: sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handle_watch_signal as *const () as usize;
    action.sa_flags = 0;
    unsafe {
        sigemptyset(&mut action.sa_mask);
        libc::sigaction(SIGINT, &action, ptr::null_mut());
        libc::sigaction(SIGTERM, &action, ptr::null_mut());
    }
}
