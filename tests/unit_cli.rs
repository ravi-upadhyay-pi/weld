use super::Command;
use super::parse_args;

#[test]
fn parseArgs_testWithCaseAndRerun_extractsFlags() {
    // Arrange: CLI arguments for targeted test rerun with JSON output.
    let args = vec![
        "test".to_string(),
        "//:fl3".to_string(),
        "--case".to_string(),
        "tst1".to_string(),
        "--rerun".to_string(),
        "--json".to_string(),
    ];

    // Act: parse CLI arguments.
    let parsed = parse_args(&args).unwrap();

    // Assert: flags and target are extracted accurately.
    assert!(parsed.json);
    match parsed.command {
        Command::Test {
            targets,
            case_filter,
            rerun,
        } => {
            assert_eq!(targets, vec!["//:fl3"]);
            assert_eq!(case_filter.as_deref(), Some("tst1"));
            assert!(rerun);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn parseArgs_runWithPassthroughArgs_preservesTrailingArgs() {
    // Arrange: run invocation with separator before program arguments.
    let args = vec![
        "run".to_string(),
        "//:app".to_string(),
        "--".to_string(),
        "--flag".to_string(),
        "val".to_string(),
    ];

    // Act: parse CLI arguments.
    let parsed = parse_args(&args).unwrap();

    // Assert: passthrough arguments are preserved verbatim.
    match parsed.command {
        Command::Run { target, args } => {
            assert_eq!(target, "//:app");
            assert_eq!(args, vec!["--flag", "val"]);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn parseArgs_unknownSubcommand_returnsError() {
    // Arrange: unsupported subcommand name.
    let args = vec!["uquery".to_string(), "//...".to_string()];

    // Act: parse CLI arguments.
    let result = parse_args(&args);

    // Assert: deferred commands are rejected cleanly.
    assert!(result.is_err());
}
