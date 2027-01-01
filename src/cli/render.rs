use std::borrow::Cow;
use std::io::Write;
use std::io::stderr;
use std::io::stdout;
use std::path::Path;

use anyhow::Result;

use crate::cli::ui::ResolvedUi;
use crate::cli::ui::UiContext;
use crate::cli::ui::dim;
use crate::cli::ui::format_duration;
use crate::cli::ui::green_bold;
use crate::cli::ui::red_bold;
use crate::cli::ui::strip_ansi;
use crate::fs_util::atomic_write_bytes;
use crate::model::ActionFailure;
use crate::model::CleanReport;
use crate::model::CommandOutput;
use crate::model::InstallKind;
use crate::model::LockReport;
use crate::model::TestOutcome;
use crate::repo::RepoInspectReport;
use crate::repo::WorkspaceStatusReport;

const AGENT_MAX_LINES: usize = 40;
const AGENT_HEAD_LINES: usize = 15;
const AGENT_TAIL_LINES: usize = 25;
const AGENT_MAX_BYTES: usize = 4096;
const INTERACTIVE_PASS_COLLAPSE_THRESHOLD: usize = 20;
const GHA_COMMAND_GROUP_THRESHOLD: usize = 200;
const LAST_FAILURE_LOG_REL: &str = "weld-out/logs/last-failure.log";

/// Writes `output.stats` as pretty JSON to `path`, creating parent directories as needed.
pub fn write_stats_json(path: &Path, output: &CommandOutput) -> Result<()> {
    atomic_write_bytes(path, &serde_json::to_vec_pretty(&output.stats)?, false)
}

/// Renders command output using strict stream discipline: pure data on stdout, UX/errors on stderr.
pub fn print_command_output(
    output: &CommandOutput,
    ctx: UiContext,
    show_outputs: bool,
    suppress_error: bool,
    repo_root: Option<&Path>,
) {
    let mut out = stdout().lock();
    let mut err = stderr().lock();
    write_command_output(
        output,
        ctx,
        show_outputs,
        suppress_error,
        repo_root,
        &mut out,
        &mut err,
    );
}

/// Writes command output to explicit `out` (data) and `err` (status/diagnostics) writers.
pub fn write_command_output(
    output: &CommandOutput,
    ctx: UiContext,
    show_outputs: bool,
    suppress_error: bool,
    repo_root: Option<&Path>,
    out: &mut impl Write,
    err: &mut impl Write,
) {
    if ctx.mode == ResolvedUi::Json {
        if serde_json::to_writer_pretty(&mut *out, output).is_ok() {
            let _ = writeln!(out);
        }
        return;
    }
    write_data_stdout(output, show_outputs, out);
    match ctx.mode {
        ResolvedUi::Interactive => write_interactive(output, ctx, suppress_error, err),
        ResolvedUi::Agent => write_agent(output, ctx, suppress_error, repo_root, err),
        ResolvedUi::Ci => write_ci(output, ctx, suppress_error, err),
        ResolvedUi::Quiet => {
            if !output.ok && !suppress_error {
                if output.command == "test"
                    && output.test_reports.iter().any(|report| !report.passed)
                {
                    write_failed_test_reports(output, ctx, err);
                } else {
                    write_failure_or_error(output, ctx, None, err);
                }
            }
        }
        ResolvedUi::Json => unreachable!(),
    }
}

/// Formats an `ActionFailure` according to `ctx.mode` (bounding Agent output and optionally logging raw output).
pub fn format_action_failure(
    failure: &ActionFailure,
    ctx: UiContext,
    repo_root: Option<&Path>,
) -> String {
    match ctx.mode {
        ResolvedUi::Agent => format_agent_action_failure(failure, repo_root),
        ResolvedUi::Ci => format_ci_action_failure(failure, ctx),
        ResolvedUi::Interactive | ResolvedUi::Quiet | ResolvedUi::Json => {
            format_full_action_failure(failure, ctx)
        }
    }
}

/// Prints a concise human-readable summary of a repository `WELD` manifest.
pub fn print_repo_inspect(report: &RepoInspectReport) {
    let mut out = stdout().lock();
    write_repo_inspect(report, &mut out);
}

