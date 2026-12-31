use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::starlark_value;

use crate::model::ArtifactId;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::JsonData;
use crate::model::ProviderValue;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::compute_tset_node_id;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::provider_value_to_starlark;
use crate::starlark::conv_attr::starlark_to_provider_value;
use crate::starlark::conv_cmd_json::json_to_starlark;
use crate::starlark::conv_cmd_json::parse_traversal_order;
use crate::starlark::conv_cmd_json::project_tset_json_with_inputs;
use crate::starlark::conv_cmd_json::provider_value_to_cmd_args_spec;
use crate::starlark::conv_cmd_json::starlark_to_json;
use crate::starlark::conv_cmd_json::value_to_cmd_args_spec;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::impl_simple_alloc;
use crate::starlark::rule_types::FrozenFuncHolder;

/// Optional field metadata returned by `provider_field(...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderFieldSpec {
    pub default: Option<ProviderValue>,
    pub has_default: bool,
    pub doc: String,
}

/// Canonical Starlark provider type returned by `provider(...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderType {
    pub id: Arc<OnceLock<CanonicalProviderId>>,
    pub doc: String,
    pub fields: Vec<String>,
    pub defaults: BTreeMap<String, ProviderValue>,
}

/// Instantiated provider value carrying its canonical identity and field map.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct ProviderInstance {
    pub type_id: Arc<OnceLock<CanonicalProviderId>>,
    pub fields: BTreeMap<String, ProviderValue>,
}

/// Builder type returned by `transitive_set(args_projections = ..., json_projections = ...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct TSetType {
    pub args_projections: BTreeMap<String, Arc<FrozenFuncHolder>>,
    pub json_projections: BTreeMap<String, Arc<FrozenFuncHolder>>,
}

/// Evaluated deduplicated transitive set DAG exposed to Starlark.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct TSetValue {
    pub data: TSet,
}

/// Result of `tset.project_as_json(...)`, preserving referenced artifact inputs for `write_json(with_inputs=True)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct TSetJsonProjection {
    pub values: Vec<JsonValue>,
    pub inputs: Vec<ArtifactId>,
}

impl ProviderType {
    /// Builds a built-in provider type with a pre-stamped canonical ID.
    pub fn builtin(
        id: CanonicalProviderId,
        fields: &[&str],
        defaults: BTreeMap<String, ProviderValue>,
    ) -> Self {
        let slot = Arc::new(OnceLock::new());
        let _ = slot.set(id);
        Self {
            id: slot,
            doc: String::new(),
            fields: fields.iter().map(|name| (*name).to_string()).collect(),
            defaults,
        }
    }

    /// Stamps the canonical provider ID onto this type if not yet stamped.
    pub fn stamp_id(&self, provider_id: CanonicalProviderId) {
        let _ = self.id.set(provider_id);
    }

    /// Returns the stamped canonical provider ID.
    pub fn canonical_id(&self) -> Result<CanonicalProviderId> {
        self.id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("provider must be assigned to a top-level name in a .bzl file"))
    }
}

impl ProviderInstance {
    /// Creates a provider instance bound to an explicit canonical ID.
    pub fn from_id(id: CanonicalProviderId, fields: BTreeMap<String, ProviderValue>) -> Self {
        let slot = Arc::new(OnceLock::new());
        let _ = slot.set(id);
        Self {
            type_id: slot,
            fields,
        }
    }

    /// Returns the canonical ID of this provider instance.
    pub fn id(&self) -> Result<CanonicalProviderId> {
        self.type_id
            .get()
            .cloned()
            .ok_or_else(|| anyhow!("provider instance has no canonical provider id"))
    }
}

impl TSetValue {
    /// Wraps a `TSet` DAG as a Starlark value.
    pub fn new(data: TSet) -> Self {
        Self { data }
    }
}

impl Display for ProviderFieldSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("provider_field")
    }
}

impl Display for ProviderType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.id.get() {
            Some(id) => write!(f, "provider({id})"),
            None => f.write_str("provider(<anonymous>)"),
        }
    }
}

impl Display for ProviderInstance {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.type_id.get() {
            Some(id) => write!(f, "{id}({:?})", self.fields),
            None => write!(f, "provider_instance({:?})", self.fields),
        }
    }
}

impl Display for TSetType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("transitive_set_type")
    }
}

impl Display for TSetValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "tset({})", self.data.root_id)
    }
}

impl Display for TSetJsonProjection {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "tset_json_projection({} items)", self.values.len())
    }
}

#[starlark_value(type = "provider_field")]
impl<'v> StarlarkValue<'v> for ProviderFieldSpec {}

