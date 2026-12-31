use super::*;

#[test]
fn test_exact_case_preserves_rerun_and_json() {
    // Arrange: mix a global flag with test options.
    let args = [
        "weld", "test", "//:fl3", "--case", "tst1", "--rerun", "--json",
    ];

    // Act: parse the command without opening a repository.
    let cli = CliArgs::try_parse_from(args).unwrap();

    // Assert: only the requested case should bypass verdict reuse.
    assert!(cli.json);
    let Command::Test {
        targets,
        case_filter,
        rerun,
    } = cli.command
    else {
        panic!()
    };
    assert_eq!(targets, ["//:fl3"]);
    assert_eq!(case_filter.as_deref(), Some("tst1"));
    assert!(rerun);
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
        panic!()
    };
    assert_eq!(target, "//:app");
    assert_eq!(args, ["--json", "value"]);
}

#[test]
fn build_without_target_returns_usage_error() {
    // Arrange: no implicit whole-repository build.
    let args = ["weld", "build"];

    // Act: parse the incomplete command.
    let error = CliArgs::try_parse_from(args).unwrap_err();

    // Assert: the user needs to specify a target.
    assert_eq!(
        error.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
}
