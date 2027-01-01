pub mod cache;
pub mod changes;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod engine;
pub mod exec;
pub mod fs_util;
pub mod install;
pub mod model;
pub mod repo;
pub mod starlark;
pub mod store;
mod watch;

use std::env;
use std::fs;
use std::fs::File;
use std::io;
use std::io::IsTerminal;
use std::io::stderr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use serde_json::json;

use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::RepoCommand;
use crate::cli::StateCommand;
use crate::cli::WorkspaceCommand;
use crate::cli::progress::ProgressReporter;
use crate::cli::progress::TickGuard;
use crate::cli::progress::UiRenderer;
use crate::cli::render::print_command_output;
use crate::cli::render::print_repo_inspect;
use crate::cli::render::print_workspace_status;
use crate::cli::render::write_stats_json;
use crate::cli::ui::ResolvedUi;
use crate::cli::ui::UiContext;
use crate::cli::ui::detect_terminal_width;
use crate::cli::ui::resolve_ui_context;
use crate::daemon::PreparedRun;
use crate::fs_util::atomic_write_from;
use crate::fs_util::canonicalize_clean;
use crate::install::install_root_dir;
use crate::install::is_dir_on_path;
use crate::install::list_installs;
use crate::install::uninstall_tool;
use crate::model::BuiltOutput;
use crate::model::CommandOutput;
use crate::model::InstallReport;
use crate::model::Stats;
use crate::model::UiMode;
use crate::repo::find_repo_root;
use crate::repo::find_workspace_manifest;
use crate::repo::inspect_repo;
use crate::repo::inspect_workspace;
use crate::repo::load_effective_ui_mode;
use crate::repo::user_config_path;
use crate::store::snapshot::restore_snapshot;
use crate::store::snapshot::save_snapshot;

