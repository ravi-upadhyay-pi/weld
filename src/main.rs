mod cas;
mod changes;
mod cli;
mod engine;
mod executor;
mod label;
mod model;
mod snapshot;
mod starlark_eval;
mod store;

use std::env;
use std::fs;
use std::process::ExitCode;

use clap::Parser;
use model::CommandOutput;
use model::TestOutcome;

fn main() -> ExitCode {
    let parsed = cli::CliArgs::parse();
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

fn run(parsed: &cli::CliArgs) -> anyhow::Result<ExitCode> {
    let cwd = env::current_dir()?;
    if let cli::Command::State(command) = &parsed.command {
        anyhow::ensure!(
            parsed.stats_json.is_none(),
            "--stats-json requires build, test or run"
        );
        let repo = changes::find_repo_root(parsed.repo_override.as_deref(), &cwd)?;
        let path = snapshot::transfer(&repo, command)?;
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
        print_human_output(&output);
    }
    Ok(if output.ok {
        ExitCode::SUCCESS
    } else if let Some(code) = output.run_exit_code {
        ExitCode::from(code.clamp(1, 255) as u8)
    } else {
        ExitCode::FAILURE
    })
}

fn write_stats_json(path: &std::path::Path, output: &CommandOutput) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&output.stats)?)?;
    Ok(())
}

fn print_human_output(output: &CommandOutput) {
    if let Some(err) = &output.error {
        eprintln!("error: {err}");
    }
    for report in &output.test_reports {
        let status = if report.passed { "PASS" } else { "FAIL" };
        println!("{status} {}", report.label);
        for case in &report.cases {
            let tag = if case.cached { "CACHED" } else { "RUN" };
            let outcome = match case.outcome {
                TestOutcome::Pass => "PASS",
                TestOutcome::Fail => "FAIL",
            };
            println!("  [{outcome}/{tag}] {}", case.id);
            if !case.diagnostics.is_empty() {
                println!("    {}", case.diagnostics);
            }
            if matches!(case.outcome, TestOutcome::Fail) {
                for log in [&case.stdout, &case.stderr] {
                    if !log.is_empty() {
                        eprintln!("{}", log.trim_end());
                    }
                }
            }
        }
    }
    if output.command == "build" && output.ok {
        for path in &output.materialized {
            println!("{path}");
        }
        println!(
            "Built {} target(s) (actions executed: {}, targets skipped clean: {}, early cutoff: {})",
            output.targets.len(),
            output.stats.actions_executed,
            output.stats.targets_skipped_clean,
            output.stats.targets_early_cutoff,
        );
    }
}
