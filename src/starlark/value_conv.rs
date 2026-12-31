use std::collections::BTreeMap;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Map as JsonMap;
use serde_json::Number as JsonNumber;
use serde_json::Value as JsonValue;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::Dict;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;
use starlark::values::structs::StructRef;
use starlark::values::tuple::TupleRef;

use crate::model::ArtifactId;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::SelectExpr;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TraversalOrder;
use crate::starlark::actions_api::StarlarkArtifact;
use crate::starlark::actions_api::StarlarkLabel;
use crate::starlark::types::CmdArgsValue;
use crate::starlark::types::ProviderInstance;
use crate::starlark::types::SelectValue;
use crate::starlark::types::TSetValue;

/// Converts a Starlark value captured during `BUILD` evaluation into a serializable `RawAttrValue`.
pub fn starlark_to_raw_attr(value: Value<'_>) -> Result<RawAttrValue> {
    if value.is_none() {
        return Ok(RawAttrValue::None);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(RawAttrValue::Bool(flag));
    }
    if let Some(num) = unpack_i64(value) {
        return Ok(RawAttrValue::Int(num));
    }
    if let Some(text) = value.unpack_str() {
        return Ok(RawAttrValue::Str(text.to_string()));
    }
    if let Some(select) = value.downcast_ref::<SelectValue>() {
        return Ok(select.to_raw_attr());
    }
    if let Some(list) = ListRef::from_value(value) {
        let items = list
            .iter()
            .map(starlark_to_raw_attr)
            .collect::<Result<Vec<_>>>()?;
        return Ok(RawAttrValue::List(items));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        let items = tuple
            .iter()
            .map(starlark_to_raw_attr)
            .collect::<Result<Vec<_>>>()?;
        return Ok(RawAttrValue::List(items));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut entries = BTreeMap::new();
        for (key, val) in dict.iter() {
            let key_str = key
                .unpack_str()
                .ok_or_else(|| anyhow!("attribute dict key must be string, got '{key}'"))?;
            entries.insert(key_str.to_string(), starlark_to_raw_attr(val)?);
        }
        return Ok(RawAttrValue::Dict(entries));
    }
    bail!(
        "unsupported BUILD attribute value of type '{}'",
        value.get_type()
    )
}

/// Converts a `RawAttrValue` into a Starlark value on `heap`.
pub fn raw_attr_to_starlark<'v>(raw: &RawAttrValue, heap: Heap<'v>) -> Value<'v> {
    match raw {
        RawAttrValue::None => Value::new_none(),
        RawAttrValue::Bool(flag) => Value::new_bool(*flag),
        RawAttrValue::Int(num) => heap.alloc(*num),
        RawAttrValue::Str(text) => heap.alloc(text.as_str()),
        RawAttrValue::List(items) => {
            let converted: Vec<Value<'v>> = items
                .iter()
                .map(|item| raw_attr_to_starlark(item, heap))
                .collect();
            heap.alloc(converted)
        }
        RawAttrValue::Dict(entries) => {
            let mut dict = Dict::default();
            for (key, val) in entries {
                let key_val = heap.alloc(key.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(key_val, raw_attr_to_starlark(val, heap));
            }
            heap.alloc(dict)
        }
        RawAttrValue::Select(expr) => heap.alloc(SelectValue::from_expr(expr.clone())),
        RawAttrValue::Concat(parts) => heap.alloc(SelectValue::from_concat(parts.clone())),
    }
}

