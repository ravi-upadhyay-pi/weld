use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Number as JsonNumber;
use serde_json::Value as JsonValue;

use crate::fs_util::relative_path_from;
use crate::fs_util::sha256_bytes;
use crate::model::artifact::ArtifactId;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;
use crate::model::label::normalize_rel_path;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraversalOrder {
    Preorder,
    Postorder,
    Topological,
    Bfs,
}

/// Postcard-compatible typed JSON tree preserving deterministic ordering and `Eq`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum JsonData {
    Null,
    Bool(bool),
    Int(i64),
    Number(String),
    String(String),
    Array(Vec<JsonData>),
    Object(BTreeMap<String, JsonData>),
}

impl JsonData {
    /// Converts a `serde_json::Value` into a canonical `JsonData` value.
    pub fn from_serde_json(value: &JsonValue) -> Self {
        match value {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(flag) => Self::Bool(*flag),
            JsonValue::Number(num) => match num.as_i64() {
                Some(int_val) => Self::Int(int_val),
                None => Self::Number(num.to_string()),
            },
            JsonValue::String(text) => Self::String(text.clone()),
            JsonValue::Array(items) => {
                Self::Array(items.iter().map(Self::from_serde_json).collect())
            }
            JsonValue::Object(entries) => Self::Object(
                entries
                    .iter()
                    .map(|(key, val)| (key.clone(), Self::from_serde_json(val)))
                    .collect(),
            ),
        }
    }

    /// Converts this typed JSON value back into a `serde_json::Value`.
    pub fn to_serde_json(&self) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(flag) => JsonValue::Bool(*flag),
            Self::Int(int_val) => JsonValue::Number(JsonNumber::from(*int_val)),
            Self::Number(raw) => serde_json::from_str::<JsonNumber>(raw).map_or_else(
                |_| JsonValue::Number(JsonNumber::from(0)),
                JsonValue::Number,
            ),
            Self::String(text) => JsonValue::String(text.clone()),
            Self::Array(items) => JsonValue::Array(items.iter().map(Self::to_serde_json).collect()),
            Self::Object(entries) => JsonValue::Object(
                entries
                    .iter()
                    .map(|(key, val)| (key.clone(), val.to_serde_json()))
                    .collect(),
            ),
        }
    }
}

/// Serializable recursive value stored inside provider fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        sub_target: Option<String>,
        repo_display: String,
    },
    CmdArgs(CmdArgsSpec),
    TSet(TSet),
    Provider {
        id: CanonicalProviderId,
        fields: BTreeMap<String, ProviderValue>,
    },
    Tuple(Vec<ProviderValue>),
}

/// Map from canonical provider identity to its field values.
/// Serializes as a deterministic list of `(id, fields)` pairs for format-independent encoding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderMap(pub BTreeMap<CanonicalProviderId, BTreeMap<String, ProviderValue>>);

impl Serialize for ProviderMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter())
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

/// Handle to a normalized transitive set DAG whose nodes live in `GraphStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSet {
    pub root_id: String,
}

/// Single DAG node inside a `TSet`, referencing transitive deps by content-addressed node ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSetNode {
    pub value: Option<Box<ProviderValue>>,
    pub deps: Vec<String>,
    pub args_projections: BTreeMap<String, CmdArgsSpec>,
    pub json_projections: BTreeMap<String, JsonData>,
    pub json_projection_inputs: BTreeMap<String, Vec<ArtifactId>>,
}

/// Computes the deterministic content-addressed ID for a normalized `TSetNode`.
pub fn compute_tset_node_id(node: &TSetNode) -> String {
    let encoded = postcard::to_allocvec(node).expect("TSetNode serialization is infallible");
    sha256_bytes(&encoded)
}

/// Lazy reference to a `TSet` `args_projections` entry attached as a hidden dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TSetProjectionRef {
    pub root_id: String,
    pub name: String,
    pub order: TraversalOrder,
}

/// Declarative command-line argument specification evaluated at action execution time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmdArgsSpec {
    pub parts: Vec<CmdArgPart>,
    pub hidden: Vec<ArtifactId>,
    pub hidden_projections: Vec<TSetProjectionRef>,
    pub delimiter: Option<String>,
    pub format: Option<String>,
    pub prepend: Option<String>,
    pub relative_to: Option<String>,
    pub absolute_suffix: Option<String>,
    pub absolute: bool,
}

