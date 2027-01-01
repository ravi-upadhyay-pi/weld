use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use clap::Parser;
use clap::error::ErrorKind;
use parking_lot::Mutex;
use tempfile::tempdir;

use super::*;
use crate::cli::progress::BuildPhase;
use crate::cli::progress::UiEvent;
use crate::cli::progress::UiRenderer;
use crate::cli::render::format_action_failure;
use crate::cli::render::write_command_output;
use crate::cli::ui::ResolvedUi;
use crate::cli::ui::UiContext;
use crate::cli::ui::resolve_ui_context;
use crate::cli::ui::strip_ansi;
use crate::cli::ui::truncate_visible;
use crate::model::ActionFailure;
use crate::model::AqueryAction;
use crate::model::CommandOutput;
use crate::model::Stats;

#[test]
fn test_exact_case_preserves_rerun_filter_and_json() {
    // Arrange: mix global flags with test options.
    let args = [
        "weld", "test", "//:fl3", "--case", "tst1", "--filter", "tst", "--rerun", "--json",
    ];

    // Act: parse the command without opening a repository.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: all test filters and flags are preserved.
    assert!(cli.json);
    let Command::Test {
        targets,
        case_filter,
        filter,
        rerun,
        watch,
    } = cli.command
    else {
        panic!("expected Test command");
    };
    assert_eq!(targets, ["//:fl3"]);
    assert_eq!(case_filter.as_deref(), Some("tst1"));
    assert_eq!(filter.as_deref(), Some("tst"));
    assert!(rerun);
    assert!(!watch);
}

#[test]
fn build_with_flags_captures_jobs_config_overrides_and_remote_cache() {
    // Arrange: combine build with parallel, config, repo override, and cache flags.
    let args = [
        "weld",
        "-j",
        "8",
        "-c",
        "mode.opt=true",
        "--override",
        "dep=/tmp/dep",
        "--remote-cache",
        "127.0.0.1:9090",
        "--remote-cache-upload",
        "--locked",
        "--offline",
        "build",
        "//...",
        "--show-outputs",
    ];

    // Act: parse the CLI arguments.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: global and subcommand options match the input tokens.
    assert_eq!(cli.jobs, Some(8));
    assert_eq!(cli.config_overrides, ["mode.opt=true"]);
    assert_eq!(cli.repo_overrides, ["dep=/tmp/dep"]);
    assert_eq!(cli.remote_cache.as_deref(), Some("127.0.0.1:9090"));
    assert!(cli.remote_cache_upload);
    assert!(cli.locked);
    assert!(cli.offline);
    let Command::Build {
        targets,
        show_outputs,
        out,
        no_materialize,
        materialize,
        watch,
    } = cli.command
    else {
        panic!("expected Build command");
    };
    assert_eq!(targets, ["//..."]);
    assert!(show_outputs);
    assert!(out.is_none());
    assert!(!no_materialize);
    assert!(!materialize);
    assert!(!watch);
}

#[test]
fn run_after_separator_passes_flags_verbatim() {
    // Arrange: the program accepts a flag that Weld also recognizes.
    let args = ["weld", "run", "//:app", "--", "--json", "value"];

    // Act: parse the separator and program arguments.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: the program owns every token after the separator.
    assert!(!cli.json);
    let Command::Run {
        target,
        watch,
        watch_notify,
        args,
    } = cli.command
    else {
        panic!("expected Run command");
    };
    assert_eq!(target, "//:app");
    assert!(!watch);
    assert!(!watch_notify);
    assert_eq!(args, ["--json", "value"]);
}

