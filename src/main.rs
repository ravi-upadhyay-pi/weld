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
use std::process::ExitCode;

use anyhow::Result;
use anyhow::ensure;
use clap::Parser;

use crate::changes::find_repo_root;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::StateCommand;
use crate::cli::render::print_human_output;
use crate::cli::render::write_stats_json;
use crate::store::snapshot::restore_snapshot;
use crate::store::snapshot::save_snapshot;

fn main() -> ExitCode {
    let parsed = CliArgs::parse();
    match run(&parsed) {
        Ok(code) => code,
        Err(err) => {
            if parsed.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "error": format!("{err:#}")})
                );
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(parsed: &CliArgs) -> Result<ExitCode> {
    let cwd = env::current_dir()?;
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
            println!(
                "{}",
                serde_json::json!({"command": "state", "ok": true, "path": path})
            );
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
