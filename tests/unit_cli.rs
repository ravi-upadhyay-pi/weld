use std::path::Path;

use clap::Parser;
use clap::error::ErrorKind;

use super::*;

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
    } = cli.command
    else {
        panic!("expected Test command");
    };
    assert_eq!(targets, ["//:fl3"]);
    assert_eq!(case_filter.as_deref(), Some("tst1"));
    assert_eq!(filter.as_deref(), Some("tst"));
    assert!(rerun);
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
    } = cli.command
    else {
        panic!("expected Build command");
    };
    assert_eq!(targets, ["//..."]);
    assert!(show_outputs);
    assert!(out.is_none());
}

#[test]
fn run_after_separator_passes_flags_verbatim() {
    // Arrange: the program accepts a flag that Weld also recognizes.
    let args = ["weld", "run", "//:app", "--", "--json", "value"];

    // Act: parse the separator and program arguments.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: the program owns every token after the separator.
    assert!(!cli.json);
    let Command::Run { target, args } = cli.command else {
        panic!("expected Run command");
    };
    assert_eq!(target, "//:app");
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
    let is_clean = matches!(clean_cli.command, Command::Clean);
    let is_lock = matches!(lock_cli.command, Command::Lock);

    // Assert: all three subcommands map to their exact variants.
    assert!(is_query);
    assert!(is_clean);
    assert!(is_lock);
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
fn progress_flag_parses_auto_plain_and_none() {
    // Arrange: command lines with default, plain, and none progress modes.
    let default_args = ["weld", "build", "//:app"];
    let plain_args = ["weld", "--progress", "plain", "build", "//:app"];
    let none_args = ["weld", "--progress", "none", "build", "//:app"];

    // Act: parse each invocation.
    let default_cli = CliArgs::try_parse_from(default_args).unwrap();
    let plain_cli = CliArgs::try_parse_from(plain_args).unwrap();
    let none_cli = CliArgs::try_parse_from(none_args).unwrap();

    // Assert: progress mode matches each explicit or default flag.
    assert_eq!(default_cli.progress, ProgressMode::Auto);
    assert_eq!(plain_cli.progress, ProgressMode::Plain);
    assert_eq!(none_cli.progress, ProgressMode::None);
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