/// Writes a concise human-readable summary of a repository `WELD` manifest to `out`.
pub fn write_repo_inspect(report: &RepoInspectReport, out: &mut impl Write) {
    let _ = writeln!(
        out,
        "Repo: {}",
        if report.name.is_empty() {
            "(unnamed)"
        } else {
            &report.name
        }
    );
    for dep in &report.deps {
        let target = dep.url.as_deref().or(dep.path.as_deref()).unwrap_or("");
        let pin = dep
            .rev
            .as_deref()
            .or(dep.branch.as_deref())
            .map(|value| format!(" @{value}"))
            .unwrap_or_default();
        let _ = writeln!(out, "  dep {} ({}): {target}{pin}", dep.name, dep.kind);
    }
    if !report.toolchains.is_empty() {
        let _ = writeln!(out, "  toolchains: {}", report.toolchains.join(", "));
    }
    if let Some(cache) = &report.remote_cache {
        let _ = writeln!(
            out,
            "  remote_cache: {} (upload={}, tls={})",
            cache.address, cache.upload, cache.tls
        );
    }
}

/// Prints a concise human-readable summary of workspace `WELD` status and conflicts.
pub fn print_workspace_status(report: &WorkspaceStatusReport) {
    let mut out = stdout().lock();
    write_workspace_status(report, &mut out);
}

/// Writes a concise human-readable summary of workspace `WELD` status and conflicts to `out`.
pub fn write_workspace_status(report: &WorkspaceStatusReport, out: &mut impl Write) {
    let _ = writeln!(out, "Workspace: {}", report.root);
    if !report.members.is_empty() {
        let _ = writeln!(out, "  members: {}", report.members.join(", "));
    }
    for repo in &report.repos {
        let state = if repo.exists { "ok" } else { "missing" };
        let _ = writeln!(out, "  repo {} [{}]: {}", repo.name, state, repo.path);
    }
    for conflict in &report.conflicts {
        let _ = writeln!(out, "  conflict {}", conflict.canonical_origin);
        for pin in &conflict.pins {
            let _ = writeln!(out, "    {} ({}): {}", pin.owner, pin.dep_name, pin.rev);
        }
    }
}

fn write_data_stdout(output: &CommandOutput, show_outputs: bool, out: &mut impl Write) {
    if matches!(output.command.as_str(), "uquery" | "cquery") {
        for label in &output.targets {
            let _ = writeln!(out, "{label}");
        }
        return;
    }
    if output.command == "aquery" {
        if !output.aquery_actions.is_empty() {
            for action in &output.aquery_actions {
                let _ = writeln!(
                    out,
                    "{} #{} {} {}",
                    action.owner, action.action_idx, action.category, action.identifier
                );
            }
        } else {
            for path in &output.targets {
                let _ = writeln!(out, "{path}");
            }
        }
        return;
    }
    if output.command == "build" && output.ok && show_outputs {
        for built in &output.materialized {
            let _ = writeln!(out, "{} {}", built.label, built.path);
        }
        return;
    }
    if output.command == "install"
        && output.ok
        && let Some(report) = &output.install_report
        && report.upgraded.is_none()
    {
        for tool in &report.installs {
            let kind = match tool.kind {
                InstallKind::File => "file",
                InstallKind::Bundle => "bundle",
            };
            let _ = writeln!(
                out,
                "{}\t{kind}\t{}\t{}",
                tool.name,
                tool.bin_path.display(),
                tool.target
            );
        }
    }
}

fn write_interactive(
    output: &CommandOutput,
    ctx: UiContext,
    suppress_error: bool,
    err: &mut impl Write,
) {
    let duration = format_duration(output.stats.duration_ms);
    if output.command == "test" {
        write_interactive_tests(output, ctx, suppress_error, err);
        return;
    }
    if !output.ok {
        if !suppress_error {
            write_failure_or_error(output, ctx, None, err);
        }
        let label = red_bold(
            ctx,
            &format!("{} failed", capitalize_command(&output.command)),
        );
        let _ = writeln!(err, "{label} in {duration}");
        return;
    }
    match output.command.as_str() {
        "build" => {
            let target_word = pluralize(output.targets.len(), "target", "targets");
            let executed = output.stats.actions_executed;
            let cached = output.stats.action_cache_hits;
            let detail = if executed == 0 && cached == 0 {
                match baseline_label(&output.stats.baseline_mode) {
                    Some(mode) => format!("up-to-date, {mode}"),
                    None => "up-to-date".to_string(),
                }
            } else {
                format!("{executed} executed, {cached} cached")
            };
            let _ = writeln!(
                err,
                "{} {} {target_word} in {duration} ({detail})",
                green_bold(ctx, "Built"),
                output.targets.len()
            );
        }
        "install" | "uninstall" => {
            write_install_or_uninstall(output, ctx, false, err);
        }
        other => {
            write_clean_or_lock(
                other,
                output.clean_report,
                output.lock_report.as_ref(),
                false,
                err,
            );
        }
    }
}