#[test]
fn uquery_clean_lock_parse_subcommands() {
    // Arrange: prepare command invocations for uquery, clean, and lock.
    let query_cli = CliArgs::try_parse_from(["weld", "uquery", "deps(//:app)"]).unwrap();
    let clean_cli = CliArgs::try_parse_from(["weld", "clean"]).unwrap();
    let lock_cli = CliArgs::try_parse_from(["weld", "lock"]).unwrap();

    // Act: inspect parsed command variants.
    let is_query =
        matches!(query_cli.command, Command::Uquery { ref expr } if expr == "deps(//:app)");
    let is_clean = matches!(clean_cli.command, Command::Clean { stale: None });
    let is_lock = matches!(lock_cli.command, Command::Lock);

    // Assert: all three subcommands map to their exact variants.
    assert!(is_query);
    assert!(is_clean);
    assert!(is_lock);
}

#[test]
fn clean_stale_arg_parses_default_and_explicit_days() {
    // Arrange: parse plain clean, --stale with default, --stale 7, and --stale=0.
    let default_stale = CliArgs::try_parse_from(["weld", "clean", "--stale"]).unwrap();
    let days_stale = CliArgs::try_parse_from(["weld", "clean", "--stale", "7"]).unwrap();
    let zero_stale = CliArgs::try_parse_from(["weld", "clean", "--stale=0"]).unwrap();

    // Act: match parsed Clean variants.
    let is_config_default = matches!(
        default_stale.command,
        Command::Clean {
            stale: Some(StaleCleanArg::ConfigDefault)
        }
    );
    let is_seven_days = matches!(
        days_stale.command,
        Command::Clean {
            stale: Some(StaleCleanArg::Days(7))
        }
    );
    let is_zero_days = matches!(
        zero_stale.command,
        Command::Clean {
            stale: Some(StaleCleanArg::Days(0))
        }
    );

    // Assert: each form maps to the expected StaleCleanArg variant.
    assert!(is_config_default);
    assert!(is_seven_days);
    assert!(is_zero_days);
}

