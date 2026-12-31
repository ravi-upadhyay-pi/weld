use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value as JsonValue;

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

/// Traversal order supported when linearizing a `TSet` DAG.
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
    Label {
        label: CanonicalLabel,
        #[serde(default)]
        sub_target: Option<String>,
        #[serde(default)]
        repo_display: String,
    },
    CmdArgs(CmdArgsSpec),
    TSet(TSet),
    Provider {
        id: CanonicalProviderId,
        fields: BTreeMap<String, ProviderValue>,
    },
}

/// Map from canonical provider identity to its field values.
/// Serializes as a deterministic list of `(id, fields)` pairs because `serde_json` requires string object keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderMap(pub BTreeMap<CanonicalProviderId, BTreeMap<String, ProviderValue>>);

impl Serialize for ProviderMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let entries: Vec<(&CanonicalProviderId, &BTreeMap<String, ProviderValue>)> =
            self.0.iter().collect();
        entries.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProviderMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<(CanonicalProviderId, BTreeMap<String, ProviderValue>)>::deserialize(
            deserializer,
        )?;
        Ok(Self(entries.into_iter().collect()))
    }
}

/// Deduplicated transitive set DAG keyed by node ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSet {
    pub root_id: String,
    pub nodes: BTreeMap<String, TSetNode>,
}

/// Single DAG node inside a `TSet`, referencing transitive deps by node ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSetNode {
    pub value: Option<Box<ProviderValue>>,
    pub deps: Vec<String>,
    pub args_projections: BTreeMap<String, CmdArgsSpec>,
    pub json_projections: BTreeMap<String, JsonValue>,
    #[serde(default)]
    pub json_projection_inputs: BTreeMap<String, Vec<ArtifactId>>,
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

impl ProviderValue {
    /// Constructs a label value with no subtarget and its canonical repository display name.
    pub fn label(label: CanonicalLabel) -> Self {
        let repo_display = label.repo.as_str().to_string();
        Self::Label {
            label,
            sub_target: None,
            repo_display,
        }
    }
}

impl CmdArgsSpec {
    /// Wraps this spec in an outer spec forcing absolute path rendering for artifacts.
    pub fn with_absolute(&self) -> Self {
        Self {
            parts: vec![CmdArgPart::Nested(self.clone())],
            absolute: true,
            ..Self::default()
        }
    }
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

impl TSet {
    /// Linearizes the DAG iteratively, deduplicated by node ID.
    /// `Topological` emits downstream nodes before their upstream deps (reverse postorder).
    pub fn traverse(&self, order: TraversalOrder) -> Vec<(&str, &TSetNode)> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        match order {
            TraversalOrder::Preorder => self.visit_preorder(&mut visited, &mut out),
            TraversalOrder::Postorder => self.visit_postorder(&mut visited, &mut out),
            TraversalOrder::Topological => {
                self.visit_postorder(&mut visited, &mut out);
                out.reverse();
            }
            TraversalOrder::Bfs => self.visit_bfs(&mut visited, &mut out),
        }
        out
    }

    fn visit_preorder<'a>(
        &'a self,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a str, &'a TSetNode)>,
    ) {
        let mut stack = vec![self.root_id.as_str()];
        while let Some(id) = stack.pop() {
            let Some((key, node)) = self.nodes.get_key_value(id) else {
                continue;
            };
            if !visited.insert(key.as_str()) {
                continue;
            }
            out.push((key.as_str(), node));
            for dep in node.deps.iter().rev() {
                stack.push(dep.as_str());
            }
        }
    }

    fn visit_postorder<'a>(
        &'a self,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a str, &'a TSetNode)>,
    ) {
        let mut stack = vec![(self.root_id.as_str(), false)];
        while let Some((id, expanded)) = stack.pop() {
            let Some((key, node)) = self.nodes.get_key_value(id) else {
                continue;
            };
            if expanded {
                out.push((key.as_str(), node));
                continue;
            }
            if !visited.insert(key.as_str()) {
                continue;
            }
            stack.push((key.as_str(), true));
            for dep in node.deps.iter().rev() {
                stack.push((dep.as_str(), false));
            }
        }
    }

    fn visit_bfs<'a>(
        &'a self,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a str, &'a TSetNode)>,
    ) {
        let mut queue = VecDeque::new();
        if let Some((root_key, root_node)) = self.nodes.get_key_value(self.root_id.as_str())
            && visited.insert(root_key.as_str())
        {
            queue.push_back((root_key.as_str(), root_node));
        }
        while let Some((id, node)) = queue.pop_front() {
            out.push((id, node));
            for dep in &node.deps {
                if let Some((dep_key, dep_node)) = self.nodes.get_key_value(dep.as_str())
                    && visited.insert(dep_key.as_str())
                {
                    queue.push_back((dep_key.as_str(), dep_node));
                }
            }
        }
    }
}