#[starlark_value(type = "provider_type")]
impl<'v> StarlarkValue<'v> for ProviderType {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let map = args.names_map()?;
        let mut fields = self.defaults.clone();
        for (name, val) in map {
            let key = name.as_str();
            if !self.fields.is_empty() && !self.fields.iter().any(|allowed| allowed == key) {
                return Err(starlark::Error::new_other(anyhow!(
                    "unexpected field '{key}' for {self}"
                )));
            }
            let converted = starlark_to_provider_value(val).map_err(|err| {
                starlark::Error::new_other(anyhow!("in field '{key}' of {self}: {err}"))
            })?;
            fields.insert(key.to_string(), converted);
        }
        for required in &self.fields {
            if !fields.contains_key(required) {
                return Err(starlark::Error::new_other(anyhow!(
                    "missing required field '{required}' for {self}"
                )));
            }
        }
        normalize_builtin_provider_fields(self, &mut fields).map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(ProviderInstance {
            type_id: self.id.clone(),
            fields,
        }))
    }
}

#[starlark_value(type = "provider")]
impl<'v> StarlarkValue<'v> for ProviderInstance {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        self.fields
            .get(attribute)
            .map(|val| provider_value_to_starlark(val, heap))
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        self.fields.contains_key(attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        self.fields.keys().cloned().collect()
    }
}

#[starlark_value(type = "transitive_set_type")]
impl<'v> StarlarkValue<'v> for TSetType {}

#[starlark_value(type = "transitive_set")]
impl<'v> StarlarkValue<'v> for TSetValue {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("transitive_set", tset_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "tset_json_projection")]
impl<'v> StarlarkValue<'v> for TSetJsonProjection {
    fn length(&self) -> starlark::Result<i32> {
        Ok(self.values.len() as i32)
    }

    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let Some(idx) = index.unpack_i32() else {
            return Err(starlark::Error::new_other(anyhow!(
                "tset_json_projection index must be int"
            )));
        };
        let len = self.values.len() as i32;
        let resolved = if idx < 0 { len + idx } else { idx };
        let Some(val) = usize::try_from(resolved)
            .ok()
            .and_then(|pos| self.values.get(pos))
        else {
            return Err(starlark::Error::new_other(anyhow!(
                "tset_json_projection index {idx} out of range"
            )));
        };
        Ok(json_to_starlark(val, heap))
    }

    fn iterate_collect(&self, heap: Heap<'v>) -> starlark::Result<Vec<Value<'v>>> {
        Ok(self
            .values
            .iter()
            .map(|val| json_to_starlark(val, heap))
            .collect())
    }
}

impl_simple_alloc!(
    ProviderFieldSpec,
    ProviderType,
    ProviderInstance,
    TSetType,
    TSetValue,
    TSetJsonProjection,
);

/// Constructs a normalized `TSetNode`, registers it in `EvalExtra`, and returns a handle `TSet`.
pub fn build_tset_node<'v>(
    tset_type: &TSetType,
    value: Option<Value<'v>>,
    member_tsets: Vec<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> Result<TSet> {
    let mut deps = Vec::with_capacity(member_tsets.len());
    for member in member_tsets {
        let Some(member_tset) = member.downcast_ref::<TSetValue>() else {
            bail!("tset children must be transitive_set values");
        };
        deps.push(member_tset.data.root_id.clone());
    }
    let mut args_projections = BTreeMap::new();
    let mut json_projections = BTreeMap::new();
    let mut json_projection_inputs = BTreeMap::new();
    let stored_value = match value {
        Some(val) => {
            for (name, func) in &tset_type.args_projections {
                let projected = func.call(eval, &[val]).map_err(|err| anyhow!("{err}"))?;
                args_projections.insert(name.clone(), value_to_cmd_args_spec(projected)?);
            }
            for (name, func) in &tset_type.json_projections {
                let projected = func.call(eval, &[val]).map_err(|err| anyhow!("{err}"))?;
                let extra = require_eval_extra(eval).map_err(|err| anyhow!("{err}"))?;
                let mut proj_inputs = Vec::new();
                let json_val = starlark_to_json(projected, &mut proj_inputs, &|id| {
                    extra.resolve_tset_node(id)
                })?;
                json_projections.insert(name.clone(), JsonData::from_serde_json(&json_val));
                if !proj_inputs.is_empty() {
                    json_projection_inputs.insert(name.clone(), proj_inputs);
                }
            }
            Some(Box::new(starlark_to_provider_value(val)?))
        }
        None => None,
    };
    let node = TSetNode {
        value: stored_value,
        deps,
        args_projections,
        json_projections,
        json_projection_inputs,
    };
    let digest = compute_tset_node_id(&node);
    require_eval_extra(eval)
        .map_err(|err| anyhow!("{err}"))?
        .register_tset_node(digest.clone(), node);
    Ok(TSet { root_id: digest })
}

