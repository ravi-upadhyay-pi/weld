use std::path::PathBuf;

use clap::Parser;
use clap::Subcommand;

/// Build and test Starlark targets using a persistent local graph.
#[derive(Debug, Parser)]
#[command(
    name = "weld",
    after_help = "Targets: //:app, //pkg:name, :local, //pkg/..., //..."
)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Command,
    /// Use this repository instead of searching from the working directory.
    #[arg(long = "repo", global = true, value_name = "DIR")]
    pub repo_override: Option<PathBuf>,
    /// Print a machine-readable result on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Write incremental build counters to a separate file.
    #[arg(long, global = true, value_name = "FILE")]
    pub stats_json: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Materialize the requested outputs without running tests.
    Build {
        #[arg(required = true, value_name = "TARGET")]
        targets: Vec<String>,
    },
    /// Run the selected tests and report cached and fresh results.
    Test {
        #[arg(required = true, value_name = "TARGET")]
        targets: Vec<String>,
        /// Select an exact case ID in a mapped test target.
        #[arg(long = "case", value_name = "ID")]
        case_filter: Option<String>,
        /// Ignore previously passing test results.
        #[arg(long)]
        rerun: bool,
    },
    /// Transfer a graph checkpoint separately from artifact storage.
    #[command(subcommand)]
    State(StateCommand),
    /// Build and run an executable. Pass arguments after `--`.
    Run {
        target: String,
        #[arg(last = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum StateCommand {
    /// Export a consistent checkpoint to a new file.
    Save { file: PathBuf },
    /// Seed an empty checkout from a trusted checkpoint.
    Restore { file: PathBuf },
}

#[cfg(test)]
#[path = "../tests/unit_cli.rs"]
mod tests;
