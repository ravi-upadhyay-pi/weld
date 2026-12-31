use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

/// Persisted SQLite graph schema version.
pub const SCHEMA_VERSION: u32 = 3;

/// Evaluation and action semantics version; bump when invalidating old snapshots.
pub const SEMANTICS_VERSION: u32 = 4;

/// A stable computation key persisted in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Key {
    SourceFile {
        path: String,
    },
    HostFile {
        path: String,
    },
    PackageDir {
        package: String,
    },
    RepoPackages,
    BzlModule {
        path: String,
    },
    BuildPackage {
        package: String,
    },
    TargetDecl {
        label: String,
    },
    TargetBuild {
        label: String,
    },
    TargetSubtarget {
        label: String,
        subtarget: String,
    },
    MapDiscover {
        label: String,
        map_name: String,
    },
    MapItem {
        label: String,
        map_name: String,
        item_id: String,
    },
}

impl Key {
    /// Returns the short type tag stored in SQLite for indexed queries.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SourceFile { .. } => "source_file",
            Self::HostFile { .. } => "host_file",
            Self::PackageDir { .. } => "package_dir",
            Self::RepoPackages => "repo_packages",
            Self::BzlModule { .. } => "bzl_module",
            Self::BuildPackage { .. } => "build_package",
            Self::TargetDecl { .. } => "target_decl",
            Self::TargetBuild { .. } => "target_build",
            Self::TargetSubtarget { .. } => "target_subtarget",
            Self::MapDiscover { .. } => "map_discover",
            Self::MapItem { .. } => "map_item",
        }
    }

    /// Encodes this key into a deterministic, escaped SQLite primary key string.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("key serialization is infallible")
    }

    /// Decodes a persisted SQLite key string back into a typed `Key`.
    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}

/// Validity state of a persisted computation node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Valid,
    Suspect,
    Failed,
}

impl NodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Suspect => "suspect",
            Self::Failed => "failed",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "valid" => Some(Self::Valid),
            "suspect" => Some(Self::Suspect),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Observed state of a single file path on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "entry", rename_all = "snake_case")]
pub enum FileObservation {
    Missing,
    File { sha256: String, executable: bool },
    Symlink { target: String },
    Directory,
}

/// Observed contents of a package directory (excluding ignored dirs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirObservation {
    pub exists: bool,
    pub has_build_file: bool,
    pub entries: Vec<DirEntryInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
}

/// A CAS-backed output artifact produced by a computation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
    pub executable: bool,
    pub producer_key: String,
}

/// Declared target rule definitions produced by `BUILD` evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum TargetDecl {
    ExportFile {
        label: String,
        src: String,
        executable: bool,
    },
    Filegroup {
        label: String,
        srcs: Vec<String>,
        deps: Vec<String>,
    },
    Alias {
        label: String,
        actual: String,
    },
    Genrule {
        label: String,
        srcs: Vec<String>,
        deps: Vec<String>,
        tools: Vec<String>,
        outs: Vec<String>,
        cmd: Vec<String>,
        env: BTreeMap<String, String>,
        executable: bool,
    },
    TestRule {
        label: String,
        tool: String,
        args: Vec<String>,
        srcs: Vec<String>,
        deps: Vec<String>,
        env: BTreeMap<String, String>,
    },
    MappedTestRule {
        label: String,
        discover_tool: String,
        discover_args: Vec<String>,
        run_tool: String,
        run_args: Vec<String>,
        srcs: Vec<String>,
        #[serde(default)]
        fingerprint_covered_srcs: Vec<String>,
        deps: Vec<String>,
        env: BTreeMap<String, String>,
        batch: bool,
        max_batch_size: usize,
    },
}

impl TargetDecl {
    pub fn label(&self) -> &str {
        match self {
            Self::ExportFile { label, .. }
            | Self::Filegroup { label, .. }
            | Self::Alias { label, .. }
            | Self::Genrule { label, .. }
            | Self::TestRule { label, .. }
            | Self::MappedTestRule { label, .. } => label,
        }
    }

    pub fn is_test(&self) -> bool {
        matches!(self, Self::TestRule { .. } | Self::MappedTestRule { .. })
    }
}

/// Build outputs and metadata produced by `TargetBuild`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBuildValue {
    pub label: String,
    pub is_test: bool,
    pub outputs: Vec<Artifact>,
    pub subtargets: BTreeMap<String, Vec<Artifact>>,
    pub run_executable: Option<Artifact>,
    pub map_name: Option<String>,
    pub action_digest: Option<String>,
    pub isolation: Option<String>,
}

