use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::model::action::ActionResultValue;
use crate::model::action::ActionSpec;
use crate::model::action::DynamicSpec;
use crate::model::action::MapSpec;
use crate::model::artifact::ArtifactValue;
use crate::model::key::KeyKind;
use crate::model::label::CanonicalLabel;
use crate::model::label::LabelRef;
use crate::model::label::RepoId;
use crate::model::label::TargetPattern;
use crate::model::label::normalize_package;
use crate::model::label::package_matches_prefix;
use crate::model::label::parse_repo_pattern;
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
    pub has_transitive_validations: bool,
}

/// Validity state of a persisted computation node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum NodeState {
    Valid = 0,
    Suspect = 1,
    Failed = 2,
}

/// Observed state of a single file path on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        export_digests: BTreeMap<String, String>,
    },
    BzlExport(String),
    RepoToolchains(Vec<CanonicalLabel>),
    RepoAlias(Option<RepoId>),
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

/// Stored graph record including revision, validity state, and shared immutable value.
#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub key: Vec<u8>,
    pub kind: KeyKind,
    pub state: NodeState,
    pub value_rev: u64,
    pub value: Option<Arc<Value>>,
    pub error: Option<String>,
    pub updated_run_id: u64,
}

/// Ordered forward edge from a consumer node to a dependency node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub dep_key: Vec<u8>,
    pub ordinal: usize,
    pub observed_rev: u64,
}

/// Persisted repository baseline used for delta tracking and fallback verification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub repo_root: PathBuf,
    pub checkout_rev: Option<String>,
    pub vcs_kind: String,
    pub vcs_state: Vec<u8>,
}

impl AnalysisResult {
    /// Appends every `TSet` root ID referenced by providers, actions, maps, or dynamic captures.
    pub fn collect_tset_ids(&self, out: &mut Vec<String>) {
        for fields in self.providers.0.values() {
            for field_val in fields.values() {
                field_val.collect_tset_ids(out);
            }
        }
        for action in &self.actions {
            action.kind.collect_tset_ids(out);
        }
        for map in &self.maps {
            map.discover_cmd.collect_tset_ids(out);
            map.run_cmd.collect_tset_ids(out);
            for env_spec in map.env.values() {
                env_spec.collect_tset_ids(out);
            }
        }
        for dynamic in &self.dynamics {
            for captured in dynamic.captured_args.values() {
                captured.collect_tset_ids(out);
            }
        }
    }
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
    /// Returns the persisted SQLite integer representation of this state.
    pub fn as_i64(self) -> i64 {
        self as i64
    }

    /// Parses a persisted SQLite integer state back into a `NodeState`.
    pub fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::Valid),
            1 => Some(Self::Suspect),
            2 => Some(Self::Failed),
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
    if let Some(pattern) = parse_repo_pattern(trimmed, repo.clone(), rest)? {
        return Ok(VisibilityRule::Pattern(pattern));
    }
    if !rest.is_empty() && !rest.contains(':') {
        return Ok(VisibilityRule::Pattern(TargetPattern::Package(
            repo,
            normalize_package(rest)?,
        )));
    }
    let label = LabelRef::parse(trimmed, owner_repo, "")?;
    if label.subtarget.is_some() {
        bail!("visibility pattern cannot contain a subtarget: '{trimmed}'");
    }
    Ok(VisibilityRule::Pattern(TargetPattern::Single(label)))
}

fn pattern_matches(raw: &str, from: &CanonicalLabel, owner: &CanonicalLabel) -> bool {
    let Ok(rule) = parse_visibility_rule(raw, &owner.repo) else {
        return false;
    };
    match rule {
        VisibilityRule::Public => true,
        VisibilityRule::Pattern(TargetPattern::Recursive(repo, prefix)) => {
            from.repo == repo && package_matches_prefix(&from.package, &prefix)
        }
        VisibilityRule::Pattern(TargetPattern::Package(repo, pkg)) => {
            from.repo == repo && from.package == pkg
        }
        VisibilityRule::Pattern(TargetPattern::Single(label)) => label.target == *from,
    }
}
