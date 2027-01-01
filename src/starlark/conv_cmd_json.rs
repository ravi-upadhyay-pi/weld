use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Map as JsonMap;
use serde_json::Number as JsonNumber;
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueIdentity;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::float::StarlarkFloat;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::structs::StructRef;
use starlark::values::tuple::TupleRef;

use crate::fs_util::is_abs_host_path;
use crate::model::ArtifactId;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TSetProjectionRef;
use crate::model::TraversalOrder;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::artifact::format_label_with_subtarget;
use crate::starlark::builtins::visit_str_dict;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::alloc_str_dict;
use crate::starlark::conv_attr::checked_unpack_i64;
use crate::starlark::conv_attr::with_container_guard;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::ProviderInstance;
use crate::starlark::providers::TSetJsonProjection;
use crate::starlark::providers::TSetValue;

/// Namespace object returned by `json` global (`encode`, `decode`).
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize)]
pub struct JsonNamespace;

impl Display for JsonNamespace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("json")
    }
}

#[starlark_value(type = "json_namespace")]
impl<'v> StarlarkValue<'v> for JsonNamespace {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("json_namespace", json_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(JsonNamespace);

/// Serializes a Starlark value (including artifacts, labels, cmd_args, structs, and tsets) to JSON,
/// appending referenced artifact IDs into `inputs` when requested.
pub fn starlark_to_json(
    value: Value<'_>,
    inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    starlark_to_json_inner(value, inputs, resolve_tset, &mut Vec::new())
}

/// Converts a `serde_json::Value` into a Starlark value on `heap`.
pub fn json_to_starlark<'v>(value: &JsonValue, heap: Heap<'v>) -> Value<'v> {
    match value {
        JsonValue::Null => heap.alloc(NoneType),
        JsonValue::Bool(flag) => Value::new_bool(*flag),
        JsonValue::Number(num) => match num.as_i64() {
            Some(int_val) => heap.alloc(int_val),
            None => heap.alloc(num.as_f64().unwrap_or(0.0)),
        },
        JsonValue::String(text) => heap.alloc(text.as_str()),
        JsonValue::Array(items) => heap.alloc(
            items
                .iter()
                .map(|item| json_to_starlark(item, heap))
                .collect::<Vec<_>>(),
        ),
        JsonValue::Object(entries) => {
            alloc_str_dict(entries.iter().map(|(k, v)| (k.as_str(), v)), heap, |val| {
                json_to_starlark(val, heap)
            })
        }
    }
}

/// Converts a `CmdArgsValue`, string, artifact, `RunInfo`, or list into a `CmdArgsSpec`.
pub fn value_to_cmd_args_spec(value: Value<'_>) -> Result<CmdArgsSpec> {
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        return Ok(cmd.to_spec());
    }
    let mut parts = Vec::new();
    append_cmd_arg(value, &mut parts)?;
    Ok(CmdArgsSpec {
        parts,
        ..CmdArgsSpec::default()
    })
}

/// Converts a persisted `ProviderValue` (such as `RunInfo.args` or `TestInfo.command`/`env`) into a `CmdArgsSpec`.
pub fn provider_value_to_cmd_args_spec(value: &ProviderValue) -> Result<CmdArgsSpec> {
    if let ProviderValue::CmdArgs(spec) = value {
        return Ok(spec.clone());
    }
    let mut parts = Vec::new();
    append_provider_cmd_arg(value, &mut parts)?;
    Ok(CmdArgsSpec {
        parts,
        ..CmdArgsSpec::default()
    })
}

/// Appends a Starlark value as one or more `CmdArgPart` entries (accepting `RunInfo`).
pub fn append_cmd_arg(value: Value<'_>, parts: &mut Vec<CmdArgPart>) -> Result<()> {
    append_cmd_arg_inner(value, parts, &mut Vec::new())
}

/// Extracts hidden artifact and lazy `TSetProjection` dependencies from artifacts, `cmd_args`, `RunInfo`, and nested lists/tuples.
pub fn collect_hidden_artifacts(value: Value<'_>, target: &mut CmdArgsSpec) -> Result<()> {
    collect_hidden_into(
        value,
        &mut target.hidden,
        &mut target.hidden_projections,
        &mut Vec::new(),
    )
}