fn write_install_or_uninstall(
    output: &CommandOutput,
    ctx: UiContext,
    agent: bool,
    err: &mut impl Write,
) {
    let Some(report) = &output.install_report else {
        return;
    };
    if let Some(removed) = &report.removed {
        let msg = if agent {
            format!("ok: uninstalled {removed}")
        } else {
            format!("{} {removed}", green_bold(ctx, "Uninstalled"))
        };
        let _ = writeln!(err, "{msg}");
        return;
    }
    let Some(upgraded) = report.upgraded else {
        if !agent && report.installs.is_empty() {
            let _ = writeln!(err, "No tools installed");
        }
        return;
    };
    let Some(tool) = report.installs.first() else {
        return;
    };
    let duration = format_duration(output.stats.duration_ms);
    if agent {
        let verb = if upgraded { "upgraded" } else { "installed" };
        let _ = writeln!(
            err,
            "ok: {verb} {} -> {} in {duration}",
            tool.name,
            tool.bin_path.display()
        );
        return;
    }
    let verb = if upgraded { "Upgraded" } else { "Installed" };
    let _ = writeln!(
        err,
        "{} {} -> {} in {duration}",
        green_bold(ctx, verb),
        tool.name,
        tool.bin_path.display()
    );
}

fn write_interactive_tests(
    output: &CommandOutput,
    ctx: UiContext,
    suppress_error: bool,
    err: &mut impl Write,
) {
    if !output.ok && !suppress_error && output.test_reports.is_empty() {
        write_failure_or_error(output, ctx, None, err);
    }
    let (passed_cases, failed_cases, cached_cases) = tally_tests(output);
    let passing_targets: Vec<_> = output.test_reports.iter().filter(|r| r.passed).collect();
    if passing_targets.len() > INTERACTIVE_PASS_COLLAPSE_THRESHOLD {
        let _ = writeln!(
            err,
            "{} {} targets ({passed_cases} passed, {cached_cases} cached)",
            green_bold(ctx, "PASS"),
            passing_targets.len()
        );
    } else {
        for report in &passing_targets {
            let target_cached = report.cases.iter().filter(|c| c.cached).count();
            let target_ms: u64 = report.cases.iter().map(|c| c.duration_ms).sum();
            let _ = writeln!(
                err,
                "{} {} {}",
                green_bold(ctx, "PASS"),
                report.label,
                dim(
                    ctx,
                    &format!(
                        "({} passed, {target_cached} cached, {})",
                        report.cases.len(),
                        format_duration(target_ms)
                    )
                )
            );
        }
    }
    write_failed_test_reports(output, ctx, err);
    let summary_prefix = if output.ok {
        green_bold(ctx, "Tests:")
    } else {
        red_bold(ctx, "Tests:")
    };
    let _ = writeln!(
        err,
        "{summary_prefix} {passed_cases} passed, {failed_cases} failed, {cached_cases} cached in {}",
        format_duration(output.stats.duration_ms)
    );
}

fn write_agent(
    output: &CommandOutput,
    ctx: UiContext,
    suppress_error: bool,
    repo_root: Option<&Path>,
    err: &mut impl Write,
) {
    let duration = format_duration(output.stats.duration_ms);
    if output.command == "test" {
        write_agent_tests(output, ctx, suppress_error, repo_root, err);
        return;
    }
    if !output.ok {
        if !suppress_error {
            write_failure_or_error(output, ctx, repo_root, err);
        }
        return;
    }
    match output.command.as_str() {
        "build" => {
            let count = output.targets.len();
            let target_word = pluralize(count, "target", "targets");
            let total_actions = output.stats.actions_executed + output.stats.action_cache_hits;
            let action_word = pluralize(total_actions as usize, "action", "actions");
            let _ = writeln!(
                err,
                "ok: build {count} {target_word} in {duration} ({total_actions} {action_word})"
            );
        }
        "install" | "uninstall" => {
            write_install_or_uninstall(output, ctx, true, err);
        }
        other => {
            write_clean_or_lock(
                other,
                output.clean_report,
                output.lock_report.as_ref(),
                true,
                err,
            );
        }
    }
}