fn main() -> ExitCode {
    let parsed = CliArgs::parse();
    match run(&parsed) {
        Ok(code) => code,
        Err(err) => {
            if parsed.json {
                println!("{}", json!({"ok": false, "error": format!("{err:#}")}));
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(parsed: &CliArgs) -> Result<ExitCode> {
    ensure!(
        parsed.stats_json.is_none() || supports_stats_json(&parsed.command),
        "--stats-json requires build, test, run, install, uquery, cquery, or aquery"
    );
    let cwd = env::current_dir()?;
    if let Some(code) = try_run_early_command(parsed, &cwd)? {
        return Ok(code);
    }
    let repo_root = find_repo_root(parsed.repo_override.as_deref(), &cwd)?;
    let (ui_ctx, progress, stream_events) = init_ui_and_progress(parsed, Some(&repo_root))?;
    if watch::is_watch_command(&parsed.command) {
        return watch::run_watch_mode(parsed, &repo_root, &cwd, ui_ctx, stream_events, &progress);
    }
    if matches!(parsed.command, Command::Clean { stale: None }) {
        daemon::stop_if_running(&repo_root)?;
    }
    let show_outputs = matches!(
        parsed.command,
        Command::Build {
            show_outputs: true,
            ..
        }
    );
    if daemon::is_daemon_eligible(parsed)
        && let Ok(raw_args) = collect_utf8_args()
    {
        return run_via_daemon(
            parsed,
            &repo_root,
            &cwd,
            ui_ctx,
            stream_events,
            show_outputs,
            &progress,
            &raw_args,
        );
    }
    run_direct(parsed, &repo_root, &cwd, ui_ctx, show_outputs, &progress)
}

fn supports_stats_json(command: &Command) -> bool {
    matches!(
        command,
        Command::Build { .. }
            | Command::Test { .. }
            | Command::Run { .. }
            | Command::Install { list: false, .. }
            | Command::Uquery { .. }
            | Command::Cquery { .. }
            | Command::Aquery { .. }
    )
}

fn try_run_early_command(parsed: &CliArgs, cwd: &Path) -> Result<Option<ExitCode>> {
    match &parsed.command {
        Command::Install { list: true, .. } => {
            let (ui_ctx, progress, _) = init_ui_and_progress(parsed, None)?;
            let installs = list_installs(&install_root_dir()?)?;
            let output = simple_install_output(
                "install",
                InstallReport {
                    installs,
                    upgraded: None,
                    removed: None,
                },
            );
            finalize_command_output(parsed, &output, ui_ctx, false, &progress, None)?;
            Ok(Some(ExitCode::SUCCESS))
        }
        Command::Install { git: Some(_), .. } => {
            let (ui_ctx, progress, _) = init_ui_and_progress(parsed, None)?;
            let guard = ProgressFinishGuard::start(&progress);
            let output = engine::install_from_git(parsed, &progress)?;
            drop(guard);
            finalize_command_output(parsed, &output, ui_ctx, false, &progress, None)?;
            Ok(Some(if output.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }))
        }
        Command::Uninstall { name } => {
            let (ui_ctx, progress, _) = init_ui_and_progress(parsed, None)?;
            uninstall_tool(&install_root_dir()?, name)?;
            let output = simple_install_output(
                "uninstall",
                InstallReport {
                    installs: Vec::new(),
                    upgraded: None,
                    removed: Some(name.clone()),
                },
            );
            finalize_command_output(parsed, &output, ui_ctx, false, &progress, None)?;
            Ok(Some(ExitCode::SUCCESS))
        }
        Command::Repo(RepoCommand::Inspect { dir }) => {
            let target_dir =
                resolve_inspect_dir(dir.as_deref(), parsed.repo_override.as_deref(), cwd)?;
            let report = inspect_repo(&target_dir)?;
            if parsed.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_repo_inspect(&report);
            }
            Ok(Some(ExitCode::SUCCESS))
        }
        Command::Workspace(WorkspaceCommand::Status { dir }) => {
            let target_dir =
                resolve_workspace_dir(dir.as_deref(), parsed.repo_override.as_deref(), cwd)?;
            let report = inspect_workspace(&target_dir)?;
            if parsed.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_workspace_status(&report);
            }
            Ok(Some(ExitCode::SUCCESS))
        }
        Command::State(command) => {
            let repo = find_repo_root(parsed.repo_override.as_deref(), cwd)?;
            run_state_command(command, &repo, parsed.json)?;
            Ok(Some(ExitCode::SUCCESS))
        }
        Command::Daemon(command) => {
            let repo = find_repo_root(parsed.repo_override.as_deref(), cwd)?;
            let code = daemon::handle_daemon_command(command, &repo, parsed.json)?;
            Ok(Some(ExitCode::from(code)))
        }
        _ => Ok(None),
    }
}

fn run_state_command(command: &StateCommand, repo: &Path, json_out: bool) -> Result<()> {
    let state_dir = repo.join("weld-out");
    match command {
        StateCommand::Save { file } => {
            daemon::flush_if_running(repo)?;
            let path = save_snapshot(&state_dir, file)?;
            print_state_path(&path, json_out);
        }
        StateCommand::Restore { file } => {
            daemon::stop_if_running(repo)?;
            let path = restore_snapshot(&state_dir, file)?;
            print_state_path(&path, json_out);
        }
        StateCommand::Flush => {
            let flushed = daemon::flush_if_running(repo)?;
            if json_out {
                println!(
                    "{}",
                    json!({"command": "state", "action": "flush", "ok": true, "flushed": flushed})
                );
            } else if flushed {
                println!("flushed");
            } else {
                println!("clean");
            }
        }
    }
    Ok(())
}

fn print_state_path(path: &Path, json_out: bool) {
    if json_out {
        println!("{}", json!({"command": "state", "ok": true, "path": path}));
    } else {
        println!("{}", path.display());
    }
}

fn simple_install_output(command: &str, report: InstallReport) -> CommandOutput {
    CommandOutput {
        command: command.to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        install_report: Some(report),
        run_exit_code: None,
        stats: Stats::default(),
    }
}

fn init_ui_and_progress(
    parsed: &CliArgs,
    repo_root: Option<&Path>,
) -> Result<(UiContext, ProgressReporter, bool)> {
    let config_ui = if parsed.json || parsed.ui.is_some() {
        None
    } else {
        load_effective_ui_mode(repo_root, user_config_path().as_deref())?
    };
    let ui_ctx = resolve_ui_context(
        parsed.ui.map(UiMode::from),
        config_ui,
        parsed.json,
        |name| env::var(name).ok(),
        stderr().is_terminal(),
        detect_terminal_width(),
    )?;
    let progress = ProgressReporter::with_renderer(Arc::new(UiRenderer::new(ui_ctx)));
    let stream_events = matches!(ui_ctx.mode, ResolvedUi::Interactive | ResolvedUi::Ci);
    Ok((ui_ctx, progress, stream_events))
}

fn run_via_daemon(
    parsed: &CliArgs,
    repo_root: &Path,
    cwd: &Path,
    ui_ctx: UiContext,
    stream_events: bool,
    show_outputs: bool,
    progress: &ProgressReporter,
    raw_args: &[String],
) -> Result<ExitCode> {
    let guard = ProgressFinishGuard::start(progress);
    let resp = daemon::run_command_via_daemon(repo_root, raw_args, cwd, stream_events, progress)?;
    drop(guard);
    let decoded_output = resp.decode_output()?;
    if let Some(run_exec) = resp.run_exec {
        return exec_prepared_run(parsed, cwd, decoded_output, run_exec);
    }
    if let Some(output) = decoded_output {
        finalize_command_output(
            parsed,
            &output,
            ui_ctx,
            show_outputs,
            progress,
            Some(repo_root),
        )?;
    } else if let Some(err) = resp.error {
        emit_command_error(ui_ctx, progress, &err);
    }
    Ok(if resp.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(resp.exit_code.max(1))
    })
}

