use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
#[cfg(not(unix))]
use anyhow::bail;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::ProgressReporter;
use crate::cli::ui::UiContext;

/// Returns true when `command` requests continuous daemon-backed watching.
pub fn is_watch_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Build { watch: true, .. }
            | Command::Test { watch: true, .. }
            | Command::Run { watch: true, .. }
    )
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
        unix::run(parsed, repo_root, cwd, ui_ctx, stream_events, progress)
    }
}

#[cfg(unix)]
mod unix {
    use std::env;
    use std::io::Error as IoError;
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
    use anyhow::ensure;
    use libc::ECHILD;
    use libc::P_PID;
    use libc::SIGINT;
    use libc::SIGKILL;
    use libc::SIGTERM;
    use libc::WEXITED;
    use libc::WNOHANG;
    use libc::WNOWAIT;
    use libc::c_int;
    use libc::id_t;
    use libc::kill;
    use libc::sigaction;
    use libc::sigemptyset;
    use libc::siginfo_t;
    use libc::waitid;
    use serde_json::Value;
    use serde_json::json;

    use crate::ProgressFinishGuard;
    use crate::cli::CliArgs;
    use crate::cli::Command;
    use crate::cli::progress::ProgressReporter;
    use crate::cli::render::write_stats_json;
    use crate::cli::ui::UiContext;
    use crate::collect_utf8_args;
    use crate::daemon;
    use crate::daemon::CommandResponse;
    use crate::daemon::DaemonWaitResult;
    use crate::daemon::PreparedRun;
    use crate::emit_command_error;
    use crate::finalize_command_output;
    use crate::model::CommandOutput;
    use crate::model::WatcherMode;
    use crate::model::resolve_watcher_mode;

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

    impl ManagedProcess {
        fn spawn(prepared: &PreparedRun, cwd: &Path, notify: bool) -> Result<Self> {
            let mut command = ProcessCommand::new(&prepared.program);
            command
                .args(&prepared.fixed_args)
                .args(&prepared.run_args)
                .current_dir(cwd)
                .process_group(0);
            if notify {
                command.env("WELD_WATCH", "1").stdin(Stdio::piped());
            }
            Ok(Self {
                child: command.spawn()?,
                notify,
            })
        }
    }

