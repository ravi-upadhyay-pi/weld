use std::path::PathBuf;

use anyhow::Result;
use anyhow::bail;

/// Parsed CLI invocation for Weld.
#[derive(Debug, Clone)]
pub struct CliArgs {
    pub command: Command,
    pub repo_override: Option<PathBuf>,
    pub json: bool,
    pub stats_json: Option<PathBuf>,
}

/// Supported Weld subcommands.
#[derive(Debug, Clone)]
pub enum Command {
    Build {
        targets: Vec<String>,
    },
    Test {
        targets: Vec<String>,
        case_filter: Option<String>,
        rerun: bool,
    },
    Run {
        target: String,
        args: Vec<String>,
    },
}

/// Parses raw process arguments (excluding argv[0]).
pub fn parse_args(raw_args: &[String]) -> Result<CliArgs> {
    if raw_args.is_empty() {
        bail!("missing subcommand (expected build, test, or run)");
    }
    let subcommand = raw_args[0].as_str();
    let mut index = 1usize;
    let mut repo_override = None;
    let mut json = false;
    let mut stats_json = None;
    let mut positionals = Vec::new();
    let mut passthrough = Vec::new();
    let mut case_filter = None;
    let mut rerun = false;
    while index < raw_args.len() {
        let arg = &raw_args[index];
        if arg == "--" {
            passthrough.extend(raw_args[index + 1..].iter().cloned());
            break;
        }
        match arg.as_str() {
            "--repo" => {
                repo_override = Some(PathBuf::from(next_value(raw_args, &mut index, "--repo")?));
            }
            "--json" => json = true,
            "--stats-json" => {
                stats_json = Some(PathBuf::from(next_value(
                    raw_args,
                    &mut index,
                    "--stats-json",
                )?));
            }
            "--case" if subcommand == "test" => {
                case_filter = Some(next_value(raw_args, &mut index, "--case")?);
            }
            "--rerun" if subcommand == "test" => rerun = true,
            other if other.starts_with('-') => {
                bail!("unknown flag '{other}' for command '{subcommand}'");
            }
            other => positionals.push(other.to_string()),
        }
        index += 1;
    }
    let command = match subcommand {
        "build" => {
            if positionals.is_empty() {
                bail!("build requires at least one target");
            }
            Command::Build {
                targets: positionals,
            }
        }
        "test" => {
            if positionals.is_empty() {
                bail!("test requires at least one target");
            }
            Command::Test {
                targets: positionals,
                case_filter,
                rerun,
            }
        }
        "run" => {
            if positionals.len() != 1 {
                bail!("run requires exactly one target");
            }
            Command::Run {
                target: positionals.remove(0),
                args: passthrough,
            }
        }
        other => bail!("unknown subcommand '{other}' (expected build, test, or run)"),
    };
    Ok(CliArgs {
        command,
        repo_override,
        json,
        stats_json,
    })
}

fn next_value(raw_args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    raw_args
        .get(*index)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing value for {flag}"))
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "../tests/unit_cli.rs"]
mod tests;