/// Collects every artifact referenced inside `spec`, lazily expanding `TSetProjection` nodes via `resolve_tset`.
pub fn collect_cmd_inputs_with_tsets(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Artifact(id) => out.push(id.clone()),
            CmdArgPart::Output(_) | CmdArgPart::Literal(_) => {}
            CmdArgPart::Nested(inner) => collect_cmd_inputs_with_tsets(inner, resolve_tset, out),
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => {
                for_each_projected_spec(root_id, name, *order, resolve_tset, |projected| {
                    collect_cmd_inputs_with_tsets(projected, resolve_tset, out);
                });
            }
        }
    }
    for hidden in &spec.hidden {
        out.push(hidden.clone());
    }
    for proj in &spec.hidden_projections {
        for_each_projected_spec(
            &proj.root_id,
            &proj.name,
            proj.order,
            resolve_tset,
            |projected| {
                collect_cmd_inputs_with_tsets(projected, resolve_tset, out);
            },
        );
    }
}

/// Collects every `ArtifactId::Declared` output produced directly by `spec`.
pub fn collect_cmd_outputs(spec: &CmdArgsSpec, out: &mut Vec<ArtifactId>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Output(id) => out.push(id.clone()),
            CmdArgPart::Artifact(_)
            | CmdArgPart::Literal(_)
            | CmdArgPart::TSetProjection { .. } => {}
            CmdArgPart::Nested(inner) => collect_cmd_outputs(inner, out),
        }
    }
}

/// Returns whether `env_key` should be tracked as a `HostFile` dependency.
pub fn is_host_env_tracked(env_key: &str) -> bool {
    !env_key.eq_ignore_ascii_case("PATH")
}

/// Collects deduplicated absolute host paths referenced inside `spec`, expanding `TSetProjection` via `resolve_tset`.
pub fn collect_cmd_host_paths_with_tsets(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<String>,
) {
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    collect_cmd_host_paths_inner(spec, resolve_tset, &mut seen, out);
}

/// Parses a `TSet` traversal ordering string.
pub fn parse_traversal_order(raw: &str) -> Result<TraversalOrder> {
    match raw {
        "preorder" => Ok(TraversalOrder::Preorder),
        "postorder" => Ok(TraversalOrder::Postorder),
        "topological" => Ok(TraversalOrder::Topological),
        "bfs" => Ok(TraversalOrder::Bfs),
        other => bail!("unsupported tset ordering '{other}'"),
    }
}

/// Collects `JsonValue` entries and referenced artifact inputs from a `TSet` node projection.
pub fn project_tset_json_with_inputs(
    tset: &TSet,
    name: &str,
    order: TraversalOrder,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> (Vec<JsonValue>, Vec<ArtifactId>) {
    let mut values = Vec::new();
    let mut inputs = Vec::new();
    for (_, node) in tset.traverse(order, resolve_tset) {
        if let Some(projected) = node.json_projections.get(name) {
            values.push(projected.to_serde_json());
        }
        if let Some(node_inputs) = node.json_projection_inputs.get(name) {
            inputs.extend(node_inputs.iter().cloned());
        }
    }
    (values, inputs)
}

pub(crate) fn for_each_projected_spec(
    root_id: &str,
    name: &str,
    order: TraversalOrder,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    mut visit: impl FnMut(&CmdArgsSpec),
) {
    let tset = TSet {
        root_id: root_id.to_string(),
    };
    for (_, node) in tset.traverse(order, resolve_tset) {
        if let Some(projected) = node.args_projections.get(name) {
            visit(projected);
        }
    }
}

pub(crate) fn any_projected_spec(
    root_id: &str,
    name: &str,
    order: TraversalOrder,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    mut predicate: impl FnMut(&CmdArgsSpec) -> bool,
) -> bool {
    let tset = TSet {
        root_id: root_id.to_string(),
    };
    for (_, node) in tset.traverse(order, resolve_tset) {
        if let Some(projected) = node.args_projections.get(name)
            && predicate(projected)
        {
            return true;
        }
    }
    false
}

#[starlark_module]
fn json_methods(builder: &mut MethodsBuilder) {
    fn encode<'v>(
        #[starlark(this)] _this: Value<'v>,
        value: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<String> {
        let extra = require_eval_extra(eval)?;
        let encoded = starlark_to_json(value, None, &|id| extra.resolve_tset_node(id))
            .map_err(starlark::Error::new_other)?;
        serde_json::to_string(&encoded).map_err(starlark::Error::new_other)
    }

    fn decode<'v>(
        #[starlark(this)] _this: Value<'v>,
        raw: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let parsed: JsonValue = serde_json::from_str(raw).map_err(starlark::Error::new_other)?;
        Ok(json_to_starlark(&parsed, heap))
    }
}