fn write_agent_tests(
    output: &CommandOutput,
    ctx: UiContext,
    suppress_error: bool,
    repo_root: Option<&Path>,
    err: &mut impl Write,
) {
    let duration = format_duration(output.stats.duration_ms);
    let (passed_cases, failed_cases, cached_cases) = tally_tests(output);
    if output.ok {
        let _ = writeln!(
            err,
            "ok: test {passed_cases} passed ({cached_cases} cached) in {duration}"
        );
        return;
    }
    if !suppress_error && output.test_reports.is_empty() {
        write_failure_or_error(output, ctx, repo_root, err);
    }
    let mut rendered_cases = Vec::new();
    let mut full_logs = Vec::new();
    for report in output.test_reports.iter().filter(|r| !r.passed) {
        for case in report
            .cases
            .iter()
            .filter(|case| case.outcome == TestOutcome::Fail)
        {
            let suffix = if case.diagnostics.is_empty() {
                String::new()
            } else {
                format!(": {}", case.diagnostics)
            };
            let combined = combine_logs(&case.stderr, &case.stdout);
            let bounded = if combined.is_empty() {
                None
            } else {
                let (body, truncated) = bound_agent_text(&combined);
                if truncated {
                    full_logs.push(format!("=== {} {} ===\n{combined}", report.label, case.id));
                }
                Some((body, truncated))
            };
            rendered_cases.push((&report.label, &case.id, suffix, bounded));
        }
    }
    let log_written =
        !full_logs.is_empty() && write_last_failure_log(&full_logs.join("\n\n"), repo_root);
    for (label, case_id, suffix, bounded) in rendered_cases {
        let _ = writeln!(err, "FAIL {label} {case_id}{suffix}");
        if let Some((body, truncated)) = bounded {
            let text = if truncated {
                append_truncation_note(body, log_written)
            } else {
                body
            };
            let _ = writeln!(err, "{text}");
        }
    }
    let _ = writeln!(
        err,
        "fail: test {passed_cases} passed, {failed_cases} failed in {duration}"
    );
}

fn write_ci(output: &CommandOutput, ctx: UiContext, suppress_error: bool, err: &mut impl Write) {
    let duration = format_duration(output.stats.duration_ms);
    if output.command == "test" {
        write_ci_tests(output, ctx, suppress_error, err);
        return;
    }
    if !output.ok {
        if !suppress_error {
            write_failure_or_error(output, ctx, None, err);
        }
        let _ = writeln!(err, "Weld {} failed in {duration}", output.command);
        return;
    }
    match output.command.as_str() {
        "build" => {
            let hit_pct = cache_hit_percent(output);
            let _ = writeln!(err, "Weld build succeeded in {duration}");
            if let Some(mode) = baseline_label(&output.stats.baseline_mode) {
                let _ = writeln!(err, "  baseline: {mode}");
            }
            let _ = writeln!(
                err,
                "  starlark: {} build, {} bzl",
                output.stats.starlark_build_evals, output.stats.starlark_bzl_evals
            );
            let _ = writeln!(
                err,
                "  targets: {} built, {} skipped clean, {} early cutoff",
                output.targets.len(),
                output.stats.targets_skipped_clean,
                output.stats.targets_early_cutoff
            );
            let _ = writeln!(err, "  actions: {} executed", output.stats.actions_executed);
            let _ = writeln!(
                err,
                "  cache: {}/{} hits ({hit_pct}%, {} local, {} remote)",
                output.stats.action_cache_hits,
                output.stats.action_cache_lookups,
                output.stats.action_cache_local_hits,
                output.stats.action_cache_remote_hits
            );
        }
        "install" | "uninstall" => {
            write_install_or_uninstall(output, ctx, false, err);
        }
        other => {
            write_clean_or_lock(
                other,
                output.clean_report,
                output.lock_report.as_ref(),
                false,
                err,
            );
        }
    }
}

