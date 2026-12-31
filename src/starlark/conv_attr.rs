use std::collections::BTreeMap;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value as JsonValue;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::Dict;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::structs::AllocStruct;
use starlark::values::structs::StructRef;
use starlark::values::tuple::AllocTuple;
use starlark::values::tuple::TupleRef;

use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::SelectExpr;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::providers::ProviderInstance;
use crate::starlark::providers::TSetJsonProjection;
use crate::starlark::providers::TSetValue;
use crate::starlark::rule_types::SelectValue;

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
        return Ok(RawAttrValue::List(
            list.iter()
                .map(starlark_to_raw_attr)
                .collect::<Result<Vec<_>>>()?,
        ));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return Ok(RawAttrValue::List(
            tuple
                .iter()
                .map(starlark_to_raw_attr)
                .collect::<Result<Vec<_>>>()?,
        ));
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
        RawAttrValue::List(items) => heap.alloc(
            items
                .iter()
                .map(|item| raw_attr_to_starlark(item, heap))
                .collect::<Vec<_>>(),
        ),
        RawAttrValue::Dict(entries) => {
            let mut dict = Dict::default();
            for (key, val) in entries {
                let key_val = heap.alloc(key.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(key_val, raw_attr_to_starlark(val, heap));
            }
            heap.alloc(dict)
        }
        RawAttrValue::Select(expr) => heap.alloc(SelectValue::from_expr(expr.clone())),
        RawAttrValue::Concat(parts) => heap.alloc(SelectValue {
            raw: RawAttrValue::Concat(parts.clone()),
        }),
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
        return Ok(ProviderValue::Label {
            label: label.label.clone(),
            sub_target: label.sub_target.clone(),
            repo_display: label.repo_display.clone(),
        });
    }
    if let Some(cmd) = value.downcast_ref::<CmdArgsValue>() {
        return Ok(ProviderValue::CmdArgs(cmd.to_spec()));
    }
    if let Some(tset) = value.downcast_ref::<TSetValue>() {
        return Ok(ProviderValue::TSet(tset.data.clone()));
    }
    if let Some(proj) = value.downcast_ref::<TSetJsonProjection>() {
        return Ok(ProviderValue::List(
            proj.values.iter().map(json_to_provider_value).collect(),
        ));
    }
    if let Some(instance) = value.downcast_ref::<ProviderInstance>() {
        return Ok(ProviderValue::Provider {
            id: instance.id()?,
            fields: instance.fields.clone(),
        });
    }
    if let Some(list) = ListRef::from_value(value) {
        return Ok(ProviderValue::List(
            list.iter()
                .map(starlark_to_provider_value)
                .collect::<Result<Vec<_>>>()?,
        ));
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return Ok(ProviderValue::Tuple(
            tuple
                .iter()
                .map(starlark_to_provider_value)
                .collect::<Result<Vec<_>>>()?,
        ));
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
            fields.insert(key.as_str().to_string(), starlark_to_provider_value(val)?);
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
        ProviderValue::Label {
            label,
            sub_target,
            repo_display,
        } => {
            let display = if repo_display.is_empty() {
                label.repo.as_str().to_string()
            } else {
                repo_display.clone()
            };
            heap.alloc(StarlarkLabel {
                label: label.clone(),
                sub_target: sub_target.clone(),
                repo_display: display,
            })
        }
        ProviderValue::CmdArgs(spec) => heap.alloc(CmdArgsValue::from_spec(spec.clone())),
        ProviderValue::TSet(tset) => heap.alloc(TSetValue::new(tset.clone())),
        ProviderValue::Provider { id, fields } => {
            heap.alloc(ProviderInstance::from_id(id.clone(), fields.clone()))
        }
        ProviderValue::List(items) => heap.alloc(
            items
                .iter()
                .map(|item| provider_value_to_starlark(item, heap))
                .collect::<Vec<_>>(),
        ),
        ProviderValue::Tuple(items) => heap.alloc(AllocTuple(
            items
                .iter()
                .map(|item| provider_value_to_starlark(item, heap))
                .collect::<Vec<_>>(),
        )),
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

/// Combines two raw attribute values into a flattened `RawAttrValue::Concat`.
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

/// Builds a `SelectExpr` from validated `(condition, value)` pairs.
pub fn build_select_expr(branches: Vec<(String, RawAttrValue)>) -> SelectExpr {
    SelectExpr { branches }
}

/// Unpacks a Starlark integer into an `i64`.
pub fn unpack_i64(value: Value<'_>) -> Option<i64> {
    if let Some(num) = value.unpack_i32() {
        return Some(i64::from(num));
    }
    value
        .to_str()
        .parse::<i64>()
        .ok()
        .filter(|_| value.get_type() == "int")
}

fn json_to_provider_value(value: &JsonValue) -> ProviderValue {
    match value {
        JsonValue::Null => ProviderValue::None,
        JsonValue::Bool(flag) => ProviderValue::Bool(*flag),
        JsonValue::Number(num) => match num.as_i64() {
            Some(int_val) => ProviderValue::Int(int_val),
            None => ProviderValue::Str(num.to_string()),
        },
        JsonValue::String(text) => ProviderValue::Str(text.clone()),
        JsonValue::Array(items) => {
            ProviderValue::List(items.iter().map(json_to_provider_value).collect())
        }
        JsonValue::Object(entries) => ProviderValue::Dict(
            entries
                .iter()
                .map(|(key, val)| (key.clone(), json_to_provider_value(val)))
                .collect(),
        ),
    }
}