/// Converts a Starlark value produced during rule analysis into a serializable `ProviderValue`.
pub fn starlark_to_provider_value(value: Value<'_>) -> Result<ProviderValue> {
    if value.is_none() {
        return Ok(ProviderValue::None);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(ProviderValue::Bool(flag));
    }
    if let Some(num) = unpack_i64(value) {
        return Ok(ProviderValue::Int(num));
    }
    if let Some(text) = value.unpack_str() {
        return Ok(ProviderValue::Str(text.to_string()));
    }
    if let Some(artifact) = value.downcast_ref::<StarlarkArtifact>() {
        return Ok(ProviderValue::Artifact(artifact.id.clone()));
    }
    if let Some(label) = value.downcast_ref::<StarlarkLabel>() {
        return Ok(ProviderValue::Label(label.label.clone()));
    }
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        return Ok(ProviderValue::CmdArgs(cmd.to_spec()));
    }
    if let Some(tset) = value.downcast_ref::<TSetValue>() {
        return Ok(ProviderValue::TSet(tset.data.clone()));
    }
    if let Some(instance) = value.downcast_ref::<ProviderInstance>() {
        return Ok(ProviderValue::Provider {
            id: instance.id()?,
            fields: instance.fields.clone(),
        });
    }
    if let Some(list) = ListRef::from_value(value) {
        let items = list
            .iter()
            .map(starlark_to_provider_value)
            .collect::<Result<Vec<_>>>()?;
        return Ok(ProviderValue::List(items));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        let items = tuple
            .iter()
            .map(starlark_to_provider_value)
            .collect::<Result<Vec<_>>>()?;
        return Ok(ProviderValue::List(items));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut entries = BTreeMap::new();
        for (key, val) in dict.iter() {
            let key_str = key
                .unpack_str()
                .ok_or_else(|| anyhow!("provider dict key must be string, got '{key}'"))?;
            entries.insert(key_str.to_string(), starlark_to_provider_value(val)?);
        }
        return Ok(ProviderValue::Dict(entries));
    }
    if let Some(structure) = StructRef::from_value(value) {
        let mut fields = BTreeMap::new();
        for (key, val) in structure.iter() {
            fields.insert(key.to_string(), starlark_to_provider_value(val)?);
        }
        return Ok(ProviderValue::Struct(fields));
    }
    bail!(
        "unsupported provider field value of type '{}'",
        value.get_type()
    )
}

/// Hydrates a persisted `ProviderValue` back into a Starlark value on `heap`.
pub fn provider_value_to_starlark<'v>(value: &ProviderValue, heap: Heap<'v>) -> Value<'v> {
    match value {
        ProviderValue::None => Value::new_none(),
        ProviderValue::Bool(flag) => Value::new_bool(*flag),
        ProviderValue::Int(num) => heap.alloc(*num),
        ProviderValue::Str(text) => heap.alloc(text.as_str()),
        ProviderValue::Artifact(id) => heap.alloc(StarlarkArtifact::new(id.clone())),
        ProviderValue::Label(label) => heap.alloc(StarlarkLabel::new(label.clone(), None)),
        ProviderValue::CmdArgs(spec) => heap.alloc(CmdArgsValue::from_spec(spec.clone())),
        ProviderValue::TSet(tset) => heap.alloc(TSetValue::new(tset.clone())),
        ProviderValue::Provider { id, fields } => {
            heap.alloc(ProviderInstance::from_id(id.clone(), fields.clone()))
        }
        ProviderValue::List(items) => {
            let converted: Vec<Value<'v>> = items
                .iter()
                .map(|item| provider_value_to_starlark(item, heap))
                .collect();
            heap.alloc(converted)
        }
        ProviderValue::Dict(entries) => {
            let mut dict = Dict::default();
            for (key, val) in entries {
                let hashed = heap.alloc(key.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(hashed, provider_value_to_starlark(val, heap));
            }
            heap.alloc(dict)
        }
        ProviderValue::Struct(fields) => {
            let pairs: Vec<(String, Value<'v>)> = fields
                .iter()
                .map(|(key, val)| (key.clone(), provider_value_to_starlark(val, heap)))
                .collect();
            heap.alloc(AllocStruct(pairs))
        }
    }
}

/// Serializes a Starlark value (including artifacts, labels, cmd_args, structs, and tsets) to JSON.
/// Also appends any referenced artifact IDs into `inputs` when requested.
pub fn starlark_to_json(value: Value<'_>, inputs: &mut Vec<ArtifactId>) -> Result<JsonValue> {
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
        inputs.push(artifact.id.clone());
        return Ok(JsonValue::String(artifact.id.canonical_rel_path()));
    }
    if let Some(label) = value.downcast_ref::<StarlarkLabel>() {
        return Ok(JsonValue::String(label.display_string()));
    }
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        let spec = cmd.to_spec();
        collect_cmd_inputs(&spec, inputs);
        let rendered = render_json_cmd_args(&spec);
        return Ok(JsonValue::Array(
            rendered.into_iter().map(JsonValue::String).collect(),
        ));
    }
    if let Some(tset) = value.downcast_ref::<TSetValue>() {
        return Ok(tset_to_json(&tset.data));
    }
    if let Some(list) = ListRef::from_value(value) {
        let items = list
            .iter()
            .map(|item| starlark_to_json(item, inputs))
            .collect::<Result<Vec<_>>>()?;
        return Ok(JsonValue::Array(items));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        let items = tuple
            .iter()
            .map(|item| starlark_to_json(item, inputs))
            .collect::<Result<Vec<_>>>()?;
        return Ok(JsonValue::Array(items));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let mut map = JsonMap::new();
        for (key, val) in dict.iter() {
            let key_str = key
                .unpack_str()
                .ok_or_else(|| anyhow!("JSON object key must be string, got '{key}'"))?;
            map.insert(key_str.to_string(), starlark_to_json(val, inputs)?);
        }
        return Ok(JsonValue::Object(map));
    }
    if let Some(structure) = StructRef::from_value(value) {
        let mut map = JsonMap::new();
        for (key, val) in structure.iter() {
            map.insert(key.to_string(), starlark_to_json(val, inputs)?);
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
        JsonValue::Array(items) => {
            let converted: Vec<Value<'v>> = items
                .iter()
                .map(|item| json_to_starlark(item, heap))
                .collect();
            heap.alloc(converted)
        }
        JsonValue::Object(entries) => {
            let mut dict = Dict::default();
            for (key, val) in entries {
                let hashed = heap.alloc(key.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(hashed, json_to_starlark(val, heap));
            }
            heap.alloc(dict)
        }
    }
}

/// Collects every artifact referenced inside `spec` (direct and hidden).
pub fn collect_cmd_inputs(spec: &CmdArgsSpec, out: &mut Vec<ArtifactId>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Artifact(id) => out.push(id.clone()),
            CmdArgPart::Output(_) | CmdArgPart::Literal(_) => {}
            CmdArgPart::Nested(inner) => collect_cmd_inputs(inner, out),
        }
    }
    for hidden in &spec.hidden {
        out.push(hidden.clone());
    }
}