fn starlark_to_json_inner<'v>(
    value: Value<'v>,
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<JsonValue> {
    if value.is_none() {
        return Ok(JsonValue::Null);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(JsonValue::Bool(flag));
    }
    if let Some(num) = checked_unpack_i64(value)? {
        return Ok(JsonValue::Number(JsonNumber::from(num)));
    }
    if let Some(float) = value.downcast_ref::<StarlarkFloat>() {
        let num = JsonNumber::from_f64(float.0)
            .ok_or_else(|| anyhow!("cannot serialize non-finite float '{}' to JSON", float.0))?;
        return Ok(JsonValue::Number(num));
    }
    if let Some(text) = value.unpack_str() {
        return Ok(JsonValue::String(text.to_string()));
    }
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
        if let Some(sink) = inputs.as_deref_mut() {
            sink.push(artifact.id.clone());
        }
        return Ok(JsonValue::String(artifact.id.canonical_rel_path()));
    }
    if let Some(label) = value.downcast_ref::<StarlarkLabel>() {
        return Ok(JsonValue::String(label.display_string()));
    }
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        return cmd_spec_to_json(&cmd.to_spec(), inputs, resolve_tset);
    }
    if let Some(proj) = value.downcast_ref::<TSetJsonProjection>() {
        if let Some(sink) = inputs.as_deref_mut() {
            sink.extend(proj.inputs.iter().cloned());
        }
        return Ok(JsonValue::Array(proj.values.clone()));
    }
    if let Some(tset) = value.downcast_ref::<TSetValue>() {
        return tset_to_json(&tset.data, inputs, resolve_tset);
    }
    let mut seq_items = Vec::new();
    if try_visit_seq(value, "JSON array", active, |item, active| {
        seq_items.push(starlark_to_json_inner(
            item,
            inputs.as_deref_mut(),
            resolve_tset,
            active,
        )?);
        Ok(())
    })? {
        return Ok(JsonValue::Array(seq_items));
    }
    if DictRef::from_value(value).is_some() {
        return with_container_guard(value, "JSON object", active, |active| {
            let mut map = JsonMap::new();
            visit_str_dict(value, "JSON object", |key, val| {
                map.insert(
                    key.to_string(),
                    starlark_to_json_inner(val, inputs.as_deref_mut(), resolve_tset, active)?,
                );
                Ok(())
            })?;
            Ok(JsonValue::Object(map))
        });
    }
    if let Some(structure) = StructRef::from_value(value) {
        return with_container_guard(value, "JSON struct", active, |active| {
            let mut map = JsonMap::new();
            for (key, val) in structure.iter() {
                map.insert(
                    key.as_str().to_string(),
                    starlark_to_json_inner(val, inputs.as_deref_mut(), resolve_tset, active)?,
                );
            }
            Ok(JsonValue::Object(map))
        });
    }
    bail!(
        "cannot serialize value of type '{}' to JSON",
        value.get_type()
    )
}

fn cmd_spec_to_json(
    spec: &CmdArgsSpec,
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    if let Some(sink) = inputs.as_deref_mut() {
        collect_cmd_inputs_with_tsets(spec, resolve_tset, sink);
    }
    let rendered = spec.render_args(None, resolve_tset)?;
    Ok(JsonValue::Array(
        rendered.into_iter().map(JsonValue::String).collect(),
    ))
}

fn collect_cmd_host_paths_inner(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) if is_abs_host_path(text) => {
                if seen.insert(text.clone()) {
                    out.push(text.clone());
                }
            }
            CmdArgPart::Nested(inner) => {
                collect_cmd_host_paths_inner(inner, resolve_tset, seen, out);
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => {
                for_each_projected_spec(root_id, name, *order, resolve_tset, |projected| {
                    collect_cmd_host_paths_inner(projected, resolve_tset, seen, out);
                });
            }
            _ => {}
        }
    }
}

