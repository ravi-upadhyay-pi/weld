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
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::structs::StructRef;
use starlark::values::tuple::TupleRef;

use crate::fs_util::is_abs_host_path;
use crate::fs_util::relative_path_from;
use crate::model::ArtifactId;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TSetProjectionRef;
use crate::model::TraversalOrder;
use crate::model::label::normalize_rel_path;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::artifact::format_label_with_subtarget;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::alloc_str_dict;
use crate::starlark::conv_attr::unpack_i64;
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
    mut inputs: Option<&mut Vec<ArtifactId>>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    if value.is_none() {
        return Ok(JsonValue::Null);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(JsonValue::Bool(flag));
    }
    if let Some(num) = unpack_i64(value) {
        return Ok(JsonValue::Number(JsonNumber::from(num)));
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
        let spec = cmd.to_spec();
        if let Some(sink) = inputs.as_deref_mut() {
            collect_cmd_inputs_with_tsets(&spec, resolve_tset, sink);
        }
        let rendered = render_json_cmd_args_with_tsets(&spec, resolve_tset)?;
        return Ok(JsonValue::Array(
            rendered.into_iter().map(JsonValue::String).collect(),
        ));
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
    if let Some(list) = ListRef::from_value(value) {
        let items = list
            .iter()
            .map(|item| starlark_to_json(item, inputs.as_deref_mut(), resolve_tset))
            .collect::<Result<Vec<_>>>()?;
        return Ok(JsonValue::Array(items));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        let items = tuple
            .iter()
            .map(|item| starlark_to_json(item, inputs.as_deref_mut(), resolve_tset))
            .collect::<Result<Vec<_>>>()?;
        return Ok(JsonValue::Array(items));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut map = JsonMap::new();
        for (key, val) in dict.iter() {
            let key_str = key
                .unpack_str()
                .ok_or_else(|| anyhow!("JSON object key must be string, got '{key}'"))?;
            map.insert(
                key_str.to_string(),
                starlark_to_json(val, inputs.as_deref_mut(), resolve_tset)?,
            );
        }
        return Ok(JsonValue::Object(map));
    }
    if let Some(structure) = StructRef::from_value(value) {
        let mut map = JsonMap::new();
        for (key, val) in structure.iter() {
            map.insert(
                key.as_str().to_string(),
                starlark_to_json(val, inputs.as_deref_mut(), resolve_tset)?,
            );
        }
        return Ok(JsonValue::Object(map));
    }
    bail!(
        "cannot serialize value of type '{}' to JSON",
        value.get_type()
    )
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
    if value.is_none() {
        return Ok(());
    }
    if let Some(text) = value.unpack_str() {
        parts.push(CmdArgPart::Literal(text.to_string()));
        return Ok(());
    }
    if let Some(num) = unpack_i64(value) {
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
        let args = instance
            .fields
            .get("args")
            .ok_or_else(|| anyhow!("RunInfo is missing 'args' field"))?;
        parts.push(CmdArgPart::Nested(provider_value_to_cmd_args_spec(args)?));
        return Ok(());
    }
    if let Some(list) = ListRef::from_value(value) {
        for item in list.iter() {
            append_cmd_arg(item, parts)?;
        }
        return Ok(());
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        for item in tuple.iter() {
            append_cmd_arg(item, parts)?;
        }
        return Ok(());
    }
    bail!("unsupported cmd_args item of type '{}'", value.get_type())
}

/// Extracts hidden artifact and lazy `TSetProjection` dependencies from artifacts, `cmd_args`, `RunInfo`, and nested lists/tuples.
pub fn collect_hidden_artifacts(value: Value<'_>, target: &mut CmdArgsSpec) -> Result<()> {
    collect_hidden_into(value, &mut target.hidden, &mut target.hidden_projections)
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
    env_key != "PATH"
}