/// Single element within a `CmdArgsSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmdArgPart {
    Literal(String),
    Artifact(ArtifactId),
    Output(ArtifactId),
    Nested(CmdArgsSpec),
    TSetProjection {
        root_id: String,
        name: String,
        order: TraversalOrder,
    },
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

    /// Appends every `TSet` root ID reachable within this provider value.
    pub fn collect_tset_ids(&self, out: &mut Vec<String>) {
        match self {
            Self::TSet(handle) => out.push(handle.root_id.clone()),
            Self::CmdArgs(spec) => spec.collect_tset_ids(out),
            Self::List(items) | Self::Tuple(items) => {
                for item in items {
                    item.collect_tset_ids(out);
                }
            }
            Self::Dict(map) | Self::Struct(map) | Self::Provider { fields: map, .. } => {
                for item in map.values() {
                    item.collect_tset_ids(out);
                }
            }
            _ => {}
        }
    }
}

impl TSetNode {
    /// Appends `TSet` root IDs referenced by this node's value and `args_projections` (excluding `deps`).
    pub fn collect_nested_tset_ids(&self, out: &mut Vec<String>) {
        if let Some(value) = self.value.as_deref() {
            value.collect_tset_ids(out);
        }
        for spec in self.args_projections.values() {
            spec.collect_tset_ids(out);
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

    /// Appends every `TSet` root ID referenced by visible or hidden projections in this spec.
    pub fn collect_tset_ids(&self, out: &mut Vec<String>) {
        for part in &self.parts {
            match part {
                CmdArgPart::Nested(nested) => nested.collect_tset_ids(out),
                CmdArgPart::TSetProjection { root_id, .. } => out.push(root_id.clone()),
                _ => {}
            }
        }
        for hidden in &self.hidden_projections {
            out.push(hidden.root_id.clone());
        }
    }

    /// Renders this spec into argument strings, expanding `TSetProjection` nodes via `resolve_tset`.
    /// When `exec_root` is `None`, any `absolute = true` flag returns an error.
    pub fn render_args(
        &self,
        exec_root: Option<&Path>,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<Vec<String>> {
        self.render_args_with_base(exec_root, false, None, None, resolve_tset)
    }

    fn render_args_with_base(
        &self,
        exec_root: Option<&Path>,
        inherited_absolute: bool,
        inherited_relative_to: Option<&str>,
        inherited_absolute_suffix: Option<&str>,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<Vec<String>> {
        let absolute = self.absolute || inherited_absolute;
        if absolute && exec_root.is_none() {
            bail!("cmd_args(absolute = True) requires an execution root");
        }
        let relative_to = self.relative_to.as_deref().or(inherited_relative_to);
        let absolute_suffix = self
            .absolute_suffix
            .as_deref()
            .or(inherited_absolute_suffix);
        let mut rendered = Vec::new();
        for part in &self.parts {
            match part {
                CmdArgPart::Literal(text) => rendered.push(apply_arg_format(text, self)),
                CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                    let rel = normalize_rel_path(&id.canonical_rel_path())?;
                    rendered.push(format_arg_path(
                        &rel,
                        self,
                        exec_root,
                        absolute,
                        relative_to,
                        absolute_suffix,
                    ));
                }
                CmdArgPart::Nested(inner) => {
                    self.push_rendered_child(
                        &mut rendered,
                        inner,
                        exec_root,
                        absolute,
                        relative_to,
                        absolute_suffix,
                        resolve_tset,
                    )?;
                }
                CmdArgPart::TSetProjection {
                    root_id,
                    name,
                    order,
                } => {
                    let tset = TSet {
                        root_id: root_id.clone(),
                    };
                    for (_, node) in tset.traverse(*order, resolve_tset) {
                        if let Some(projected) = node.args_projections.get(name) {
                            self.push_rendered_child(
                                &mut rendered,
                                projected,
                                exec_root,
                                absolute,
                                relative_to,
                                absolute_suffix,
                                resolve_tset,
                            )?;
                        }
                    }
                }
            }
        }
        let grouped = match &self.delimiter {
            Some(delim) if !rendered.is_empty() => vec![rendered.join(delim)],
            Some(_) => Vec::new(),
            None => rendered,
        };
        let Some(prefix) = &self.prepend else {
            return Ok(grouped);
        };
        let mut out = Vec::with_capacity(grouped.len() * 2);
        for item in grouped {
            out.push(prefix.clone());
            out.push(item);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_rendered_child(
        &self,
        out: &mut Vec<String>,
        child: &Self,
        exec_root: Option<&Path>,
        absolute: bool,
        relative_to: Option<&str>,
        absolute_suffix: Option<&str>,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<()> {
        for item in child.render_args_with_base(
            exec_root,
            absolute,
            relative_to,
            absolute_suffix,
            resolve_tset,
        )? {
            out.push(apply_arg_format(&item, self));
        }
        Ok(())
    }
}

fn apply_arg_format(value: &str, spec: &CmdArgsSpec) -> String {
    match &spec.format {
        Some(template) => template.replace("{}", value),
        None => value.to_string(),
    }
}

fn format_arg_path(
    rel: &str,
    spec: &CmdArgsSpec,
    exec_root: Option<&Path>,
    absolute: bool,
    relative_to: Option<&str>,
    absolute_suffix: Option<&str>,
) -> String {
    let mut adjusted = if let (true, Some(root)) = (absolute, exec_root) {
        root.join(rel).to_string_lossy().to_string()
    } else if let Some(base) = relative_to {
        relative_path_from(rel, base)
    } else {
        rel.to_string()
    };
    if let Some(suffix) = absolute_suffix {
        adjusted.push_str(suffix);
    }
    apply_arg_format(&adjusted, spec)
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
    /// Linearizes the DAG iteratively, deduplicated by node ID, resolving nodes via `resolve`.
    /// `Topological` emits downstream nodes before their upstream deps (reverse postorder).
    pub fn traverse(
        &self,
        order: TraversalOrder,
        resolve: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Vec<(String, Arc<TSetNode>)> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        match order {
            TraversalOrder::Preorder => self.visit_preorder(resolve, &mut visited, &mut out),
            TraversalOrder::Postorder => self.visit_postorder(resolve, &mut visited, &mut out),
            TraversalOrder::Topological => {
                self.visit_postorder(resolve, &mut visited, &mut out);
                out.reverse();
            }
            TraversalOrder::Bfs => self.visit_bfs(resolve, &mut visited, &mut out),
        }
        out
    }

    fn visit_preorder(
        &self,
        resolve: &impl Fn(&str) -> Option<Arc<TSetNode>>,
        visited: &mut HashSet<String>,
        out: &mut Vec<(String, Arc<TSetNode>)>,
    ) {
        let mut stack = vec![self.root_id.clone()];
        while let Some(id) = stack.pop() {
            if visited.contains(&id) {
                continue;
            }
            let Some(node) = resolve(&id) else {
                continue;
            };
            visited.insert(id.clone());
            for dep in node.deps.iter().rev() {
                if !visited.contains(dep) {
                    stack.push(dep.clone());
                }
            }
            out.push((id, node));
        }
    }

    fn visit_postorder(
        &self,
        resolve: &impl Fn(&str) -> Option<Arc<TSetNode>>,
        visited: &mut HashSet<String>,
        out: &mut Vec<(String, Arc<TSetNode>)>,
    ) {
        let mut stack: Vec<(String, Option<Arc<TSetNode>>)> = vec![(self.root_id.clone(), None)];
        while let Some((id, cached)) = stack.pop() {
            if let Some(node) = cached {
                out.push((id, node));
                continue;
            }
            if visited.contains(&id) {
                continue;
            }
            let Some(node) = resolve(&id) else {
                continue;
            };
            visited.insert(id.clone());
            stack.push((id, Some(Arc::clone(&node))));
            for dep in node.deps.iter().rev() {
                if !visited.contains(dep) {
                    stack.push((dep.clone(), None));
                }
            }
        }
    }

    fn visit_bfs(
        &self,
        resolve: &impl Fn(&str) -> Option<Arc<TSetNode>>,
        visited: &mut HashSet<String>,
        out: &mut Vec<(String, Arc<TSetNode>)>,
    ) {
        let mut queue = VecDeque::new();
        if let Some(root_node) = resolve(&self.root_id)
            && visited.insert(self.root_id.clone())
        {
            queue.push_back((self.root_id.clone(), root_node));
        }
        while let Some((id, node)) = queue.pop_front() {
            for dep in &node.deps {
                if !visited.contains(dep)
                    && let Some(dep_node) = resolve(dep)
                    && visited.insert(dep.clone())
                {
                    queue.push_back((dep.clone(), dep_node));
                }
            }
            out.push((id, node));
        }
    }
}