fn append_cmd_arg_inner<'v>(
    value: Value<'v>,
    parts: &mut Vec<CmdArgPart>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<()> {
    if value.is_none() {
        return Ok(());
    }
    if let Some(text) = value.unpack_str() {
        parts.push(CmdArgPart::Literal(text.to_string()));
        return Ok(());
    }
    if let Some(num) = checked_unpack_i64(value)? {
        parts.push(CmdArgPart::Literal(num.to_string()));
        return Ok(());
    }
    if let Some(flag) = value.unpack_bool() {
        parts.push(CmdArgPart::Literal(
            if flag { "true" } else { "false" }.to_string(),
        ));
        return Ok(());
    }
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
        parts.push(if artifact.as_output {
            CmdArgPart::Output(artifact.id.clone())
        } else {
            CmdArgPart::Artifact(artifact.id.clone())
        });
        return Ok(());
    }
    if let Some(label) = value.downcast_ref::<StarlarkLabel>() {
        parts.push(CmdArgPart::Literal(label.display_string()));
        return Ok(());
    }
    if let Some(nested) = value.downcast_ref::<CmdArgsValue>() {
        parts.push(CmdArgPart::Nested(nested.to_spec()));
        return Ok(());
    }
    if let Some(instance) = value.downcast_ref::<ProviderInstance>()
        && instance.id()? == CanonicalProviderId::run_info()
    {
        parts.push(CmdArgPart::Nested(run_info_args_spec(&instance.fields)?));
        return Ok(());
    }
    if try_visit_seq(value, "cmd_args sequence", active, |item, active| {
        append_cmd_arg_inner(item, parts, active)
    })? {
        return Ok(());
    }
    bail!("unsupported cmd_args item of type '{}'", value.get_type())
}

fn provider_value_to_json(
    value: &ProviderValue,
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    match value {
        ProviderValue::None => Ok(JsonValue::Null),
        ProviderValue::Bool(flag) => Ok(JsonValue::Bool(*flag)),
        ProviderValue::Int(num) => Ok(JsonValue::Number(JsonNumber::from(*num))),
        ProviderValue::Str(text) => Ok(JsonValue::String(text.clone())),
        ProviderValue::Artifact(id) => {
            if let Some(sink) = inputs.as_deref_mut() {
                sink.push(id.clone());
            }
            Ok(JsonValue::String(id.canonical_rel_path()))
        }
        ProviderValue::Label {
            label, sub_target, ..
        } => Ok(JsonValue::String(format_label_with_subtarget(
            label,
            sub_target.as_deref(),
        ))),
        ProviderValue::CmdArgs(spec) => cmd_spec_to_json(spec, inputs, resolve_tset),
        ProviderValue::TSet(tset) => tset_to_json(tset, inputs, resolve_tset),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => Ok(JsonValue::Array(
            items
                .iter()
                .map(|item| provider_value_to_json(item, inputs.as_deref_mut(), resolve_tset))
                .collect::<Result<Vec<_>>>()?,
        )),
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => Ok(JsonValue::Object(
            provider_map_to_json(entries, inputs, resolve_tset)?,
        )),
        ProviderValue::Provider { id, fields } => Ok(JsonValue::Object(JsonMap::from_iter([
            ("provider".to_string(), JsonValue::String(id.to_string())),
            (
                "fields".to_string(),
                JsonValue::Object(provider_map_to_json(fields, inputs, resolve_tset)?),
            ),
        ]))),
    }
}

fn provider_map_to_json(
    entries: &BTreeMap<String, ProviderValue>,
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonMap<String, JsonValue>> {
    let mut map = JsonMap::new();
    for (key, val) in entries {
        map.insert(
            key.clone(),
            provider_value_to_json(val, inputs.as_deref_mut(), resolve_tset)?,
        );
    }
    Ok(map)
}

fn try_visit_seq<'v>(
    value: Value<'v>,
    context: &str,
    active: &mut Vec<ValueIdentity<'v>>,
    mut visit: impl FnMut(Value<'v>, &mut Vec<ValueIdentity<'v>>) -> Result<()>,
) -> Result<bool> {
    let is_list = ListRef::from_value(value).is_some();
    let is_tuple = !is_list && TupleRef::from_value(value).is_some();
    if !is_list && !is_tuple {
        return Ok(false);
    }
    with_container_guard(value, context, active, |active| {
        if let Some(list) = ListRef::from_value(value) {
            for item in list.iter() {
                visit(item, active)?;
            }
        } else if let Some(tuple) = TupleRef::from_value(value) {
            for item in tuple.iter() {
                visit(item, active)?;
            }
        }
        Ok(true)
    })
}