    impl Drop for ManagedProcess {
        fn drop(&mut self) {
            let pid = self.child.id();
            if self.notify {
                drop(self.child.stdin.take());
                if wait_leader_exit(pid, NOTIFY_EOF_GRACE) {
                    kill_and_reap(&mut self.child, pid);
                    return;
                }
            }
            if !leader_exited_no_reap(pid) {
                signal_process_group(pid, SIGTERM);
                let _ = wait_leader_exit(pid, STOP_TERM_GRACE);
            }
            kill_and_reap(&mut self.child, pid);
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
        validate_watch_args(parsed)?;
        install_watch_signal_handlers();
        let raw_args = collect_utf8_args()?;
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

    fn validate_watch_args(parsed: &CliArgs) -> Result<()> {
        if let Some(reason) = daemon::daemon_ineligible_reason(parsed) {
            bail!("--watch cannot be used {reason}");
        }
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

    fn is_noop_watch_rebuild(prev_ok: Option<bool>, output: &CommandOutput) -> bool {
        prev_ok == Some(true)
            && output.ok
            && output.stats.nodes_marked_suspect == 0
            && output.stats.actions_executed == 0
            && output.stats.map_items_executed == 0
            && output.stats.starlark_build_evals == 0
            && output.stats.starlark_bzl_evals == 0
            && output.stats.artifacts_materialized == 0
    }

    fn install_watch_signal_handlers() {
        WATCH_STOP.store(false, Ordering::Release);
        let mut action: sigaction = unsafe { mem::zeroed() };
        action.sa_sigaction = handle_watch_signal as *const () as usize;
        action.sa_flags = 0;
        unsafe {
            sigemptyset(&mut action.sa_mask);
            sigaction(SIGINT, &action, ptr::null_mut());
            sigaction(SIGTERM, &action, ptr::null_mut());
        }
    }

    extern "C" fn handle_watch_signal(_sig: c_int) {
        WATCH_STOP.store(true, Ordering::Release);
    }

    fn strip_watch_flags(raw_args: &[String]) -> Vec<String> {
        let mut stripped = Vec::with_capacity(raw_args.len());
        let mut after_separator = false;
        for arg in raw_args {
            if !after_separator && (arg == "--watch" || arg == "--watch-notify") {
                continue;
            }
            after_separator |= arg == "--";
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
            let run_result = daemon::run_command_via_daemon(
                ctx.repo_root,
                ctx.daemon_args,
                ctx.cwd,
                ctx.stream_events,
                ctx.progress,
            );
            drop(guard);
            let resp = match run_result {
                Ok(resp) => resp,
                Err(_) if WATCH_STOP.load(Ordering::Acquire) => {
                    return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
                }
                Err(err) => return Err(err),
            };
            if WATCH_STOP.load(Ordering::Acquire) {
                return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
            }
            on_response(resp)?;
            match daemon::wait_for_changes_via_daemon(ctx.repo_root, WATCH_DEBOUNCE_MS, &WATCH_STOP)
            {
                Ok(DaemonWaitResult::Cancelled) => {
                    return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
                }
                Ok(DaemonWaitResult::Changed) => {}
                Err(_) if WATCH_STOP.load(Ordering::Acquire) => {
                    return Ok(ExitCode::from(WATCH_EXIT_INTERRUPTED));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn run_build_or_test_watch(ctx: &WatchContext<'_>, show_outputs: bool) -> Result<ExitCode> {
        let mut prev_ok = None;
        run_watch_loop(ctx, |resp| {
            let decoded = resp.decode_output()?;
            if decoded
                .as_ref()
                .is_none_or(|output| ctx.parsed.json || !is_noop_watch_rebuild(prev_ok, output))
            {
                emit_watch_response(ctx, decoded.as_ref(), resp.error.as_deref(), show_outputs)?;
            }
            prev_ok = Some(decoded.as_ref().is_some_and(|output| output.ok));
            Ok(())
        })
    }

    fn run_target_watch(ctx: &WatchContext<'_>, cli_watch_notify: bool) -> Result<ExitCode> {
        let mut active: Option<ManagedProcess> = None;
        let mut prev_ok = None;
        run_watch_loop(ctx, |resp| {
            let decoded = resp.decode_output()?;
            let (Some(prepared), Some(output)) = (resp.run_exec, decoded.as_ref()) else {
                handle_target_failure(ctx, &mut active, decoded.as_ref(), resp.error.as_deref())?;
                prev_ok = Some(false);
                return Ok(());
            };
            let notify_mode = prepared.watch_notify || cli_watch_notify;
            let unchanged = is_noop_watch_rebuild(prev_ok, output)
                && active
                    .as_ref()
                    .is_some_and(|proc_state| proc_state.notify == notify_mode);
            if !unchanged {
                if let Some(stats_path) = &ctx.parsed.stats_json {
                    write_stats_json(stats_path, output)?;
                }
                if notify_mode {
                    handle_notify_rebuild(&mut active, &prepared, output, ctx.cwd)?;
                } else {
                    active = None;
                    active = Some(ManagedProcess::spawn(&prepared, ctx.cwd, false)?);
                }
            }
            prev_ok = Some(true);
            Ok(())
        })
    }

    fn handle_target_failure(
        ctx: &WatchContext<'_>,
        active: &mut Option<ManagedProcess>,
        output: Option<&CommandOutput>,
        resp_error: Option<&str>,
    ) -> Result<()> {
        let err_text = emit_watch_response(ctx, output, resp_error, false)?;
        if let Some(proc_state) = active.as_mut()
            && proc_state.notify
        {
            let event = json!({
                "event": "build_failed",
                "ok": false,
                "error": err_text,
            });
            if !write_notify_event(&mut proc_state.child, &event)? {
                *active = None;
            }
        }
        Ok(())
    }

    fn emit_watch_response(
        ctx: &WatchContext<'_>,
        output: Option<&CommandOutput>,
        resp_error: Option<&str>,
        show_outputs: bool,
    ) -> Result<String> {
        if let Some(output) = output {
            finalize_command_output(
                ctx.parsed,
                output,
                ctx.ui_ctx,
                show_outputs,
                ctx.progress,
                Some(ctx.repo_root),
            )?;
            return Ok(output
                .error
                .clone()
                .unwrap_or_else(|| "build failed".to_string()));
        }
        let text = resp_error.unwrap_or("build failed");
        if resp_error.is_some() {
            emit_command_error(ctx.ui_ctx, ctx.progress, text);
        }
        Ok(text.to_string())
    }

    fn handle_notify_rebuild(
        active: &mut Option<ManagedProcess>,
        prepared: &PreparedRun,
        output: &CommandOutput,
        cwd: &Path,
    ) -> Result<()> {
        if active.as_ref().is_some_and(|proc_state| !proc_state.notify) {
            *active = None;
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
            *active = None;
        }
        *active = Some(ManagedProcess::spawn(prepared, cwd, true)?);
        Ok(())
    }

    fn write_notify_event(child: &mut Child, event: &Value) -> Result<bool> {
        if leader_exited_no_reap(child.id()) {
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

    fn wait_leader_exit(pid: u32, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            if leader_exited_no_reap(pid) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
        }
    }

    fn leader_exited_no_reap(pid: u32) -> bool {
        // Poll without reaping so the zombie pins `pid`/`pgid` until stragglers are killed.
        loop {
            let mut info: siginfo_t = unsafe { mem::zeroed() };
            let rc = unsafe { waitid(P_PID, pid as id_t, &mut info, WEXITED | WNOWAIT | WNOHANG) };
            if rc == 0 {
                return info.si_signo != 0;
            }
            let err = IoError::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return err.raw_os_error() == Some(ECHILD);
        }
    }

    fn signal_process_group(pid: u32, signal: c_int) {
        let pgid = pid as i32;
        if pgid > 1 {
            unsafe {
                kill(-pgid, signal);
            }
        }
    }

    fn kill_and_reap(child: &mut Child, pid: u32) {
        signal_process_group(pid, SIGKILL);
        let _ = child.wait();
    }
}