/// Collects every `ArtifactId::Declared` output produced directly by `spec`.
pub fn collect_cmd_outputs(spec: &CmdArgsSpec, out: &mut Vec<ArtifactId>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Output(id) => out.push(id.clone()),
            CmdArgPart::Artifact(_) | CmdArgPart::Literal(_) => {}
            CmdArgPart::Nested(inner) => collect_cmd_outputs(inner, out),
        }
    }
}

/// Converts a `ProviderValue` to JSON for projection encoding.
pub fn provider_value_to_json(value: &ProviderValue) -> Result<JsonValue> {
    match value {
        ProviderValue::None => Ok(JsonValue::Null),
        ProviderValue::Bool(flag) => Ok(JsonValue::Bool(*flag)),
        ProviderValue::Int(num) => Ok(JsonValue::Number(JsonNumber::from(*num))),
        ProviderValue::Str(text) => Ok(JsonValue::String(text.clone())),
        ProviderValue::Artifact(id) => Ok(JsonValue::String(id.canonical_rel_path())),
        ProviderValue::Label(label) => Ok(JsonValue::String(label.canonical())),
        ProviderValue::CmdArgs(spec) => Ok(JsonValue::Array(
            render_json_cmd_args(spec)
                .into_iter()
                .map(JsonValue::String)
                .collect(),
        )),
        ProviderValue::TSet(tset) => Ok(tset_to_json(tset)),
        ProviderValue::List(items) => Ok(JsonValue::Array(
            items
                .iter()
                .map(provider_value_to_json)
                .collect::<Result<Vec<_>>>()?,
        )),
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            let mut map = JsonMap::new();
            for (key, val) in entries {
                map.insert(key.clone(), provider_value_to_json(val)?);
            }
            Ok(JsonValue::Object(map))
        }
        ProviderValue::Provider { id, fields } => {
            let mut map = JsonMap::new();
            map.insert("provider".to_string(), JsonValue::String(id.to_string()));
            let mut field_map = JsonMap::new();
            for (key, val) in fields {
                field_map.insert(key.clone(), provider_value_to_json(val)?);
            }
            map.insert("fields".to_string(), JsonValue::Object(field_map));
            Ok(JsonValue::Object(map))
        }
    }
}

