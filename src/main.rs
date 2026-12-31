pub mod cache;
pub mod changes;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod engine;
pub mod exec;
pub mod fs_util;
pub mod model;
pub mod repo;
pub mod starlark;
pub mod store;

use std::env;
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
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use serde_json::json;

use crate::changes::find_repo_root;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::RepoCommand;
use crate::cli::StateCommand;
use crate::cli::WorkspaceCommand;
use crate::cli::progress::ProgressReporter;
use crate::cli::progress::UiRenderer;
use crate::cli::render::print_command_output;
use crate::cli::render::print_repo_inspect;
use crate::cli::render::print_workspace_status;
use crate::cli::render::write_stats_json;
use crate::cli::ui::ResolvedUi;
use crate::cli::ui::detect_terminal_width;
use crate::cli::ui::resolve_ui_context;
use crate::fs_util::atomic_write_from;
use crate::model::BuiltOutput;
use crate::model::CommandOutput;
use crate::repo::find_workspace_manifest;
use crate::repo::inspect_repo;
use crate::repo::inspect_workspace;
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
    let cwd = env::current_dir()?;
    if let Command::Repo(RepoCommand::Inspect { dir }) = &parsed.command {
        ensure!(
            parsed.stats_json.is_none(),
            "--stats-json requires build, test, run, uquery, cquery, or aquery"
        );
        let target_dir =
            resolve_inspect_dir(dir.as_deref(), parsed.repo_override.as_deref(), &cwd)?;
        let report = inspect_repo(&target_dir)?;
        if parsed.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_repo_inspect(&report);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Workspace(WorkspaceCommand::Status { dir }) = &parsed.command {
        ensure!(
            parsed.stats_json.is_none(),
            "--stats-json requires build, test, run, uquery, cquery, or aquery"
        );
        let target_dir =
            resolve_workspace_dir(dir.as_deref(), parsed.repo_override.as_deref(), &cwd)?;
        let report = inspect_workspace(&target_dir)?;
        if parsed.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_workspace_status(&report);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::State(command) = &parsed.command {
        ensure!(
            parsed.stats_json.is_none(),
            "--stats-json requires build, test, run, uquery, cquery, or aquery"
        );
        let repo = find_repo_root(parsed.repo_override.as_deref(), &cwd)?;
        let state_dir = repo.join("weld-out");
        match command {
            StateCommand::Save { file } => {
                daemon::flush_if_running(&repo)?;
                let path = save_snapshot(&state_dir, file)?;
                if parsed.json {
                    println!("{}", json!({"command": "state", "ok": true, "path": path}));
                } else {
                    println!("{}", path.display());
                }
            }
            StateCommand::Restore { file } => {
                daemon::stop_if_running(&repo)?;
                let path = restore_snapshot(&state_dir, file)?;
                if parsed.json {
                    println!("{}", json!({"command": "state", "ok": true, "path": path}));
                } else {
                    println!("{}", path.display());
                }
            }
            StateCommand::Flush => {
                let flushed = daemon::flush_if_running(&repo)?;
                if parsed.json {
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
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Daemon(command) = &parsed.command {
        ensure!(
            parsed.stats_json.is_none(),
            "--stats-json requires build, test, run, uquery, cquery, or aquery"
        );
        let repo = find_repo_root(parsed.repo_override.as_deref(), &cwd)?;
        let code = daemon::handle_daemon_command(command, &repo, parsed.json)?;
        return Ok(ExitCode::from(code));
    }
    let ui_ctx = resolve_ui_context(
        parsed.ui,
        parsed.json,
        |name| env::var(name).ok(),
        stderr().is_terminal(),
        detect_terminal_width(),
    )?;
    let renderer = Arc::new(UiRenderer::new(ui_ctx));
    let progress = ProgressReporter::with_renderer(renderer);
    let stream_events = matches!(ui_ctx.mode, ResolvedUi::Interactive | ResolvedUi::Ci);
    let repo_root = match &parsed.command {
        Command::Clean | Command::Lock => None,
        _ => Some(find_repo_root(parsed.repo_override.as_deref(), &cwd)?),
    };
    let show_outputs = matches!(
        parsed.command,
        Command::Build {
            show_outputs: true,
            ..
        }
    );
    if daemon::is_daemon_eligible(parsed) {
        let repo = repo_root
            .as_deref()
            .expect("eligible command has repo root");
        let raw_args: Vec<String> = env::args().collect();
        let ticker = progress.start_ticker();
        let resp = daemon::run_command_via_daemon(repo, &raw_args, &cwd, stream_events, &progress)?;
        drop(ticker);
        progress.finish();
        let decoded_output = resp.decode_output()?;
        if let Some((prog, fixed_args, user_args)) = resp.run_exec {
            if let Some(output) = &decoded_output
                && let Some(stats_path) = &parsed.stats_json
            {
                write_stats_json(stats_path, output)?;
            }
            let status = ProcessCommand::new(prog)
                .args(fixed_args)
                .args(user_args)
                .current_dir(&cwd)
                .status()?;
            let code = status.code().unwrap_or(1);
            if parsed.json
                && let Some(mut output) = decoded_output
            {
                output.ok = code == 0;
                output.run_exit_code = Some(code);
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
            return Ok(if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(code.clamp(1, 255) as u8)
            });
        }
        if let Some(output) = decoded_output {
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
                Some(repo),
            );
        } else if let Some(err) = resp.error {
            if ui_ctx.mode == ResolvedUi::Json {
                println!("{}", json!({"ok": false, "error": err}));
            } else if !progress.error_reported() {
                eprintln!("error: {err}");
            }
        }
        return Ok(if resp.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(resp.exit_code.max(1))
        });
    }
    let ticker = progress.start_ticker();
    let output = engine::execute_with_progress(parsed, &cwd, &progress)?;
    drop(ticker);
    progress.finish();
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
        repo_root.as_deref(),
    );
    Ok(if output.ok {
        ExitCode::SUCCESS
    } else if let Some(code) = output.run_exit_code {
        ExitCode::from(code.clamp(1, 255) as u8)
    } else {
        ExitCode::FAILURE
    })
}

fn copy_single_output(output: &CommandOutput, dest: &Path) -> Result<()> {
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
        return dir.canonicalize().map_err(Into::into);
    }
    find_repo_root(repo_override, cwd)
}

fn resolve_workspace_dir(
    explicit_dir: Option<&Path>,
    repo_override: Option<&Path>,
    cwd: &Path,
) -> Result<PathBuf> {
    if let Some(dir) = explicit_dir.or(repo_override) {
        return dir.canonicalize().map_err(Into::into);
    }
    Ok(find_workspace_manifest(cwd).unwrap_or_else(|| cwd.to_path_buf()))
}
