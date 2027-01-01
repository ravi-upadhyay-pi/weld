use std::env;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
#[cfg(not(unix))]
use anyhow::bail;
use anyhow::ensure;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::ProgressReporter;
use crate::cli::ui::UiContext;
use crate::fs_util::env_truthy;
use crate::model::CommandOutput;
use crate::model::WatcherMode;
use crate::model::resolve_watcher_mode;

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
    #[cfg(not(unix))]
    {
        let _ = (parsed, repo_root, cwd, ui_ctx, stream_events, progress);
        bail!("--watch is only supported on Unix platforms");
    }
    #[cfg(unix)]
    {
        validate_watch_args(parsed)?;
        unix::run(parsed, repo_root, cwd, ui_ctx, stream_events, progress)
    }
}

#[cfg(unix)]
fn validate_watch_args(parsed: &CliArgs) -> Result<()> {
    ensure!(!parsed.no_daemon, "--watch cannot be used with --no-daemon");
    ensure!(
        !env_truthy("WELD_NO_DAEMON"),
        "--watch cannot be used when WELD_NO_DAEMON is set"
    );
    let watcher_env = env::var("WELD_WATCHER").ok();
    let effective = resolve_watcher_mode(
        parsed.watcher.map(WatcherMode::from),
        watcher_env.as_deref(),
        None,
    )?;
    ensure!(
        effective != WatcherMode::Vcs,
        "--watch cannot be used with --watcher=vcs or WELD_WATCHER=vcs"
    );
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::io::ErrorKind;
    use std::io::Write;
    use std::mem;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Child;
    use std::process::Command as ProcessCommand;
    use std::process::ExitCode;
    use std::process::Stdio;
    use std::ptr;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use anyhow::Result;
    use anyhow::bail;
    use libc::SIGINT;
    use libc::SIGKILL;
    use libc::SIGTERM;
    use libc::c_int;
    use libc::sigaction;
    use libc::sigemptyset;
    use serde_json::Value;
    use serde_json::json;

    use super::is_noop_watch_rebuild;
    use crate::ProgressFinishGuard;
    use crate::cli::CliArgs;
    use crate::cli::Command;
    use crate::cli::progress::ProgressReporter;
    use crate::cli::render::write_stats_json;
    use crate::cli::ui::UiContext;
    use crate::daemon;
    use crate::daemon::CommandResponse;
    use crate::daemon::DaemonWaitResult;
    use crate::daemon::PreparedRun;
    use crate::emit_command_error;
    use crate::finalize_command_output;
    use crate::model::CommandOutput;

    const WATCH_DEBOUNCE_MS: u64 = 50;
    const WATCH_EXIT_INTERRUPTED: u8 = 130;
    const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);
    const NOTIFY_EOF_GRACE: Duration = Duration::from_millis(500);
    const STOP_TERM_GRACE: Duration = Duration::from_secs(2);

    static WATCH_STOP: AtomicBool = AtomicBool::new(false);

    struct WatchContext<'a> {
        parsed: &'a CliArgs,
        repo_root: &'a Path,
        cwd: &'a Path,
        daemon_args: &'a [String],
        ui_ctx: UiContext,
        stream_events: bool,
        progress: &'a ProgressReporter,
    }

    struct ManagedProcess {
        child: Child,
        notify: bool,
    }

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

    pub(super) fn run(
        parsed: &CliArgs,
        repo_root: &Path,
        cwd: &Path,
        ui_ctx: UiContext,
        stream_events: bool,
        progress: &ProgressReporter,
    ) -> Result<ExitCode> {
        install_watch_signal_handlers();
        let raw_args: Vec<String> = env::args().collect();
        let daemon_args = strip_watch_flags(&raw_args);
        let ctx = WatchContext {
            parsed,
            repo_root,
            cwd,
            daemon_args: &daemon_args,
            ui_ctx,
            stream_events,
            progress,
        };
        match &parsed.command {
            Command::Build { show_outputs, .. } => run_build_or_test_watch(&ctx, *show_outputs),
            Command::Test { .. } => run_build_or_test_watch(&ctx, false),
            Command::Run { watch_notify, .. } => run_target_watch(&ctx, *watch_notify),
            _ => bail!("--watch is only supported for build, test, and run"),
        }
    }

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

    extern "C" fn handle_watch_signal(_sig: c_int) {
        WATCH_STOP.store(true, Ordering::Release);
    }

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

    fn run_watch_loop(
        ctx: &WatchContext<'_>,
        mut on_response: impl FnMut(CommandResponse) -> Result<()>,
    ) -> Result<ExitCode> {
        loop {
            if WATCH_STOP.load(Ordering::Acquire) {
                return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
            }
            ctx.progress.reset();
            let guard = ProgressFinishGuard::start(ctx.progress);
            let resp = daemon::run_command_via_daemon(
                ctx.repo_root,
                ctx.daemon_args,
                ctx.cwd,
                ctx.stream_events,
                ctx.progress,
            )?;
            drop(guard);
            if WATCH_STOP.load(Ordering::Acquire) {
                return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
            }
            on_response(resp)?;
            if daemon::wait_for_changes_via_daemon(ctx.repo_root, WATCH_DEBOUNCE_MS, &WATCH_STOP)?
                == DaemonWaitResult::Cancelled
            {
                return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
            }
        }
    }

    fn run_build_or_test_watch(ctx: &WatchContext<'_>, show_outputs: bool) -> Result<ExitCode> {
        let mut prev_ok = None;
        run_watch_loop(ctx, |resp| {
            match resp.decode_output()? {
                Some(output) => {
                    if ctx.parsed.json || !is_noop_watch_rebuild(prev_ok, &output) {
                        finalize_command_output(
                            ctx.parsed,
                            &output,
                            ctx.ui_ctx,
                            show_outputs,
                            ctx.progress,
                            ctx.repo_root,
                        )?;
                    }
                    prev_ok = Some(output.ok);
                }
                None => {
                    if let Some(err) = resp.error {
                        emit_command_error(ctx.ui_ctx, ctx.progress, &err);
                    }
                    prev_ok = Some(false);
                }
            }
            Ok(())
        })
    }

    fn run_target_watch(ctx: &WatchContext<'_>, cli_watch_notify: bool) -> Result<ExitCode> {
        let mut active: Option<ManagedProcess> = None;
        let mut prev_ok = None;
        run_watch_loop(ctx, |resp| {
            let decoded = resp.decode_output()?;
            match (resp.run_exec, decoded) {
                (Some(prepared), Some(output)) => {
                    let notify_mode = prepared.watch_notify || cli_watch_notify;
                    let unchanged = is_noop_watch_rebuild(prev_ok, &output)
                        && active
                            .as_ref()
                            .is_some_and(|proc_state| proc_state.notify == notify_mode);
                    if !unchanged {
                        if let Some(stats_path) = &ctx.parsed.stats_json {
                            write_stats_json(stats_path, &output)?;
                        }
                        if notify_mode {
                            handle_notify_rebuild(&mut active, &prepared, &output, ctx.cwd)?;
                        } else {
                            drop(active.take());
                            active = Some(ManagedProcess {
                                child: spawn_target_process(&prepared, ctx.cwd, false)?,
                                notify: false,
                            });
                        }
                    }
                    prev_ok = Some(true);
                }
                (_, maybe_output) => {
                    let err_text = match &maybe_output {
                        Some(output) => {
                            finalize_command_output(
                                ctx.parsed,
                                output,
                                ctx.ui_ctx,
                                false,
                                ctx.progress,
                                ctx.repo_root,
                            )?;
                            output
                                .error
                                .clone()
                                .unwrap_or_else(|| "build failed".to_string())
                        }
                        None => {
                            let text = resp.error.unwrap_or_else(|| "build failed".to_string());
                            emit_command_error(ctx.ui_ctx, ctx.progress, &text);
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
            Ok(())
        })
    }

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
            child: spawn_target_process(prepared, cwd, true)?,
            notify: true,
        });
        Ok(())
    }

    fn spawn_target_process(prepared: &PreparedRun, cwd: &Path, notify: bool) -> Result<Child> {
        let mut command = ProcessCommand::new(&prepared.program);
        command
            .args(&prepared.fixed_args)
            .args(&prepared.run_args)
            .current_dir(cwd)
            .process_group(0);
        if notify {
            command.env("WELD_WATCH", "1").stdin(Stdio::piped());
        }
        command.spawn().map_err(Into::into)
    }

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
}