fn write_clean_or_lock(
    command: &str,
    report: Option<CleanReport>,
    lock_report: Option<&LockReport>,
    agent: bool,
    err: &mut impl Write,
) {
    match command {
        "clean" => {
            let _ = writeln!(err, "{}", format_clean_message(report, agent));
        }
        "lock" => {
            let message = if agent { "ok: lock" } else { "Wrote WELD.lock" };
            let _ = writeln!(err, "{message}");
        }
        "update" => write_update_report(lock_report, agent, err),
        _ => {}
    }
}

fn write_update_report(report: Option<&LockReport>, agent: bool, err: &mut impl Write) {
    let Some(report) = report else {
        let message = if agent {
            "ok: update"
        } else {
            "Updated WELD.lock"
        };
        let _ = writeln!(err, "{message}");
        return;
    };
    if report.updated.is_empty() {
        if agent {
            let _ = writeln!(err, "ok: update (up to date, {} locked)", report.total);
        } else {
            let _ = writeln!(
                err,
                "WELD.lock already up to date ({} locked)",
                report.total
            );
        }
        return;
    }
    let unchanged = report.total.saturating_sub(report.updated.len());
    if agent {
        let _ = writeln!(
            err,
            "ok: update ({} updated, {unchanged} unchanged)",
            report.updated.len()
        );
    } else {
        let _ = writeln!(
            err,
            "Updated WELD.lock ({} updated, {unchanged} unchanged)",
            report.updated.len()
        );
    }
    for change in &report.updated {
        let new_short = floor_char_slice(&change.new_rev, 12);
        match change.previous_rev.as_deref() {
            Some(prev) => {
                let prev_short = floor_char_slice(prev, 12);
                let _ = writeln!(err, "  {}: {prev_short} -> {new_short}", change.name);
            }
            None => {
                let _ = writeln!(err, "  {}: locked {new_short}", change.name);
            }
        }
    }
}

fn write_failed_test_reports(output: &CommandOutput, ctx: UiContext, err: &mut impl Write) {
    for report in output.test_reports.iter().filter(|r| !r.passed) {
        let _ = writeln!(err, "{} {}", red_bold(ctx, "FAIL"), report.label);
        for case in report
            .cases
            .iter()
            .filter(|case| case.outcome == TestOutcome::Fail)
        {
            let _ = writeln!(err, "  {} {}", red_bold(ctx, "[FAIL]"), case.id);
            if !case.diagnostics.is_empty() {
                let _ = writeln!(err, "    {}", case.diagnostics);
            }
            write_test_case_logs(&case.stdout, &case.stderr, err);
        }
    }
}

fn write_test_case_logs(stdout: &str, stderr: &str, err: &mut impl Write) {
    for log in [stdout, stderr] {
        if !log.is_empty() {
            let _ = writeln!(err, "{}", log.trim_end());
        }
    }
}

fn write_ci_tests(
    output: &CommandOutput,
    ctx: UiContext,
    suppress_error: bool,
    err: &mut impl Write,
) {
    if !output.ok && !suppress_error && output.test_reports.is_empty() {
        write_failure_or_error(output, ctx, None, err);
    }
    let (passed_cases, failed_cases, cached_cases) = tally_tests(output);
    for report in &output.test_reports {
        let status = if report.passed { "PASS" } else { "FAIL" };
        let _ = writeln!(err, "{status} {}", report.label);
        for case in &report.cases {
            let tag = if case.cached { "CACHED" } else { "RUN" };
            let outcome = match case.outcome {
                TestOutcome::Pass => "PASS",
                TestOutcome::Fail => "FAIL",
            };
            let _ = writeln!(err, "  [{outcome}/{tag}] {}", case.id);
            if !case.diagnostics.is_empty() {
                let _ = writeln!(err, "    {}", case.diagnostics);
            }
            if case.outcome != TestOutcome::Fail {
                continue;
            }
            write_test_case_logs(&case.stdout, &case.stderr, err);
            if ctx.github_actions {
                let msg = first_non_empty_line(&case.stderr)
                    .or_else(|| first_non_empty_line(&case.stdout))
                    .unwrap_or(case.diagnostics.as_str());
                let _ = writeln!(
                    err,
                    "::error title={} {}::{}",
                    escape_gha_property(&report.label),
                    escape_gha_property(&case.id),
                    escape_gha_message(msg)
                );
            }
        }
    }
    let _ = writeln!(
        err,
        "Tests: {passed_cases} passed, {failed_cases} failed, {cached_cases} cached in {}",
        format_duration(output.stats.duration_ms)
    );
}