fn run_direct(
    parsed: &CliArgs,
    repo_root: &Path,
    cwd: &Path,
    ui_ctx: UiContext,
    show_outputs: bool,
    progress: &ProgressReporter,
) -> Result<ExitCode> {
    let guard = ProgressFinishGuard::start(progress);
    let (output, run_exec) = if matches!(parsed.command, Command::Run { .. }) {
        engine::prepare_run_with_progress_in_root(repo_root, parsed, cwd, progress)?
    } else {
        (
            engine::execute_with_progress_in_root(repo_root, parsed, cwd, progress)?,
            None,
        )
    };
    drop(guard);
    if let Some(run_exec) = run_exec {
        return exec_prepared_run(parsed, cwd, Some(output), run_exec);
    }
    finalize_command_output(
        parsed,
        &output,
        ui_ctx,
        show_outputs,
        progress,
        Some(repo_root),
    )?;
    Ok(if output.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn collect_utf8_args() -> Result<Vec<String>> {
    env::args_os()
        .map(|arg| {
            arg.into_string()
                .map_err(|raw| anyhow!("argument is not valid UTF-8: {}", raw.to_string_lossy()))
        })
        .collect()
}

pub(crate) fn finalize_command_output(
    parsed: &CliArgs,
    output: &CommandOutput,
    ui_ctx: UiContext,
    show_outputs: bool,
    progress: &ProgressReporter,
    repo_root: Option<&Path>,
) -> Result<()> {
    if let Some(stats_path) = &parsed.stats_json {
        write_stats_json(stats_path, output)?;
    }
    if output.ok
        && let Command::Build {
            out: Some(dest), ..
        } = &parsed.command
    {
        copy_single_output(output, dest)?;
    }
    print_command_output(
        output,
        ui_ctx,
        show_outputs,
        progress.error_reported(),
        repo_root,
    );
    maybe_print_path_hint(output, ui_ctx);
    Ok(())
}

fn maybe_print_path_hint(output: &CommandOutput, ui_ctx: UiContext) {
    if !output.ok
        || output.command != "install"
        || matches!(ui_ctx.mode, ResolvedUi::Json | ResolvedUi::Quiet)
    {
        return;
    }
    let Some(report) = &output.install_report else {
        return;
    };
    if report.upgraded.is_none() {
        return;
    }
    let Some(tool) = report.installs.first() else {
        return;
    };
    let Some(bin_dir) = tool.bin_path.parent() else {
        return;
    };
    if !is_dir_on_path(bin_dir) {
        eprintln!(
            "note: {} is not on PATH; add it to run '{}' directly",
            bin_dir.display(),
            tool.name
        );
    }
}

pub(crate) fn emit_command_error(ui_ctx: UiContext, progress: &ProgressReporter, err: &str) {
    if ui_ctx.mode == ResolvedUi::Json {
        println!("{}", json!({"ok": false, "error": err}));
    } else if !progress.error_reported() {
        eprintln!("error: {err}");
    }
}

pub(crate) struct ProgressFinishGuard<'a> {
    ticker: Option<TickGuard>,
    progress: &'a ProgressReporter,
}

impl<'a> ProgressFinishGuard<'a> {
    pub(crate) fn start(progress: &'a ProgressReporter) -> Self {
        Self {
            ticker: progress.start_ticker(),
            progress,
        }
    }
}

impl Drop for ProgressFinishGuard<'_> {
    fn drop(&mut self) {
        self.ticker.take();
        self.progress.finish();
    }
}