#[starlark_module]
fn tset_methods(builder: &mut MethodsBuilder) {
    fn traverse<'v>(
        this: Value<'v>,
        #[starlark(default = "preorder")] ordering: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Vec<Value<'v>>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        let extra = require_eval_extra(eval)?;
        let heap = eval.heap();
        let mut out = Vec::new();
        for (_, node) in tset.data.traverse(order, &|id| extra.resolve_tset_node(id)) {
            if let Some(val) = &node.value {
                out.push(provider_value_to_starlark(val, heap));
            }
        }
        Ok(out)
    }

    fn project_as_args<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = "preorder")] ordering: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(CmdArgsValue::from_spec(CmdArgsSpec {
            parts: vec![CmdArgPart::TSetProjection {
                root_id: tset.data.root_id.clone(),
                name: name.to_string(),
                order,
            }],
            ..CmdArgsSpec::default()
        })))
    }

    fn project_as_json<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = "preorder")] ordering: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let tset = this.downcast_ref::<TSetValue>().expect("receiver is tset");
        let order = parse_traversal_order(ordering).map_err(starlark::Error::new_other)?;
        let extra = require_eval_extra(eval)?;
        let (values, inputs) = project_tset_json_with_inputs(&tset.data, name, order, &|id| {
            extra.resolve_tset_node(id)
        });
        Ok(eval.heap().alloc(TSetJsonProjection { values, inputs }))
    }
}

fn normalize_builtin_provider_fields(
    provider: &ProviderType,
    fields: &mut BTreeMap<String, ProviderValue>,
) -> Result<()> {
    let Some(id) = provider.id.get() else {
        return Ok(());
    };
    if *id == CanonicalProviderId::default_info() {
        return normalize_default_info_fields(fields);
    }
    if *id == CanonicalProviderId::run_info() {
        if let Some(args) = fields.get("args")
            && !matches!(args, ProviderValue::None)
        {
            let spec = provider_value_to_cmd_args_spec(args)?;
            fields.insert("args".to_string(), ProviderValue::CmdArgs(spec));
        }
        return Ok(());
    }
    if *id == CanonicalProviderId::test_info() {
        if let Some(command) = fields.get("command")
            && !matches!(command, ProviderValue::None)
        {
            let spec = provider_value_to_cmd_args_spec(command)?;
            fields.insert("command".to_string(), ProviderValue::CmdArgs(spec));
        }
        if let Some(ProviderValue::Dict(env_entries)) = fields.get("env").cloned() {
            let mut normalized = BTreeMap::new();
            for (key, val) in env_entries {
                let spec = provider_value_to_cmd_args_spec(&val)?;
                normalized.insert(key, ProviderValue::CmdArgs(spec));
            }
            fields.insert("env".to_string(), ProviderValue::Dict(normalized));
        }
    }
    Ok(())
}

fn normalize_default_info_fields(fields: &mut BTreeMap<String, ProviderValue>) -> Result<()> {
    let default_output = fields
        .get("default_output")
        .cloned()
        .unwrap_or(ProviderValue::None);
    let default_outputs = fields
        .get("default_outputs")
        .cloned()
        .unwrap_or(ProviderValue::None);
    match (&default_output, &default_outputs) {
        (ProviderValue::Artifact(art), ProviderValue::None) => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(vec![ProviderValue::Artifact(art.clone())]),
            );
        }
        (ProviderValue::Artifact(art), ProviderValue::List(items)) if items.is_empty() => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(vec![ProviderValue::Artifact(art.clone())]),
            );
        }
        (ProviderValue::None, ProviderValue::List(items)) if items.len() == 1 => {
            fields.insert("default_output".to_string(), items[0].clone());
        }
        (_, ProviderValue::None) => {
            fields.insert(
                "default_outputs".to_string(),
                ProviderValue::List(Vec::new()),
            );
        }
        _ => {}
    }
    if matches!(
        fields.get("other_outputs"),
        None | Some(ProviderValue::None)
    ) {
        fields.insert("other_outputs".to_string(), ProviderValue::List(Vec::new()));
    }
    if matches!(fields.get("sub_targets"), None | Some(ProviderValue::None)) {
        fields.insert(
            "sub_targets".to_string(),
            ProviderValue::Dict(BTreeMap::new()),
        );
    }
    Ok(())
}
