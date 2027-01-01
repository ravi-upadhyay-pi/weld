use std::error::Error;
use std::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Outcome status for a test case or single test target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Pass,
    Fail,
}

/// Persisted verdict for a test case or target (only passes are reused across runs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestVerdict {
    pub id: String,
    pub outcome: TestOutcome,
    pub input_digest: String,
    #[serde(default)]
    pub diagnostics: String,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub origin_run_id: u64,
}

/// Structured report entry for a single test case execution or cache hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestCaseReport {
    pub id: String,
    pub outcome: TestOutcome,
    pub cached: bool,
    pub diagnostics: String,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub origin_run_id: u64,
}

/// Aggregated report for one requested test target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetTestReport {
    pub label: String,
    pub passed: bool,
    pub cases: Vec<TestCaseReport>,
}

/// Materialized output summary emitted for a built target or subtarget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltOutput {
    pub label: String,
    pub path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub executable: bool,
    pub is_dir: bool,
}

/// Structured details captured when a `Run` action exits non-zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionFailure {
    pub target: String,
    pub category: String,
    pub identifier: String,
    pub command: Vec<String>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

impl fmt::Display for ActionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "target '{}' action '{}' ({}) failed (exit {})",
            self.target, self.category, self.identifier, self.exit_code
        )?;
        let stderr = self.stderr.trim();
        let stdout = self.stdout.trim();
        if !stderr.is_empty() || !stdout.is_empty() {
            write!(f, ":")?;
        }
        if !stderr.is_empty() {
            write!(f, "\nstderr:\n{stderr}")?;
        }
        if !stdout.is_empty() {
            write!(f, "\nstdout:\n{stdout}")?;
        }
        Ok(())
    }
}

impl Error for ActionFailure {}

/// Structured action entry emitted by `weld aquery --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AqueryAction {
    pub owner: String,
    pub action_idx: u32,
    pub category: String,
    pub identifier: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

/// Structured execution statistics emitted via `--json` or `--stats-json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Stats {
    pub schema_version: u32,
    pub semantics_version: u32,
    pub run_id: u64,
    pub cold_start: bool,
    pub baseline_mode: String,
    pub nodes_read: u64,
    pub nodes_written: u64,
    pub nodes_marked_suspect: u64,
    pub forward_edges_read: u64,
    pub reverse_edges_read: u64,
    pub files_hashed: u64,
    pub git_delta_paths: u64,
    pub dirty_rechecked_paths: u64,
    pub starlark_build_evals: u64,
    pub starlark_bzl_evals: u64,
    pub targets_analyzed: u64,
    pub targets_skipped_clean: u64,
    pub targets_early_cutoff: u64,
    pub actions_executed: u64,
    pub action_cache_lookups: u64,
    pub action_cache_hits: u64,
    #[serde(default)]
    pub action_cache_local_hits: u64,
    #[serde(default)]
    pub action_cache_remote_hits: u64,
    pub map_items_executed: u64,
    pub map_items_reused: u64,
    pub map_items_failed: u64,
    pub map_batches_executed: u64,
    pub cas_evictions_recovered: u64,
    pub artifacts_materialized: u64,
    pub checkpoint_written: bool,
    pub duration_ms: u64,
}

/// Reclaimed entry and byte counts emitted by `weld clean --stale`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanReport {
    pub entries_removed: u64,
    pub bytes_removed: u64,
}

/// Top-level JSON response emitted when `--json` is requested.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub command: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ActionFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aquery_actions: Vec<AqueryAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub materialized: Vec<BuiltOutput>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_reports: Vec<TargetTestReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_report: Option<CleanReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_exit_code: Option<i32>,
    pub stats: Stats,
}

impl TestVerdict {
    /// Compares observable verdict fields, ignoring run duration and origin run ID.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.outcome == other.outcome
            && self.input_digest == other.input_digest
            && self.diagnostics == other.diagnostics
            && self.stdout == other.stdout
            && self.stderr == other.stderr
    }
}
