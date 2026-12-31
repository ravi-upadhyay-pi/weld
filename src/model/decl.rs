use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::model::action::ActionResultValue;
use crate::model::action::ActionSpec;
use crate::model::action::DynamicSpec;
use crate::model::action::MapSpec;
use crate::model::artifact::ArtifactValue;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;
use crate::model::label::TargetPattern;
use crate::model::label::normalize_package;
use crate::model::label::split_repo_prefix;
use crate::model::provider::ProviderMap;
use crate::model::report::TestVerdict;

/// Canonical identifier for a Starlark rule definition.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RuleId {
    pub repo: RepoId,
    pub bzl_path: String,
    pub name: String,
}

/// Conditional attribute selector expression (`select({...})`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectExpr {
    pub branches: Vec<(String, RawAttrValue)>,
}

/// Unresolved rule attribute value preserved across loading and configuration phases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
pub enum RawAttrValue {
    None,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<RawAttrValue>),
    Dict(BTreeMap<String, RawAttrValue>),
    Select(SelectExpr),
    Concat(Vec<RawAttrValue>),
}

/// Visibility specification attached to a declared target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "patterns", rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Private,
    Patterns(Vec<String>),
}

/// Target declaration emitted during `BUILD` package evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDecl {
    pub label: CanonicalLabel,
    pub rule: RuleId,
    pub is_test: bool,
    pub is_toolchain: bool,
    pub visibility: Visibility,
    pub target_compatible_with: Option<RawAttrValue>,
    #[serde(default)]
    pub exec_compatible_with: Option<RawAttrValue>,
    pub attrs: BTreeMap<String, RawAttrValue>,
}

/// Output produced by analyzing a configured target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisResult {
    pub providers: ProviderMap,
    pub actions: Vec<ActionSpec>,
    pub maps: Vec<MapSpec>,
    pub dynamics: Vec<DynamicSpec>,
    pub incompatible: bool,
    #[serde(default)]
    pub has_transitive_validations: bool,
}

/// Validity state of a persisted computation node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Valid,
    Suspect,
    Failed,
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

/// Observed contents of a package directory excluding ignored entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirObservation {
    pub exists: bool,
    pub has_build_file: bool,
    pub entries: Vec<DirEntryInfo>,
}

/// Single entry inside a `DirObservation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
}

/// Discovered item descriptor emitted by a `MapSpec` discovery action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseSpec {
    pub id: String,
    pub fingerprint: String,
    #[serde(default)]
    pub inputs: Vec<String>,
}

/// Stored output of `Key::MapDiscover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapDiscoverValue {
    pub cases: BTreeMap<String, TestCaseSpec>,
    pub manifest_digest: String,
}

/// Typed value persisted for each computation node in `GraphStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "value_kind", rename_all = "snake_case")]
pub enum Value {
    SourceFile(FileObservation),
    HostFile(FileObservation),
    PackageDir(DirObservation),
    RepoPackages {
        packages: Vec<String>,
    },
    ConfigValue {
        value: Option<String>,
    },
    BzlModule {
        content_sha256: String,
        loaded_bzl: Vec<(RepoId, String)>,
        transitive_sha256: String,
    },
    BuildPackage {
        repo: RepoId,
        pkg: String,
        targets: BTreeMap<String, TargetDecl>,
        loaded_bzl: Vec<(RepoId, String)>,
    },
    TargetDecl(TargetDecl),
    TargetAnalysis(AnalysisResult),
    ActionExec(ActionResultValue),
    ArtifactProjection(ArtifactValue),
    MapDiscover(MapDiscoverValue),
    MapItem(TestVerdict),
    DynamicPlan {
        actions: Vec<ActionSpec>,
    },
}

/// Stored graph record including revision and validity state.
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

/// Persisted repository baseline used for delta tracking and fallback verification.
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
    #[serde(default)]
    pub checkout_rev: Option<String>,
}

impl Visibility {
    /// Validates all visibility patterns against `owner_repo`.
    pub fn validate(&self, owner_repo: &RepoId) -> Result<()> {
        let Self::Patterns(patterns) = self else {
            return Ok(());
        };
        for pattern in patterns {
            parse_visibility_rule(pattern, owner_repo)?;
        }
        Ok(())
    }

    /// Returns true if target `from` is allowed to depend on target `owner`.
    pub fn is_visible_to(&self, from: &CanonicalLabel, owner: &CanonicalLabel) -> bool {
        if from.repo == owner.repo && from.package == owner.package {
            return true;
        }
        match self {
            Self::Public => true,
            Self::Private => false,
            Self::Patterns(patterns) => patterns
                .iter()
                .any(|pattern| pattern_matches(pattern, from, owner)),
        }
    }
}

impl NodeState {
    /// Returns the persisted string representation of this state.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Suspect => "suspect",
            Self::Failed => "failed",
        }
    }

    /// Parses a persisted state string back into a `NodeState`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "valid" => Some(Self::Valid),
            "suspect" => Some(Self::Suspect),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

impl Value {
    /// Compares observable semantics, ignoring run-local metadata such as timing or action digest.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ActionExec(left), Self::ActionExec(right)) => left.semantic_eq(right),
            (Self::ArtifactProjection(left), Self::ArtifactProjection(right)) => {
                left.semantic_eq(right)
            }
            (Self::MapItem(left), Self::MapItem(right)) => left.semantic_eq(right),
            _ => self == other,
        }
    }
}

enum VisibilityRule {
    Public,
    Pattern(TargetPattern),
}

fn parse_visibility_rule(raw: &str, owner_repo: &RepoId) -> Result<VisibilityRule> {
    let trimmed = raw.trim();
    if trimmed == "PUBLIC" {
        return Ok(VisibilityRule::Public);
    }
    let (repo, rest) = split_repo_prefix(trimmed, owner_repo)?;
    if !rest.is_empty() && !rest.contains(':') && rest != "..." && !rest.ends_with("/...") {
        return Ok(VisibilityRule::Pattern(TargetPattern::Package(
            repo,
            normalize_package(rest)?,
        )));
    }
    let parsed = TargetPattern::parse(trimmed, owner_repo, "")?;
    if matches!(&parsed, TargetPattern::Single(label) if label.subtarget.is_some()) {
        bail!("visibility pattern cannot contain a subtarget: '{trimmed}'");
    }
    Ok(VisibilityRule::Pattern(parsed))
}

fn pattern_matches(raw: &str, from: &CanonicalLabel, owner: &CanonicalLabel) -> bool {
    let Ok(rule) = parse_visibility_rule(raw, &owner.repo) else {
        return false;
    };
    match rule {
        VisibilityRule::Public => true,
        VisibilityRule::Pattern(TargetPattern::Recursive(repo, prefix)) => {
            from.repo == repo
                && (prefix.is_empty()
                    || from.package == prefix
                    || from
                        .package
                        .strip_prefix(&prefix)
                        .is_some_and(|tail| tail.starts_with('/')))
        }
        VisibilityRule::Pattern(TargetPattern::Package(repo, pkg)) => {
            from.repo == repo && from.package == pkg
        }
        VisibilityRule::Pattern(TargetPattern::Single(label)) => label.target == *from,
    }
}
