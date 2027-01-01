use std::collections::BTreeMap;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::ValueIdentity;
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
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::providers::ProviderInstance;
use crate::starlark::providers::TSetJsonProjection;
use crate::starlark::providers::TSetValue;
use crate::starlark::rule_types::SelectValue;

/// Maximum nesting depth permitted when converting Starlark containers to Rust values.
pub(crate) const MAX_VALUE_DEPTH: usize = 64;

/// Converts a Starlark value captured during `BUILD` evaluation into a serializable `RawAttrValue`.
pub fn starlark_to_raw_attr(value: Value<'_>) -> Result<RawAttrValue> {
    starlark_to_raw_attr_inner(value, &mut Vec::new())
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
            alloc_str_dict(entries.iter().map(|(k, v)| (k.as_str(), v)), heap, |val| {
                raw_attr_to_starlark(val, heap)
            })
        }
        RawAttrValue::Select(expr) => heap.alloc(SelectValue::from_expr(expr.clone())),
        RawAttrValue::Concat(parts) => heap.alloc(SelectValue {
            raw: RawAttrValue::Concat(parts.clone()),
        }),
    }
}

/// Converts a Starlark value produced during rule analysis into a serializable `ProviderValue`.
pub fn starlark_to_provider_value(value: Value<'_>) -> Result<ProviderValue> {
    starlark_to_provider_value_inner(value, &mut Vec::new())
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
            alloc_str_dict(entries.iter().map(|(k, v)| (k.as_str(), v)), heap, |val| {
                provider_value_to_starlark(val, heap)
            })
        }
        ProviderValue::Struct(fields) => {
            let pairs: Vec<(&str, Value<'v>)> = fields
                .iter()
                .map(|(key, val)| (key.as_str(), provider_value_to_starlark(val, heap)))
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

/// Unpacks a Starlark integer into an `i64`.
pub fn unpack_i64(value: Value<'_>) -> Option<i64> {
    checked_unpack_i64(value).ok().flatten()
}

pub(crate) fn checked_unpack_i64(value: Value<'_>) -> Result<Option<i64>> {
    if let Some(num) = value.unpack_i32() {
        return Ok(Some(i64::from(num)));
    }
    if value.get_type() != "int" {
        return Ok(None);
    }
    value
        .to_str()
        .parse::<i64>()
        .map(Some)
        .map_err(|_| anyhow!("integer value '{value}' exceeds i64 range"))
}

pub(crate) fn with_container_guard<'v, T>(
    value: Value<'v>,
    context: &str,
    active: &mut Vec<ValueIdentity<'v>>,
    visit: impl FnOnce(&mut Vec<ValueIdentity<'v>>) -> Result<T>,
) -> Result<T> {
    if active.len() >= MAX_VALUE_DEPTH {
        bail!("{context} exceeds maximum nesting depth ({MAX_VALUE_DEPTH})");
    }
    let id = value.identity();
    if active.contains(&id) {
        bail!("cyclic {context} detected");
    }
    active.push(id);
    let result = visit(active);
    active.pop();
    result
}

pub(crate) fn alloc_str_dict<'a, 'v, V>(
    entries: impl IntoIterator<Item = (&'a str, V)>,
    heap: Heap<'v>,
    mut convert: impl FnMut(V) -> Value<'v>,
) -> Value<'v> {
    let mut dict = Dict::default();
    for (key, val) in entries {
        let hashed = heap.alloc(key).get_hashed().expect("str hashes");
        dict.insert_hashed(hashed, convert(val));
    }
    heap.alloc(dict)
}

fn starlark_to_raw_attr_inner<'v>(
    value: Value<'v>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<RawAttrValue> {
    if value.is_none() {
        return Ok(RawAttrValue::None);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(RawAttrValue::Bool(flag));
    }
    if let Some(num) = checked_unpack_i64(value)? {
        return Ok(RawAttrValue::Int(num));
    }
    if let Some(text) = value.unpack_str() {
        return Ok(RawAttrValue::Str(text.to_string()));
    }
    if let Some(select) = value.downcast_ref::<SelectValue>() {
        return Ok(select.to_raw_attr());
    }
    if let Some(list) = ListRef::from_value(value) {
        return with_container_guard(value, "attribute list", active, |active| {
            convert_raw_attr_items(list.iter(), active)
        });
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return with_container_guard(value, "attribute tuple", active, |active| {
            convert_raw_attr_items(tuple.iter(), active)
        });
    }
    if let Some(dict) = DictRef::from_value(value) {
        return with_container_guard(value, "attribute dict", active, |active| {
            Ok(RawAttrValue::Dict(convert_str_dict(
                dict,
                "attribute dict",
                active,
                starlark_to_raw_attr_inner,
            )?))
        });
    }
    bail!(
        "unsupported BUILD attribute value of type '{}'",
        value.get_type()
    )
}

fn starlark_to_provider_value_inner<'v>(
    value: Value<'v>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<ProviderValue> {
    if value.is_none() {
        return Ok(ProviderValue::None);
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(ProviderValue::Bool(flag));
    }
    if let Some(num) = checked_unpack_i64(value)? {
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
    if value.downcast_ref::<TSetJsonProjection>().is_some() {
        bail!(
            "tset_json_projection cannot be stored in a provider because doing so drops its tracked inputs; pass the transitive_set instead"
        );
    }
    if let Some(instance) = value.downcast_ref::<ProviderInstance>() {
        return Ok(ProviderValue::Provider {
            id: instance.id()?,
            fields: instance.fields.clone(),
        });
    }
    if let Some(list) = ListRef::from_value(value) {
        return with_container_guard(value, "provider list", active, |active| {
            Ok(ProviderValue::List(
                list.iter()
                    .map(|item| starlark_to_provider_value_inner(item, active))
                    .collect::<Result<Vec<_>>>()?,
            ))
        });
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return with_container_guard(value, "provider tuple", active, |active| {
            Ok(ProviderValue::Tuple(
                tuple
                    .iter()
                    .map(|item| starlark_to_provider_value_inner(item, active))
                    .collect::<Result<Vec<_>>>()?,
            ))
        });
    }
    if let Some(dict) = DictRef::from_value(value) {
        return with_container_guard(value, "provider dict", active, |active| {
            Ok(ProviderValue::Dict(convert_str_dict(
                dict,
                "provider dict",
                active,
                starlark_to_provider_value_inner,
            )?))
        });
    }
    if let Some(structure) = StructRef::from_value(value) {
        return with_container_guard(value, "provider struct", active, |active| {
            let mut fields = BTreeMap::new();
            for (key, val) in structure.iter() {
                fields.insert(
                    key.as_str().to_string(),
                    starlark_to_provider_value_inner(val, active)?,
                );
            }
            Ok(ProviderValue::Struct(fields))
        });
    }
    bail!(
        "unsupported provider field value of type '{}'",
        value.get_type()
    )
}

fn convert_raw_attr_items<'v>(
    items: impl Iterator<Item = Value<'v>>,
    active: &mut Vec<ValueIdentity<'v>>,
) -> Result<RawAttrValue> {
    Ok(RawAttrValue::List(
        items
            .map(|item| starlark_to_raw_attr_inner(item, active))
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn convert_str_dict<'v, T>(
    dict: DictRef<'v>,
    context: &str,
    active: &mut Vec<ValueIdentity<'v>>,
    mut convert: impl FnMut(Value<'v>, &mut Vec<ValueIdentity<'v>>) -> Result<T>,
) -> Result<BTreeMap<String, T>> {
    let mut entries = BTreeMap::new();
    for (key, val) in dict.iter() {
        let key_str = key
            .unpack_str()
            .ok_or_else(|| anyhow!("{context} key must be string, got '{key}'"))?;
        entries.insert(key_str.to_string(), convert(val, active)?);
    }
    Ok(entries)
}