fn write_failure_or_error(
    output: &CommandOutput,
    ctx: UiContext,
    repo_root: Option<&Path>,
    err: &mut impl Write,
) {
    if let Some(failure) = &output.failure {
        let _ = writeln!(err, "{}", format_action_failure(failure, ctx, repo_root));
        return;
    }
    if let Some(message) = &output.error {
        let text: Cow<'_, str> = if ctx.mode == ResolvedUi::Agent {
            Cow::Owned(bound_agent_output_with_log(message, repo_root))
        } else {
            Cow::Borrowed(message.as_str())
        };
        let _ = writeln!(err, "error: {text}");
    }
}

fn format_full_action_failure(failure: &ActionFailure, ctx: UiContext) -> String {
    let mut sections = vec![red_bold(ctx, &action_failure_header(failure))];
    if !failure.command.is_empty() {
        sections.push(format!("command: {}", failure.command.join(" ")));
    }
    push_failure_streams(&mut sections, failure);
    sections.join("\n")
}

fn format_agent_action_failure(failure: &ActionFailure, repo_root: Option<&Path>) -> String {
    let header = format!(
        "fail: {} {} ({}) exit {}",
        failure.target, failure.category, failure.identifier, failure.exit_code
    );
    let raw_body = combine_logs(&failure.stderr, &failure.stdout);
    if raw_body.is_empty() {
        return header;
    }
    format!(
        "{header}\n{}",
        bound_agent_output_with_log(&raw_body, repo_root)
    )
}

fn format_ci_action_failure(failure: &ActionFailure, ctx: UiContext) -> String {
    let mut sections = vec![action_failure_header(failure)];
    let cmd_line = failure.command.join(" ");
    if !cmd_line.is_empty() {
        if ctx.github_actions && cmd_line.len() > GHA_COMMAND_GROUP_THRESHOLD {
            sections.push(format!("::group::Command\n{cmd_line}\n::endgroup::"));
        } else {
            sections.push(format!("command: {cmd_line}"));
        }
    }
    push_failure_streams(&mut sections, failure);
    if ctx.github_actions {
        let detail = first_non_empty_line(&failure.stderr)
            .or_else(|| first_non_empty_line(&failure.stdout))
            .unwrap_or("action failed");
        sections.push(format!(
            "::error title={} {}::exit {}: {}",
            escape_gha_property(&failure.target),
            escape_gha_property(&failure.category),
            failure.exit_code,
            escape_gha_message(detail)
        ));
    }
    sections.join("\n")
}

fn action_failure_header(failure: &ActionFailure) -> String {
    format!(
        "error: target '{}' action '{}' ({}) failed (exit {})",
        failure.target, failure.category, failure.identifier, failure.exit_code
    )
}

fn push_failure_streams(sections: &mut Vec<String>, failure: &ActionFailure) {
    let stderr_text = failure.stderr.trim_end();
    if !stderr_text.is_empty() {
        sections.push(format!("stderr:\n{stderr_text}"));
    }
    let stdout_text = failure.stdout.trim_end();
    if !stdout_text.is_empty() {
        sections.push(format!("stdout:\n{stdout_text}"));
    }
}

fn combine_logs(stderr_text: &str, stdout_text: &str) -> String {
    let err = stderr_text.trim_end();
    let out = stdout_text.trim_end();
    if err.is_empty() {
        return out.to_string();
    }
    if out.is_empty() {
        return err.to_string();
    }
    format!("{err}\n{out}")
}

fn bound_agent_output_with_log(raw: &str, repo_root: Option<&Path>) -> String {
    let (body, truncated) = bound_agent_text(raw);
    if !truncated {
        return body;
    }
    let log_written = write_last_failure_log(raw, repo_root);
    append_truncation_note(body, log_written)
}