fn exec_prepared_run(
    parsed: &CliArgs,
    cwd: &Path,
    decoded_output: Option<CommandOutput>,
    run_exec: PreparedRun,
) -> Result<ExitCode> {
    if let Some(output) = &decoded_output
        && let Some(stats_path) = &parsed.stats_json
    {
        write_stats_json(stats_path, output)?;
    }
    let status = ProcessCommand::new(run_exec.program)
        .args(run_exec.fixed_args)
        .args(run_exec.run_args)
        .current_dir(cwd)
        .status()?;
    let code = status.code().unwrap_or(1);
    if parsed.json
        && let Some(mut output) = decoded_output
    {
        output.ok = code == 0;
        output.run_exit_code = Some(code);
        println!("{}", serde_json::to_string_pretty(&output)?);
    }
    Ok(if code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(code.clamp(1, 255) as u8)
    })
}

fn copy_single_output(output: &CommandOutput, dest: &Path) -> Result<()> {
    if fs::metadata(dest).is_ok_and(|meta| meta.is_dir())
        || fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_dir())
    {
        bail!("--out destination '{}' is a directory", dest.display());
    }
    let [single]: &[BuiltOutput] = output.materialized.as_slice() else {
        bail!(
            "--out requires exactly 1 materialized file output, got {}",
            output.materialized.len()
        );
    };
    let src_path = Path::new(&single.path);
    if single.is_dir || src_path.is_dir() {
        bail!(
            "--out requires a single file output, but '{}' is a directory",
            single.path
        );
    }
    atomic_write_from(dest, single.executable, |tmp| {
        let mut reader = File::open(src_path)?;
        io::copy(&mut reader, tmp)?;
        Ok(())
    })
}

fn resolve_inspect_dir(
    explicit_dir: Option<&Path>,
    repo_override: Option<&Path>,
    cwd: &Path,
) -> Result<PathBuf> {
    if let Some(dir) = explicit_dir {
        return canonicalize_clean(dir).map_err(Into::into);
    }
    find_repo_root(repo_override, cwd)
}

fn resolve_workspace_dir(
    explicit_dir: Option<&Path>,
    repo_override: Option<&Path>,
    cwd: &Path,
) -> Result<PathBuf> {
    if let Some(dir) = explicit_dir.or(repo_override) {
        return canonicalize_clean(dir).map_err(Into::into);
    }
    Ok(find_workspace_manifest(cwd)?.unwrap_or_else(|| cwd.to_path_buf()))
}