/// Discovered test case descriptor emitted by a `mapped_test_rule` discovery action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseSpec {
    pub id: String,
    pub fingerprint: String,
    #[serde(default)]
    pub inputs: Vec<String>,
}

/// Output of `Key::MapDiscover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapDiscoverValue {
    pub cases: BTreeMap<String, TestCaseSpec>,
    pub manifest_digest: String,
}

/// Outcome status for a test case or single test target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Pass,
    Fail,
}

/// Per-case or per-target test verdict stored for reuse (only passes are reused across runs).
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

/// Typed value stored for every computation key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "value_kind", rename_all = "snake_case")]
pub enum Value {
    SourceFile(FileObservation),
    PackageDir(DirObservation),
    RepoPackages {
        packages: Vec<String>,
    },
    BzlModule {
        content_sha256: String,
        loaded_bzl: Vec<String>,
        transitive_sha256: String,
    },
    BuildPackage {
        package: String,
        targets: BTreeMap<String, TargetDecl>,
        loaded_bzl: Vec<String>,
    },
    TargetDecl(TargetDecl),
    TargetBuild(TargetBuildValue),
    TargetSubtarget {
        artifacts: Vec<Artifact>,
    },
    MapDiscover(MapDiscoverValue),
    MapItem(TestVerdict),
}

impl Value {
    /// Compares two values by observable semantics, ignoring run-local metadata.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::TargetBuild(a), Self::TargetBuild(b)) => {
                a.label == b.label
                    && a.is_test == b.is_test
                    && artifacts_semantic_eq(&a.outputs, &b.outputs)
                    && subtargets_semantic_eq(&a.subtargets, &b.subtargets)
                    && opt_artifact_semantic_eq(
                        a.run_executable.as_ref(),
                        b.run_executable.as_ref(),
                    )
                    && a.map_name == b.map_name
            }
            (Self::TargetSubtarget { artifacts: a }, Self::TargetSubtarget { artifacts: b }) => {
                artifacts_semantic_eq(a, b)
            }
            (Self::MapItem(a), Self::MapItem(b)) => {
                a.id == b.id
                    && a.outcome == b.outcome
                    && a.input_digest == b.input_digest
                    && a.diagnostics == b.diagnostics
                    && a.stdout == b.stdout
                    && a.stderr == b.stderr
            }
            _ => self == other,
        }
    }
}

fn artifact_semantic_eq(a: &Artifact, b: &Artifact) -> bool {
    a.rel_path == b.rel_path
        && a.sha256 == b.sha256
        && a.size == b.size
        && a.executable == b.executable
}

fn artifacts_semantic_eq(a: &[Artifact], b: &[Artifact]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| artifact_semantic_eq(x, y))
}

fn opt_artifact_semantic_eq(a: Option<&Artifact>, b: Option<&Artifact>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => artifact_semantic_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

fn subtargets_semantic_eq(
    a: &BTreeMap<String, Vec<Artifact>>,
    b: &BTreeMap<String, Vec<Artifact>>,
) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((ak, av), (bk, bv))| ak == bk && artifacts_semantic_eq(av, bv))
}

/// Stored graph record including value revision and validity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRecord {
    pub key: String,
    pub kind: String,
    pub state: NodeState,
    pub value_rev: u64,
    pub value: Option<Value>,
    pub error: Option<String>,
    pub updated_run_id: u64,
}

/// Ordered forward edge from a consumer node to a dependency node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub dep_key: String,
    pub ordinal: usize,
    pub observed_rev: u64,
}

/// Persisted repository baseline used for Git delta and safe rehash fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub repo_root: String,
    pub git_head: Option<String>,
    pub is_shallow: bool,
    pub dirty_paths: BTreeSet<String>,
    pub untracked_paths: BTreeSet<String>,
    pub ignored_inputs: BTreeSet<String>,
    #[serde(default)]
    pub ignore_rules_digest: Option<String>,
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
    pub map_items_executed: u64,
    pub map_items_reused: u64,
    pub map_items_failed: u64,
    pub map_batches_executed: u64,
    pub cas_evictions_recovered: u64,
    pub artifacts_materialized: u64,
    pub checkpoint_written: bool,
    pub duration_ms: u64,
}

/// Top-level JSON output emitted when `--json` is requested.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub command: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub materialized: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_reports: Vec<TargetTestReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_exit_code: Option<i32>,
    pub stats: Stats,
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

#[cfg(test)]
#[path = "../tests/unit_model.rs"]
mod tests;