fn bound_agent_text(raw: &str) -> (String, bool) {
    let stripped = strip_ansi(raw);
    let collapsed = collapse_blank_lines(&stripped);
    let lines: Vec<&str> = collapsed.lines().collect();
    let exceeds_lines = lines.len() > AGENT_MAX_LINES;
    let exceeds_bytes = collapsed.len() > AGENT_MAX_BYTES;
    if !exceeds_lines && !exceeds_bytes {
        return (collapsed, false);
    }
    let mut kept = if exceeds_lines {
        let head = lines[..AGENT_HEAD_LINES].join("\n");
        let tail = lines[lines.len() - AGENT_TAIL_LINES..].join("\n");
        format!("{head}\n...\n{tail}")
    } else {
        collapsed
    };
    if kept.len() > AGENT_MAX_BYTES {
        let half = AGENT_MAX_BYTES / 2 - 16;
        let head = floor_char_slice(&kept, half);
        let tail = ceil_char_suffix(&kept, half);
        kept = format!("{head}\n...\n{tail}");
    }
    (kept, true)
}

fn append_truncation_note(body: String, log_written: bool) -> String {
    if log_written {
        format!("{body}\n[truncated; full log: {LAST_FAILURE_LOG_REL}]")
    } else {
        format!("{body}\n[truncated]")
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = Vec::new();
    let mut prev_blank = false;
    for line in input.lines() {
        let is_blank = line.trim().is_empty();
        if is_blank && prev_blank {
            continue;
        }
        out.push(line);
        prev_blank = is_blank;
    }
    out.join("\n")
}

fn write_last_failure_log(raw: &str, repo_root: Option<&Path>) -> bool {
    let Some(root) = repo_root else {
        return false;
    };
    atomic_write_bytes(&root.join(LAST_FAILURE_LOG_REL), raw.as_bytes(), false).is_ok()
}

fn floor_char_slice(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn ceil_char_suffix(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn tally_tests(output: &CommandOutput) -> (u64, u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut cached = 0u64;
    for report in &output.test_reports {
        for case in &report.cases {
            if case.outcome == TestOutcome::Pass {
                passed += 1;
            } else {
                failed += 1;
            }
            if case.cached {
                cached += 1;
            }
        }
    }
    (passed, failed, cached)
}

fn baseline_label(mode: &str) -> Option<&str> {
    (!mode.is_empty()).then_some(mode)
}

fn format_clean_message(report: Option<CleanReport>, agent: bool) -> String {
    let Some(report) = report else {
        return if agent {
            "ok: clean".to_string()
        } else {
            "Cleaned weld-out/".to_string()
        };
    };
    let word = pluralize(report.entries_removed as usize, "entry", "entries");
    let size = format_bytes(report.bytes_removed);
    if agent {
        format!("ok: clean ({} {word}, {size})", report.entries_removed)
    } else {
        format!(
            "Cleaned {} stale cache {word} ({size})",
            report.entries_removed
        )
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn capitalize_command(cmd: &str) -> String {
    let mut chars = cmd.chars();
    let Some(first) = chars.next() else {
        return "Command".to_string();
    };
    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
}

fn pluralize<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn cache_hit_percent(output: &CommandOutput) -> u64 {
    let lookups = output.stats.action_cache_lookups;
    if lookups == 0 {
        return 0;
    }
    (output.stats.action_cache_hits * 100) / lookups
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn escape_gha_property(text: &str) -> Cow<'_, str> {
    escape_gha(text, true)
}

fn escape_gha_message(text: &str) -> Cow<'_, str> {
    escape_gha(text, false)
}

fn escape_gha(text: &str, escape_delimiters: bool) -> Cow<'_, str> {
    let replacement = |ch: char| match ch {
        '%' => Some("%25"),
        '\r' => Some("%0D"),
        '\n' => Some("%0A"),
        ':' if escape_delimiters => Some("%3A"),
        ',' if escape_delimiters => Some("%2C"),
        _ => None,
    };
    if !text.chars().any(|ch| replacement(ch).is_some()) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match replacement(ch) {
            Some(escaped) => out.push_str(escaped),
            None => out.push(ch),
        }
    }
    Cow::Owned(out)
}
