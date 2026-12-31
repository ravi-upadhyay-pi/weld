pub mod cache;
pub mod changes;
pub mod cli;
pub mod config;
pub mod engine;
pub mod exec;
pub mod fs_util;
pub mod model;
pub mod repo;
pub mod starlark;
pub mod store;

use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use serde_json::json;

use crate::changes::find_repo_root;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::RepoCommand;
use crate::cli::StateCommand;
use crate::cli::WorkspaceCommand;
use crate::cli::render::print_human_output;
use crate::cli::render::print_repo_inspect;
use crate::cli::render::print_workspace_status;
use crate::cli::render::write_stats_json;
use crate::repo::inspect_repo;
use crate::repo::inspect_workspace;
use crate::repo::manifest::WORKSPACE_MANIFEST_FILE;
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
            "--stats-json requires build, test, run, or uquery"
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
            "--stats-json requires build, test, run, or uquery"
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
            "--stats-json requires build, test, run, or uquery"
        );
        let repo = find_repo_root(parsed.repo_override.as_deref(), &cwd)?;
        let state_dir = repo.join("weld-out");
        let path = match command {
            StateCommand::Save { file } => save_snapshot(&state_dir, file)?,
            StateCommand::Restore { file } => restore_snapshot(&state_dir, file)?,
        };
        if parsed.json {
            println!("{}", json!({"command": "state", "ok": true, "path": path}));
        } else {
            println!("{}", path.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let output = engine::execute(parsed, &cwd)?;
    if let Some(stats_path) = &parsed.stats_json {
        write_stats_json(stats_path, &output)?;
    }
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        let show_outputs = matches!(
            parsed.command,
            Command::Build {
                show_outputs: true,
                ..
            }
        );
        print_human_output(&output, show_outputs);
    }
    Ok(if output.ok {
        ExitCode::SUCCESS
    } else if let Some(code) = output.run_exit_code {
        ExitCode::from(code.clamp(1, 255) as u8)
    } else {
        ExitCode::FAILURE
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
    let mut cursor = cwd;
    loop {
        if cursor.join(WORKSPACE_MANIFEST_FILE).is_file() {
            return cursor.canonicalize().map_err(Into::into);
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
    Ok(cwd.to_path_buf())
}
