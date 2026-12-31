mod cas;
mod changes;
mod cli;
mod engine;
mod executor;
mod label;
mod model;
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
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: failed to determine working directory: {err}");
            return ExitCode::from(1);
        }
    };
    let output = match engine::execute(&parsed, &cwd) {
        Ok(out) => out,
        Err(err) => {
            eprintln!("error: {err:#}");
            return ExitCode::from(1);
        }
    };
    if let Some(stats_path) = &parsed.stats_json
        && let Err(err) = write_stats_json(stats_path, &output)
    {
        eprintln!("error: failed to write stats JSON: {err:#}");
        return ExitCode::from(1);
    }
    if parsed.json {
        match serde_json::to_string_pretty(&output) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => {
                eprintln!("error: failed to encode JSON output: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        print_human_output(&output);
    }
    if output.ok {
        ExitCode::SUCCESS
    } else if let Some(code) = output.run_exit_code {
        ExitCode::from(code.clamp(1, 255) as u8)
    } else {
        ExitCode::from(1)
    }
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