fn run_info_args_spec(fields: &BTreeMap<String, ProviderValue>) -> Result<CmdArgsSpec> {
    let args = fields
        .get("args")
        .ok_or_else(|| anyhow!("RunInfo is missing 'args' field"))?;
    provider_value_to_cmd_args_spec(args)
}

fn collect_hidden_into<'v>(
    value: Value<'v>,
    hidden: &mut Vec<ArtifactId>,
    hidden_projections: &mut Vec<TSetProjectionRef>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<()> {
    if value.is_none() {
        return Ok(());
    }
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
        if artifact.as_output {
            bail!("cmd_args.hidden does not accept output artifacts (`.as_output()`)");
        }
        hidden.push(artifact.id.clone());
        return Ok(());
    }
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        collect_cmd_hidden_into(&cmd.to_spec(), hidden, hidden_projections);
        return Ok(());
    }
    if let Some(instance) = value.downcast_ref::<ProviderInstance>()
        && instance.id()? == CanonicalProviderId::run_info()
    {
        let spec = run_info_args_spec(&instance.fields)?;
        collect_cmd_hidden_into(&spec, hidden, hidden_projections);
        return Ok(());
    }
    if try_visit_seq(value, "cmd_args.hidden sequence", active, |item, active| {
        collect_hidden_into(item, hidden, hidden_projections, active)
    })? {
        return Ok(());
    }
    bail!(
        "cmd_args.hidden expects artifact(s), cmd_args, or RunInfo, got '{}'",
        value.get_type()
    )
}

fn collect_cmd_hidden_into(
    spec: &CmdArgsSpec,
    hidden: &mut Vec<ArtifactId>,
    hidden_projections: &mut Vec<TSetProjectionRef>,
) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Artifact(id) => hidden.push(id.clone()),
            CmdArgPart::Nested(inner) => {
                collect_cmd_hidden_into(inner, hidden, hidden_projections);
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => hidden_projections.push(TSetProjectionRef {
                root_id: root_id.clone(),
                name: name.clone(),
                order: *order,
            }),
            CmdArgPart::Output(_) | CmdArgPart::Literal(_) => {}
        }
    }
    hidden.extend(spec.hidden.iter().cloned());
    hidden_projections.extend(spec.hidden_projections.iter().cloned());
}

fn append_provider_cmd_arg(value: &ProviderValue, parts: &mut Vec<CmdArgPart>) -> Result<()> {
    match value {
        ProviderValue::None => Ok(()),
        ProviderValue::Str(text) => {
            parts.push(CmdArgPart::Literal(text.clone()));
            Ok(())
        }
        ProviderValue::Int(num) => {
            parts.push(CmdArgPart::Literal(num.to_string()));
            Ok(())
        }
        ProviderValue::Bool(flag) => {
            parts.push(CmdArgPart::Literal(
                if *flag { "true" } else { "false" }.to_string(),
            ));
            Ok(())
        }
        ProviderValue::Artifact(id) => {
            parts.push(CmdArgPart::Artifact(id.clone()));
            Ok(())
        }
        ProviderValue::Label {
            label, sub_target, ..
        } => {
            parts.push(CmdArgPart::Literal(format_label_with_subtarget(
                label,
                sub_target.as_deref(),
            )));
            Ok(())
        }
        ProviderValue::CmdArgs(spec) => {
            parts.push(CmdArgPart::Nested(spec.clone()));
            Ok(())
        }
        ProviderValue::Provider { id, fields } if *id == CanonicalProviderId::run_info() => {
            parts.push(CmdArgPart::Nested(run_info_args_spec(fields)?));
            Ok(())
        }
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                append_provider_cmd_arg(item, parts)?;
            }
            Ok(())
        }
        other => bail!("unsupported command/env provider value {other:?}"),
    }
}

fn tset_to_json(
    tset: &TSet,
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    let mut items = Vec::new();
    for (_, node) in tset.traverse(TraversalOrder::Preorder, resolve_tset) {
        if let Some(value) = &node.value {
            items.push(provider_value_to_json(
                value,
                inputs.as_deref_mut(),
                resolve_tset,
            )?);
        }
    }
    Ok(JsonValue::Array(items))
}