/// Converts a Starlark `Value` to a `CmdArgPart` list entry inside `cmd_args`.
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
        if artifact.as_output {
            parts.push(CmdArgPart::Output(artifact.id.clone()));
        } else {
            parts.push(CmdArgPart::Artifact(artifact.id.clone()));
        }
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

/// Collects `CmdArgsSpec` entries from a `TSet` node projection.
pub fn project_tset_args(tset: &TSet, name: &str, order: TraversalOrder) -> CmdArgsSpec {
    let mut parts = Vec::new();
    for (_, node) in tset.traverse(order) {
        if let Some(projected) = node.args_projections.get(name) {
            parts.push(CmdArgPart::Nested(projected.clone()));
        }
    }
    CmdArgsSpec {
        parts,
        ..CmdArgsSpec::default()
    }
}

/// Collects `JsonValue` entries from a `TSet` node projection.
pub fn project_tset_json(tset: &TSet, name: &str, order: TraversalOrder) -> Vec<JsonValue> {
    let mut out = Vec::new();
    for (_, node) in tset.traverse(order) {
        if let Some(projected) = node.json_projections.get(name) {
            out.push(projected.clone());
        }
    }
    out
}

/// Builds a canonical `SelectExpr` when combining two raw values.
pub fn concat_raw_values(left: RawAttrValue, right: RawAttrValue) -> RawAttrValue {
    match (left, right) {
        (RawAttrValue::Concat(mut a), RawAttrValue::Concat(b)) => {
            a.extend(b);
            RawAttrValue::Concat(a)
        }
        (RawAttrValue::Concat(mut a), other) => {
            a.push(other);
            RawAttrValue::Concat(a)
        }
        (other, RawAttrValue::Concat(mut b)) => {
            b.insert(0, other);
            RawAttrValue::Concat(b)
        }
        (a, b) => RawAttrValue::Concat(vec![a, b]),
    }
}

/// Resolves a provider canonical ID from a Starlark `ProviderType` or instance value.
pub fn provider_id_of_node(node: &TSetNode) -> Option<CanonicalProviderId> {
    match node.value.as_deref()? {
        ProviderValue::Provider { id, .. } => Some(id.clone()),
        _ => None,
    }
}

/// Helper building a single-branch `SelectExpr` from validated entries.
pub fn build_select_expr(branches: Vec<(String, RawAttrValue)>) -> SelectExpr {
    SelectExpr { branches }
}

fn unpack_i64(value: Value<'_>) -> Option<i64> {
    if let Some(num) = value.unpack_i32() {
        return Some(i64::from(num));
    }
    value
        .to_str()
        .parse::<i64>()
        .ok()
        .filter(|_| value.get_type() == "int")
}

fn render_json_cmd_args(spec: &CmdArgsSpec) -> Vec<String> {
    let mut items = Vec::new();
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) => items.push(apply_format(text, spec.format.as_deref())),
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                items.push(apply_format(
                    &id.canonical_rel_path(),
                    spec.format.as_deref(),
                ));
            }
            CmdArgPart::Nested(inner) => {
                for item in render_json_cmd_args(inner) {
                    items.push(apply_format(&item, spec.format.as_deref()));
                }
            }
        }
    }
    let grouped = match &spec.delimiter {
        Some(delim) if !items.is_empty() => vec![items.join(delim)],
        Some(_) => Vec::new(),
        None => items,
    };
    let Some(prefix) = &spec.prepend else {
        return grouped;
    };
    let mut out = Vec::with_capacity(grouped.len() * 2);
    for item in grouped {
        out.push(prefix.clone());
        out.push(item);
    }
    out
}

fn apply_format(value: &str, format: Option<&str>) -> String {
    match format {
        Some(template) => template.replace("{}", value),
        None => value.to_string(),
    }
}

fn tset_to_json(tset: &TSet) -> JsonValue {
    let mut items = Vec::new();
    for (_, node) in tset.traverse(TraversalOrder::Preorder) {
        if let Some(value) = &node.value
            && let Ok(encoded) = provider_value_to_json(value)
        {
            items.push(encoded);
        }
    }
    JsonValue::Array(items)
}
