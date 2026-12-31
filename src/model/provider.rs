use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use serde::Deserialize;
use serde::Serialize;

use crate::model::artifact::ArtifactId;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;

pub const BUILTIN_DEFAULT_INFO: &str = "DefaultInfo";
pub const BUILTIN_RUN_INFO: &str = "RunInfo";
pub const BUILTIN_TEST_INFO: &str = "TestInfo";
pub const BUILTIN_VALIDATION_INFO: &str = "ValidationInfo";
pub const BUILTIN_CONSTRAINT_SETTING_INFO: &str = "ConstraintSettingInfo";
pub const BUILTIN_CONSTRAINT_VALUE_INFO: &str = "ConstraintValueInfo";
pub const BUILTIN_PLATFORM_INFO: &str = "PlatformInfo";
pub const BUILTIN_CONFIG_SETTING_INFO: &str = "ConfigSettingInfo";

/// Canonical identity of a builtin or Starlark-defined provider.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CanonicalProviderId {
    pub repo: RepoId,
    pub bzl_path: String,
    pub name: String,
}

/// Traversal order supported when linearizing a `TSetNode` DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraversalOrder {
    Preorder,
    Postorder,
    Topological,
    Bfs,
}

/// Serializable recursive value stored inside provider fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
pub enum ProviderValue {
    None,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<ProviderValue>),
    Dict(BTreeMap<String, ProviderValue>),
    Struct(BTreeMap<String, ProviderValue>),
    Artifact(ArtifactId),
    Label(CanonicalLabel),
    CmdArgs(CmdArgsSpec),
    TSet(TSetNode),
    Provider {
        id: CanonicalProviderId,
        fields: BTreeMap<String, ProviderValue>,
    },
}

/// Map from canonical provider identity to its field values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMap(pub BTreeMap<CanonicalProviderId, BTreeMap<String, ProviderValue>>);

/// DAG node representing a transitive set with optional projections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSetNode {
    pub id: String,
    pub value: Option<Box<ProviderValue>>,
    pub children: Vec<TSetNode>,
    pub args_projections: BTreeMap<String, CmdArgsSpec>,
    pub json_projections: BTreeMap<String, serde_json::Value>,
}

/// Declarative command-line argument specification evaluated at action execution time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmdArgsSpec {
    pub parts: Vec<CmdArgPart>,
    pub hidden: Vec<ArtifactId>,
    pub delimiter: Option<String>,
    pub format: Option<String>,
    pub prepend: Option<String>,
    pub relative_to: Option<String>,
    pub absolute: bool,
}

/// Single element within a `CmdArgsSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "val", rename_all = "snake_case")]
pub enum CmdArgPart {
    Literal(String),
    Artifact(ArtifactId),
    Output(ArtifactId),
    Nested(CmdArgsSpec),
}

impl CanonicalProviderId {
    /// Builds the identifier for a built-in provider.
    pub fn builtin(name: &str) -> Self {
        Self {
            repo: RepoId::root(),
            bzl_path: String::new(),
            name: name.to_string(),
        }
    }

    pub fn default_info() -> Self {
        Self::builtin(BUILTIN_DEFAULT_INFO)
    }

    pub fn run_info() -> Self {
        Self::builtin(BUILTIN_RUN_INFO)
    }

    pub fn test_info() -> Self {
        Self::builtin(BUILTIN_TEST_INFO)
    }

    pub fn validation_info() -> Self {
        Self::builtin(BUILTIN_VALIDATION_INFO)
    }

    pub fn constraint_setting_info() -> Self {
        Self::builtin(BUILTIN_CONSTRAINT_SETTING_INFO)
    }

    pub fn constraint_value_info() -> Self {
        Self::builtin(BUILTIN_CONSTRAINT_VALUE_INFO)
    }

    pub fn platform_info() -> Self {
        Self::builtin(BUILTIN_PLATFORM_INFO)
    }

    pub fn config_setting_info() -> Self {
        Self::builtin(BUILTIN_CONFIG_SETTING_INFO)
    }
}

impl Display for CanonicalProviderId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if self.bzl_path.is_empty() {
            return write!(formatter, "builtin:{}", self.name);
        }
        write!(formatter, "{}//{}:{}", self.repo, self.bzl_path, self.name)
    }
}

impl ProviderMap {
    /// Creates an empty provider map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a provider entry by canonical ID.
    pub fn insert(&mut self, id: CanonicalProviderId, fields: BTreeMap<String, ProviderValue>) {
        self.0.insert(id, fields);
    }

    /// Looks up a provider's field map by canonical ID.
    pub fn get(&self, id: &CanonicalProviderId) -> Option<&BTreeMap<String, ProviderValue>> {
        self.0.get(id)
    }

    /// Returns true if a provider with `id` is present.
    pub fn contains(&self, id: &CanonicalProviderId) -> bool {
        self.0.contains_key(id)
    }

    /// Iterates over all `(provider_id, fields)` pairs in canonical order.
    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&CanonicalProviderId, &BTreeMap<String, ProviderValue>)> {
        self.0.iter()
    }
}

impl TSetNode {
    /// Linearizes the DAG deduplicated by `id`.
    /// `Topological` emits parents before children (reverse postorder).
    pub fn traverse(&self, order: TraversalOrder) -> Vec<&TSetNode> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        match order {
            TraversalOrder::Preorder => visit_preorder(self, &mut visited, &mut out),
            TraversalOrder::Postorder => visit_postorder(self, &mut visited, &mut out),
            TraversalOrder::Topological => {
                visit_postorder(self, &mut visited, &mut out);
                out.reverse();
            }
            TraversalOrder::Bfs => visit_bfs(self, &mut visited, &mut out),
        }
        out
    }
}

fn visit_preorder<'a>(
    node: &'a TSetNode,
    visited: &mut HashSet<&'a str>,
    out: &mut Vec<&'a TSetNode>,
) {
    if !visited.insert(node.id.as_str()) {
        return;
    }
    out.push(node);
    for child in &node.children {
        visit_preorder(child, visited, out);
    }
}

fn visit_postorder<'a>(
    node: &'a TSetNode,
    visited: &mut HashSet<&'a str>,
    out: &mut Vec<&'a TSetNode>,
) {
    if !visited.insert(node.id.as_str()) {
        return;
    }
    for child in &node.children {
        visit_postorder(child, visited, out);
    }
    out.push(node);
}

fn visit_bfs<'a>(root: &'a TSetNode, visited: &mut HashSet<&'a str>, out: &mut Vec<&'a TSetNode>) {
    let mut queue = VecDeque::new();
    if visited.insert(root.id.as_str()) {
        queue.push_back(root);
    }
    while let Some(node) = queue.pop_front() {
        out.push(node);
        for child in &node.children {
            if visited.insert(child.id.as_str()) {
                queue.push_back(child);
            }
        }
    }
}