/// Collects deduplicated absolute host paths referenced inside `spec`, expanding `TSetProjection` via `resolve_tset`.
pub fn collect_cmd_host_paths_with_tsets(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<String>,
) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) if is_abs_host_path(text) => {
                if !out.iter().any(|existing| existing == text) {
                    out.push(text.clone());
                }
            }
            CmdArgPart::Nested(inner) => {
                collect_cmd_host_paths_with_tsets(inner, resolve_tset, out);
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => {
                for_each_projected_spec(root_id, name, *order, resolve_tset, |projected| {
                    collect_cmd_host_paths_with_tsets(projected, resolve_tset, out);
                });
            }
            _ => {}
        }
    }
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
    let _ = try_for_each_projected_spec(root_id, name, order, resolve_tset, |projected| {
        visit(projected);
        Ok(())
    });
}

pub(crate) fn try_for_each_projected_spec(
    root_id: &str,
    name: &str,
    order: TraversalOrder,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    mut visit: impl FnMut(&CmdArgsSpec) -> Result<()>,
) -> Result<()> {
    let tset = TSet {
        root_id: root_id.to_string(),
    };
    for (_, node) in tset.traverse(order, resolve_tset) {
        if let Some(projected) = node.args_projections.get(name) {
            visit(projected)?;
        }
    }
    Ok(())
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

fn provider_value_to_json(
    value: &ProviderValue,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<JsonValue> {
    match value {
        ProviderValue::None => Ok(JsonValue::Null),
        ProviderValue::Bool(flag) => Ok(JsonValue::Bool(*flag)),
        ProviderValue::Int(num) => Ok(JsonValue::Number(JsonNumber::from(*num))),
        ProviderValue::Str(text) => Ok(JsonValue::String(text.clone())),
        ProviderValue::Artifact(id) => Ok(JsonValue::String(id.canonical_rel_path())),
        ProviderValue::Label {
            label, sub_target, ..
        } => Ok(JsonValue::String(format_label_with_subtarget(
            label,
            sub_target.as_deref(),
        ))),
        ProviderValue::CmdArgs(spec) => Ok(JsonValue::Array(
            render_json_cmd_args_with_tsets(spec, resolve_tset)?
                .into_iter()
                .map(JsonValue::String)
                .collect(),
        )),
        ProviderValue::TSet(tset) => tset_to_json(tset, None, resolve_tset),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => Ok(JsonValue::Array(
            items
                .iter()
                .map(|item| provider_value_to_json(item, resolve_tset))
                .collect::<Result<Vec<_>>>()?,
        )),
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            let mut map = JsonMap::new();
            for (key, val) in entries {
                map.insert(key.clone(), provider_value_to_json(val, resolve_tset)?);
            }
            Ok(JsonValue::Object(map))
        }
        ProviderValue::Provider { id, fields } => {
            let mut map = JsonMap::new();
            map.insert("provider".to_string(), JsonValue::String(id.to_string()));
            let mut field_map = JsonMap::new();
            for (key, val) in fields {
                field_map.insert(key.clone(), provider_value_to_json(val, resolve_tset)?);
            }
            map.insert("fields".to_string(), JsonValue::Object(field_map));
            Ok(JsonValue::Object(map))
        }
    }
}

fn collect_hidden_into(
    value: Value<'_>,
    hidden: &mut Vec<ArtifactId>,
    hidden_projections: &mut Vec<TSetProjectionRef>,
) -> Result<()> {
    if value.is_none() {
        return Ok(());
    }
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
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
        if let Some(args) = instance.fields.get("args") {
            let spec = provider_value_to_cmd_args_spec(args)?;
            collect_cmd_hidden_into(&spec, hidden, hidden_projections);
        }
        return Ok(());
    }
    if let Some(list) = ListRef::from_value(value) {
        for item in list.iter() {
            collect_hidden_into(item, hidden, hidden_projections)?;
        }
        return Ok(());
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        for item in tuple.iter() {
            collect_hidden_into(item, hidden, hidden_projections)?;
        }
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
            let args = fields
                .get("args")
                .ok_or_else(|| anyhow!("RunInfo is missing 'args' field"))?;
            parts.push(CmdArgPart::Nested(provider_value_to_cmd_args_spec(args)?));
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

fn render_json_cmd_args_with_tsets(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<Vec<String>> {
    render_json_cmd_args_with_base(spec, false, None, None, resolve_tset)
}

fn render_json_cmd_args_with_base(
    spec: &CmdArgsSpec,
    inherited_absolute: bool,
    inherited_relative_to: Option<&str>,
    inherited_absolute_suffix: Option<&str>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<Vec<String>> {
    let absolute = spec.absolute || inherited_absolute;
    if absolute {
        bail!("JSON serialization disallows cmd_args(absolute = True)");
    }
    let relative_to = spec.relative_to.as_deref().or(inherited_relative_to);
    let absolute_suffix = spec
        .absolute_suffix
        .as_deref()
        .or(inherited_absolute_suffix);
    let mut items = Vec::new();
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) => items.push(apply_format(text, spec.format.as_deref())),
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                let rel = normalize_rel_path(&id.canonical_rel_path())?;
                let mut adjusted = match relative_to {
                    Some(base) => relative_path_from(&rel, base),
                    None => rel,
                };
                if let Some(suffix) = absolute_suffix {
                    adjusted.push_str(suffix);
                }
                items.push(apply_format(&adjusted, spec.format.as_deref()));
            }
            CmdArgPart::Nested(inner) => {
                for item in render_json_cmd_args_with_base(
                    inner,
                    absolute,
                    relative_to,
                    absolute_suffix,
                    resolve_tset,
                )? {
                    items.push(apply_format(&item, spec.format.as_deref()));
                }
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => {
                try_for_each_projected_spec(root_id, name, *order, resolve_tset, |projected| {
                    for item in render_json_cmd_args_with_base(
                        projected,
                        absolute,
                        relative_to,
                        absolute_suffix,
                        resolve_tset,
                    )? {
                        items.push(apply_format(&item, spec.format.as_deref()));
                    }
                    Ok(())
                })?;
            }
        }
    }
    let grouped = match &spec.delimiter {
        Some(delim) if !items.is_empty() => vec![items.join(delim)],
        Some(_) => Vec::new(),
        None => items,
    };
    let Some(prefix) = &spec.prepend else {
        return Ok(grouped);
    };
    let mut out = Vec::with_capacity(grouped.len() * 2);
    for item in grouped {
        out.push(prefix.clone());
        out.push(item);
    }
    Ok(out)
}

fn apply_format(value: &str, format: Option<&str>) -> String {
    match format {
        Some(template) => template.replace("{}", value),
        None => value.to_string(),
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
            let encoded = provider_value_to_json(value, resolve_tset)?;
            if let Some(sink) = inputs.as_deref_mut() {
                collect_provider_artifacts(value, sink, resolve_tset);
            }
            items.push(encoded);
        }
    }
    Ok(JsonValue::Array(items))
}

fn collect_provider_artifacts(
    value: &ProviderValue,
    out: &mut Vec<ArtifactId>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) {
    match value {
        ProviderValue::Artifact(id) => out.push(id.clone()),
        ProviderValue::CmdArgs(spec) => collect_cmd_inputs_with_tsets(spec, resolve_tset, out),
        ProviderValue::TSet(tset) => {
            for (_, node) in tset.traverse(TraversalOrder::Preorder, resolve_tset) {
                if let Some(item) = &node.value {
                    collect_provider_artifacts(item, out, resolve_tset);
                }
            }
        }
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                collect_provider_artifacts(item, out, resolve_tset);
            }
        }
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            for item in entries.values() {
                collect_provider_artifacts(item, out, resolve_tset);
            }
        }
        ProviderValue::Provider { fields, .. } => {
            for item in fields.values() {
                collect_provider_artifacts(item, out, resolve_tset);
            }
        }
        _ => {}
    }
}