#[test]
fn build_without_target_returns_usage_error() {
    // Arrange: no implicit whole-repository build.
    let args = ["weld", "build"];

    // Act: parse the incomplete command.
    let error = CliArgs::try_parse_from(args).unwrap_err();

    // Assert: clap returns a missing required argument usage error.
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn build_show_output_alias_sets_show_outputs_flag() {
    // Arrange: command using the singular `--show-output` alias.
    let args = ["weld", "build", "--show-output", "//:app"];

    // Act: parse CLI arguments.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: show_outputs flag is enabled cleanly.
    let Command::Build {
        targets,
        show_outputs,
        ..
    } = cli.command
    else {
        panic!("expected Build command");
    };
    assert_eq!(targets, ["//:app"]);
    assert!(show_outputs);
}

#[test]
fn repo_inspect_and_workspace_status_parse_dir_and_json() {
    // Arrange: command lines for repo inspect and workspace status with --dir and --json.
    let repo_cli =
        CliArgs::try_parse_from(["weld", "repo", "inspect", "--dir", "/tmp/r", "--json"]).unwrap();
    let ws_cli =
        CliArgs::try_parse_from(["weld", "workspace", "status", "--dir", "/tmp/w", "--json"])
            .unwrap();

    // Act: inspect parsed subcommands.
    let repo_ok = matches!(
        repo_cli.command,
        Command::Repo(RepoCommand::Inspect { dir: Some(ref p) }) if p == Path::new("/tmp/r")
    );
    let ws_ok = matches!(
        ws_cli.command,
        Command::Workspace(WorkspaceCommand::Status { dir: Some(ref p) }) if p == Path::new("/tmp/w")
    );

    // Assert: both subcommands preserve --dir and global --json flags.
    assert!(repo_cli.json);
    assert!(ws_cli.json);
    assert!(repo_ok);
    assert!(ws_ok);
}

#[test]
fn ui_flag_parses_all_modes_and_rejects_legacy_progress() {
    // Arrange: command lines covering every --ui mode plus removed --progress flag.
    let default_cli = CliArgs::try_parse_from(["weld", "build", "//:app"]).unwrap();
    let interactive_cli =
        CliArgs::try_parse_from(["weld", "--ui", "interactive", "build", "//:app"]).unwrap();
    let agent_cli = CliArgs::try_parse_from(["weld", "--ui", "agent", "build", "//:app"]).unwrap();
    let ci_cli = CliArgs::try_parse_from(["weld", "--ui", "ci", "build", "//:app"]).unwrap();
    let quiet_cli = CliArgs::try_parse_from(["weld", "--ui", "quiet", "build", "//:app"]).unwrap();

    // Act: attempt parsing the removed legacy --progress flag.
    let legacy_err = CliArgs::try_parse_from(["weld", "--progress", "plain", "build", "//:app"]);

    // Assert: --ui parses every variant and --progress is rejected.
    assert_eq!(default_cli.ui, None);
    assert_eq!(interactive_cli.ui, Some(UiArg::Interactive));
    assert_eq!(agent_cli.ui, Some(UiArg::Agent));
    assert_eq!(ci_cli.ui, Some(UiArg::Ci));
    assert_eq!(quiet_cli.ui, Some(UiArg::Quiet));
    assert!(legacy_err.is_err());
}

#[test]
fn cquery_and_aquery_parse_subcommands() {
    // Arrange: command invocations for cquery and aquery.
    let cquery_cli = CliArgs::try_parse_from(["weld", "cquery", "deps(//:app)"]).unwrap();
    let aquery_cli = CliArgs::try_parse_from(["weld", "aquery", "inputs(//:app)"]).unwrap();

    // Act: inspect parsed command variants.
    let cquery_ok =
        matches!(cquery_cli.command, Command::Cquery { ref expr } if expr == "deps(//:app)");
    let aquery_ok =
        matches!(aquery_cli.command, Command::Aquery { ref expr } if expr == "inputs(//:app)");

    // Assert: both query commands bind their expression argument.
    assert!(cquery_ok);
    assert!(aquery_ok);
}

#[test]
fn resolve_ui_context_prioritizes_json_flag_env_ci_agent_and_tty() {
    // Arrange: environment maps covering each resolution tier.
    let none = |_name: &str| None;
    let weld_ci = |name: &str| (name == "WELD_UI").then(|| "ci".to_string());
    let weld_bad = |name: &str| (name == "WELD_UI").then(|| "fancy".to_string());
    let ci_env = |name: &str| match name {
        "CI" | "GITHUB_ACTIONS" => Some("true".to_string()),
        _ => None,
    };
    let dumb_tty = |name: &str| (name == "TERM").then(|| "dumb".to_string());
    let no_color = |name: &str| (name == "NO_COLOR").then(|| "1".to_string());

    // Act: resolve contexts across combinations.
    let json_wins =
        resolve_ui_context(Some(UiMode::Interactive), None, true, ci_env, true, 120).unwrap();
    let flag_wins =
        resolve_ui_context(Some(UiMode::Quiet), None, false, ci_env, true, 120).unwrap();
    let env_wins =
        resolve_ui_context(None, Some(UiMode::Quiet), false, weld_ci, true, 120).unwrap();
    let cfg_wins = resolve_ui_context(None, Some(UiMode::Ci), false, none, true, 120).unwrap();
    let auto_flag_beats_cfg = resolve_ui_context(
        Some(UiMode::Auto),
        Some(UiMode::Ci),
        false,
        weld_ci,
        true,
        120,
    )
    .unwrap();
    let env_invalid = resolve_ui_context(None, None, false, weld_bad, true, 120);
    let ci_ctx = resolve_ui_context(None, None, false, ci_env, true, 120).unwrap();
    let agent_ctx = resolve_ui_context(None, None, false, dumb_tty, true, 120).unwrap();
    let tty_ctx = resolve_ui_context(None, None, false, none, true, 10).unwrap();
    let nocolor_ctx = resolve_ui_context(None, None, false, no_color, true, 500).unwrap();
    let pipe_ctx = resolve_ui_context(None, None, false, none, false, 80).unwrap();

    // Assert: precedence, color gating, and width clamping match the contract.
    assert_eq!(json_wins.mode, ResolvedUi::Json);
    assert_eq!(flag_wins.mode, ResolvedUi::Quiet);
    assert_eq!(env_wins.mode, ResolvedUi::Ci);
    assert_eq!(cfg_wins.mode, ResolvedUi::Ci);
    assert_eq!(auto_flag_beats_cfg.mode, ResolvedUi::Interactive);
    assert!(env_invalid.is_err());
    assert_eq!(ci_ctx.mode, ResolvedUi::Ci);
    assert!(ci_ctx.github_actions);
    assert!(!ci_ctx.color);
    assert_eq!(agent_ctx.mode, ResolvedUi::Agent);
    assert!(!agent_ctx.color);
    assert_eq!(tty_ctx.mode, ResolvedUi::Interactive);
    assert!(tty_ctx.color);
    assert_eq!(tty_ctx.term_width, 40);
    assert!(!nocolor_ctx.color);
    assert_eq!(nocolor_ctx.term_width, 240);
    assert_eq!(pipe_ctx.mode, ResolvedUi::Agent);
}

#[test]
fn ui_auto_ignores_vendor_agent_env_vars_and_uses_tty_and_ci() {
    // Arrange: vendor agent and vendor CI env vars that must not trigger auto detection.
    let ignored_vars = [
        "CLAUDECODE",
        "CODEX_CI",
        "CODEX_SANDBOX",
        "CODEX_THREAD_ID",
        "OPENAI_CODEX",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "OPENCODE",
        "AIDER",
        "AMP_CURRENT_THREAD_ID",
        "AI_AGENT",
        "AGENT",
        "GITLAB_CI",
        "BUILDKITE",
        "CIRCLECI",
        "TF_BUILD",
        "JENKINS_URL",
        "GITHUB_ACTIONS",
    ];
    let vendor_env = |name: &str| ignored_vars.contains(&name).then(|| "1".to_string());
    let ci_env = |name: &str| (name == "CI").then(|| "true".to_string());
    let none = |_name: &str| None;

    // Act: resolve auto UI across TTY, non-TTY, vendor env vars, and CI.
    let tty_with_vendors = resolve_ui_context(None, None, false, vendor_env, true, 100).unwrap();
    let pipe_ctx = resolve_ui_context(None, None, false, none, false, 100).unwrap();
    let ci_ctx = resolve_ui_context(None, None, false, ci_env, true, 100).unwrap();

    // Assert: vendor env vars are ignored; only CI, TERM=dumb, and TTY drive auto mode.
    assert_eq!(tty_with_vendors.mode, ResolvedUi::Interactive);
    assert_eq!(pipe_ctx.mode, ResolvedUi::Agent);
    assert_eq!(ci_ctx.mode, ResolvedUi::Ci);
    assert!(!ci_ctx.github_actions);
    assert!(tty_with_vendors.github_actions);
}

#[test]
fn build_no_materialize_conflicts_with_out_and_show_outputs() {
    // Arrange: valid and conflicting build flag invocations.
    let no_mat = CliArgs::try_parse_from(["weld", "build", "--no-materialize", "//:app"]).unwrap();
    let mat = CliArgs::try_parse_from(["weld", "build", "--materialize", "//:app"]).unwrap();

    // Act: parse conflicting combinations with --no-materialize.
    let with_materialize = CliArgs::try_parse_from([
        "weld",
        "build",
        "--no-materialize",
        "--materialize",
        "//:app",
    ]);
    let with_out = CliArgs::try_parse_from([
        "weld",
        "build",
        "--no-materialize",
        "--out",
        "a.bin",
        "//:app",
    ]);
    let with_show_outputs = CliArgs::try_parse_from([
        "weld",
        "build",
        "--no-materialize",
        "--show-outputs",
        "//:app",
    ]);
    let with_show_output_alias = CliArgs::try_parse_from([
        "weld",
        "build",
        "--no-materialize",
        "--show-output",
        "//:app",
    ]);

    // Assert: standalone flags succeed while all conflicting pairs fail argument validation.
    assert!(matches!(
        no_mat.command,
        Command::Build {
            no_materialize: true,
            materialize: false,
            ..
        }
    ));
    assert!(matches!(
        mat.command,
        Command::Build {
            no_materialize: false,
            materialize: true,
            ..
        }
    ));
    assert_eq!(
        with_materialize.unwrap_err().kind(),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(with_out.unwrap_err().kind(), ErrorKind::ArgumentConflict);
    assert_eq!(
        with_show_outputs.unwrap_err().kind(),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        with_show_output_alias.unwrap_err().kind(),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn strip_ansi_and_truncate_visible_preserve_visible_budget() {
    // Arrange: ANSI-colored text exceeding the target column budget.
    let styled = "\x1b[1;31mhello world from weld\x1b[0m";

    // Act: strip escapes and truncate to 10 visible characters.
    let plain = strip_ansi(styled);
    let truncated = truncate_visible(styled, 10);

    // Assert: stripped text has no escape bytes and truncated visible text fits width 10.
    assert_eq!(plain, "hello world from weld");
    assert_eq!(strip_ansi(&truncated), "hello w...");
    assert!(truncated.ends_with("\x1b[0m"));
}

#[test]
fn ui_renderer_interactive_delays_and_erases_two_line_progress() {
    // Arrange: interactive renderer with captured output sink and fixed start instant.
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_buf = Arc::clone(&captured);
    let ctx = UiContext {
        mode: ResolvedUi::Interactive,
        color: false,
        github_actions: false,
        term_width: 40,
    };
    let renderer = UiRenderer::with_sink(
        ctx,
        Arc::new(move |chunk| sink_buf.lock().push(chunk.to_string())),
    );
    let base = Instant::now();

    // Act: emit early work (within 100ms), then tick past 100ms, then finish cleanly.
    renderer.apply_at(
        UiEvent::PhaseChanged {
            phase: BuildPhase::Building,
        },
        base,
    );
    renderer.apply_at(UiEvent::WorkAdded { count: 3 }, base);
    renderer.apply_at(
        UiEvent::WorkItemStarted {
            owner: "//:a".to_string(),
            idx: 0,
            category: "Compile".to_string(),
            identifier: "very/long/path/to/some/source_file.rs".to_string(),
        },
        base,
    );
    let early_count = captured.lock().len();
    renderer.tick_at(base + Duration::from_millis(150));
    renderer.finish();

    // Assert: no flicker under 100ms, 2-line render clamped to 39 cols, and clean erase on finish.
    let chunks = captured.lock().clone();
    assert_eq!(early_count, 0);
    assert_eq!(chunks.len(), 2);
    for line in chunks[0].lines() {
        assert!(line.chars().count() <= 39);
    }
    assert_eq!(chunks[1], "\x1b[1A\r\x1b[J");
}

#[test]
fn ui_renderer_ci_emits_periodic_milestones_without_ansi() {
    // Arrange: CI renderer capturing milestone output.
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_buf = Arc::clone(&captured);
    let ctx = UiContext {
        mode: ResolvedUi::Ci,
        color: false,
        github_actions: false,
        term_width: 80,
    };
    let renderer = UiRenderer::with_sink(
        ctx,
        Arc::new(move |chunk| sink_buf.lock().push(chunk.to_string())),
    );
    let base = Instant::now();

    // Act: start build, tick at 4s (silent), 5s (first), 14s (silent), and 15s (second).
    renderer.apply_at(
        UiEvent::PhaseChanged {
            phase: BuildPhase::Building,
        },
        base,
    );
    renderer.apply_at(UiEvent::WorkAdded { count: 4 }, base);
    renderer.tick_at(base + Duration::from_secs(4));
    renderer.tick_at(base + Duration::from_secs(5));
    renderer.tick_at(base + Duration::from_secs(14));
    renderer.tick_at(base + Duration::from_secs(15));

    // Assert: milestones appear at 00:05 and 00:15 without ANSI or carriage returns.
    let chunks = captured.lock().clone();
    assert_eq!(chunks.len(), 2);
    assert!(chunks[0].starts_with("[00:05] Building [0/4]"));
    assert!(chunks[1].starts_with("[00:15] Building [0/4]"));
    assert!(
        chunks
            .iter()
            .all(|chunk| !chunk.contains('\r') && !chunk.contains('\x1b'))
    );
}

#[test]
fn render_agent_failure_bounds_lines_and_writes_full_log() {
    // Arrange: failing action with 80 lines of ANSI-colored stderr and a temporary repo dir.
    let dir = tempdir().unwrap();
    let stderr_lines: Vec<String> = (1..=80)
        .map(|idx| format!("\x1b[31mline {idx}\x1b[0m"))
        .collect();
    let failure = ActionFailure {
        target: "//:app".to_string(),
        category: "Compile".to_string(),
        identifier: "app.o".to_string(),
        command: vec!["cc".to_string(), "app.c".to_string()],
        exit_code: 1,
        stdout: String::new(),
        stderr: stderr_lines.join("\n"),
        duration_ms: 42,
    };
    let ctx = UiContext {
        mode: ResolvedUi::Agent,
        color: false,
        github_actions: false,
        term_width: 80,
    };

    // Act: format failure in Agent mode with repo root.
    let formatted = format_action_failure(&failure, ctx, Some(dir.path()));

    // Assert: head 15 + tail 25 lines are kept, ANSI stripped, and full log written.
    assert!(formatted.contains("line 1"));
    assert!(formatted.contains("line 15"));
    assert!(!formatted.contains("\nline 40\n"));
    assert!(formatted.contains("line 56"));
    assert!(formatted.contains("line 80"));
    assert!(!formatted.contains('\x1b'));
    assert!(formatted.contains("weld-out/logs/last-failure.log"));
    let saved = fs::read_to_string(dir.path().join("weld-out/logs/last-failure.log")).unwrap();
    assert!(saved.contains("line 40"));
}

#[test]
fn render_ci_github_actions_emits_error_and_groups_long_command() {
    // Arrange: failing action with a >200-char command in GitHub Actions CI mode.
    let long_cmd: Vec<String> = (0..40).map(|idx| format!("--flag-{idx}=value")).collect();
    let failure = ActionFailure {
        target: "//:app".to_string(),
        category: "Link".to_string(),
        identifier: "app".to_string(),
        command: long_cmd,
        exit_code: 2,
        stdout: String::new(),
        stderr: "undefined symbol: foo\nmore detail".to_string(),
        duration_ms: 100,
    };
    let ctx = UiContext {
        mode: ResolvedUi::Ci,
        color: false,
        github_actions: true,
        term_width: 80,
    };

    // Act: format failure in GitHub Actions CI mode.
    let formatted = format_action_failure(&failure, ctx, None);

    // Assert: emits ::group::Command for >200-char command and concise ::error annotation.
    assert!(formatted.contains("::group::Command\n"));
    assert!(formatted.contains("::endgroup::"));
    assert!(formatted.contains("::error title=//%3Aapp Link::exit 2: undefined symbol: foo"));
}

#[test]
fn render_stream_discipline_keeps_summaries_on_stderr_and_data_on_stdout() {
    // Arrange: quiet build with materialized output and aquery result.
    let build_out = CommandOutput {
        command: "build".to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: vec!["//:app".to_string()],
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        run_exit_code: None,
        stats: Stats {
            baseline_mode: "watcher_clean".to_string(),
            duration_ms: 12,
            ..Stats::default()
        },
    };
    let aquery_out = CommandOutput {
        command: "aquery".to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: Vec::new(),
        aquery_actions: vec![AqueryAction {
            owner: "//:app".to_string(),
            action_idx: 0,
            category: "Write".to_string(),
            identifier: "out.txt".to_string(),
            inputs: Vec::new(),
            outputs: vec!["out.txt".to_string()],
        }],
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        run_exit_code: None,
        stats: Stats::default(),
    };
    let quiet = UiContext {
        mode: ResolvedUi::Quiet,
        color: false,
        github_actions: false,
        term_width: 80,
    };
    let interactive = UiContext {
        mode: ResolvedUi::Interactive,
        color: false,
        github_actions: false,
        term_width: 80,
    };
    let (mut b_out, mut b_err, mut q_out, mut q_err, mut a_out, mut a_err) = (
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );

    // Act: render build in interactive & quiet modes and aquery in quiet mode.
    write_command_output(
        &build_out,
        interactive,
        false,
        false,
        None,
        &mut b_out,
        &mut b_err,
    );
    write_command_output(
        &build_out, quiet, false, false, None, &mut q_out, &mut q_err,
    );
    write_command_output(
        &aquery_out,
        quiet,
        false,
        false,
        None,
        &mut a_out,
        &mut a_err,
    );

    // Assert: build summary goes strictly to stderr, quiet build is silent, aquery goes to stdout.
    assert!(b_out.is_empty());
    assert_eq!(
        String::from_utf8(b_err).unwrap(),
        "Built 1 target in 12ms (up-to-date, watcher_clean)\n"
    );
    assert!(q_out.is_empty());
    assert!(q_err.is_empty());
    assert_eq!(
        String::from_utf8(a_out).unwrap(),
        "//:app #0 Write out.txt\n"
    );
    assert_eq!(aquery_out.targets.len(), 0);
    assert!(a_err.is_empty());
}

#[test]
fn persistence_watcher_and_state_flush_parse_flags() {
    // Arrange: command lines specifying --persistence, --watcher, and `state flush`.
    let build_cli = CliArgs::try_parse_from([
        "weld",
        "--persistence",
        "on-demand",
        "--watcher",
        "vcs",
        "build",
        "//:app",
    ])
    .unwrap();
    let flush_cli = CliArgs::try_parse_from(["weld", "state", "flush"]).unwrap();

    // Act: inspect parsed options and subcommand.
    let flush_ok = matches!(flush_cli.command, Command::State(StateCommand::Flush));

    // Assert: flags and subcommand map directly to expected enum variants.
    assert_eq!(build_cli.persistence, Some(PersistenceArg::OnDemand));
    assert_eq!(build_cli.watcher, Some(WatcherArg::Vcs));
    assert!(flush_ok);
}

#[test]
fn daemon_subcommands_and_no_daemon_flag_parse() {
    // Arrange: command lines for --no-daemon and daemon start/stop/status.
    let no_daemon_cli = CliArgs::try_parse_from(["weld", "--no-daemon", "build", "//:a"]).unwrap();
    let start_cli = CliArgs::try_parse_from(["weld", "daemon", "start"]).unwrap();
    let stop_cli = CliArgs::try_parse_from(["weld", "daemon", "stop"]).unwrap();
    let status_cli = CliArgs::try_parse_from(["weld", "daemon", "status"]).unwrap();

    // Act: inspect parsed variants and flags.
    let start_ok = matches!(start_cli.command, Command::Daemon(DaemonCommand::Start));
    let stop_ok = matches!(stop_cli.command, Command::Daemon(DaemonCommand::Stop));
    let status_ok = matches!(status_cli.command, Command::Daemon(DaemonCommand::Status));

    // Assert: --no-daemon and all daemon subcommands parse cleanly.
    assert!(no_daemon_cli.no_daemon);
    assert!(start_ok);
    assert!(stop_ok);
    assert!(status_ok);
}
