use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::model::CommandOutput;
use crate::model::TestOutcome;

/// Writes `output.stats` as pretty JSON to `path`, creating parent directories as needed.
pub fn write_stats_json(path: &Path, output: &CommandOutput) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&output.stats)?)?;
    Ok(())
}

/// Prints concise, CI-friendly human output for a completed command.
pub fn print_human_output(output: &CommandOutput, show_outputs: bool) {
    if let Some(err) = &output.error {
        eprintln!("error: {err}");
    }
    if output.command == "uquery" {
        for label in &output.targets {
            println!("{label}");
        }
        return;
    }
    if output.command == "test" {
        print_test_reports(output);
        return;
    }
    if output.command == "build" && output.ok {
        if show_outputs {
            for built in &output.materialized {
                println!("{} {}", built.label, built.path);
            }
        }
        let hit_pct = cache_hit_percent(output);
        println!(
            "Built {} target(s) in {} ms (actions: {}, cache hit: {}%, skipped clean: {}, early cutoff: {})",
            output.targets.len(),
            output.stats.duration_ms,
            output.stats.actions_executed,
            hit_pct,
            output.stats.targets_skipped_clean,
            output.stats.targets_early_cutoff,
        );
    }
    if output.command == "clean" && output.ok {
        println!("Cleaned weld-out/");
    }
    if output.command == "lock" && output.ok {
        println!("Wrote REPO.lock");
    }
}

fn print_test_reports(output: &CommandOutput) {
    let mut passed_cases = 0u64;
    let mut failed_cases = 0u64;
    let mut cached_cases = 0u64;
    for report in &output.test_reports {
        let status = if report.passed { "PASS" } else { "FAIL" };
        println!("{status} {}", report.label);
        for case in &report.cases {
            if case.outcome == TestOutcome::Pass {
                passed_cases += 1;
            } else {
                failed_cases += 1;
            }
            if case.cached {
                cached_cases += 1;
            }
            let tag = if case.cached { "CACHED" } else { "RUN" };
            let outcome = match case.outcome {
                TestOutcome::Pass => "PASS",
                TestOutcome::Fail => "FAIL",
            };
            println!("  [{outcome}/{tag}] {}", case.id);
            if !case.diagnostics.is_empty() {
                println!("    {}", case.diagnostics);
            }
            if case.outcome == TestOutcome::Fail {
                for log in [&case.stdout, &case.stderr] {
                    if !log.is_empty() {
                        eprintln!("{}", log.trim_end());
                    }
                }
            }
        }
    }
    println!(
        "Tests: {passed_cases} passed, {failed_cases} failed, {cached_cases} cached ({} ms)",
        output.stats.duration_ms
    );
}

fn cache_hit_percent(output: &CommandOutput) -> u64 {
    let lookups = output.stats.action_cache_lookups;
    if lookups == 0 {
        return 0;
    }
    (output.stats.action_cache_hits * 100) / lookups
}
