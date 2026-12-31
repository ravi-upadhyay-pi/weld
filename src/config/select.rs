use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::config::ConfigContext;
use crate::config::config_map_serde;
use crate::model::decl::RawAttrValue;
use crate::model::decl::SelectExpr;
use crate::model::label::CanonicalLabel;

pub const DEFAULT_SELECT_KEY: &str = "DEFAULT";

/// Condition specification backing a `config_setting` target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSettingSpec {
    pub constraint_values: Vec<CanonicalLabel>,
    #[serde(with = "config_map_serde")]
    pub config_values: BTreeMap<(String, String), String>,
}

/// Returns true if all constraints and config values in `setting` match `config`.
pub fn matches_platform(setting: &ConfigSettingSpec, config: &ConfigContext) -> bool {
    let constraints_ok = setting
        .constraint_values
        .iter()
        .all(|constraint| config.target_platform.constraints.contains(constraint));
    if !constraints_ok {
        return false;
    }
    setting
        .config_values
        .iter()
        .all(|((section, key), expected)| config.get(section, key) == Some(expected.as_str()))
}

/// Resolves a `select()` expression using refinement specificity and `DEFAULT` fallback.
/// Errors on unknown conditions, unmatched branches without `DEFAULT`, or ambiguous ties.
pub fn resolve_select<'a>(
    expr: &'a SelectExpr,
    settings: &BTreeMap<String, ConfigSettingSpec>,
    config: &ConfigContext,
) -> Result<&'a RawAttrValue> {
    let mut default_branch = None;
    let mut matches: Vec<(&str, &ConfigSettingSpec, &RawAttrValue)> = Vec::new();
    for (condition, value) in &expr.branches {
        if condition == DEFAULT_SELECT_KEY {
            default_branch = Some(value);
            continue;
        }
        let Some(spec) = settings.get(condition) else {
            bail!("unknown select condition '{condition}'");
        };
        if matches_platform(spec, config) {
            matches.push((condition.as_str(), spec, value));
        }
    }
    if matches.is_empty() {
        return default_branch.ok_or_else(|| {
            anyhow!("no select condition matched and no '{DEFAULT_SELECT_KEY}' branch was provided")
        });
    }
    let maximal: Vec<_> = matches
        .iter()
        .copied()
        .filter(|(_, candidate, _)| {
            !matches
                .iter()
                .any(|(_, other, _)| spec_refines(other, candidate))
        })
        .collect();
    if maximal.len() == 1 {
        return Ok(maximal[0].2);
    }
    let names: Vec<&str> = maximal.iter().map(|(name, _, _)| *name).collect();
    bail!(
        "ambiguous select match between conditions: {}",
        names.join(", ")
    )
}

/// Recursively resolves all `Select` and `Concat` nodes within an attribute value.
pub fn resolve_attr_value(
    raw: &RawAttrValue,
    settings: &BTreeMap<String, ConfigSettingSpec>,
    config: &ConfigContext,
) -> Result<RawAttrValue> {
    match raw {
        RawAttrValue::Select(expr) => {
            let chosen = resolve_select(expr, settings, config)?;
            resolve_attr_value(chosen, settings, config)
        }
        RawAttrValue::Concat(parts) => resolve_concat(parts, settings, config),
        RawAttrValue::List(items) => {
            let resolved = items
                .iter()
                .map(|item| resolve_attr_value(item, settings, config))
                .collect::<Result<Vec<_>>>()?;
            Ok(RawAttrValue::List(resolved))
        }
        RawAttrValue::Dict(entries) => {
            let mut resolved = BTreeMap::new();
            for (key, value) in entries {
                resolved.insert(key.clone(), resolve_attr_value(value, settings, config)?);
            }
            Ok(RawAttrValue::Dict(resolved))
        }
        other => Ok(other.clone()),
    }
}

fn spec_refines(candidate: &ConfigSettingSpec, base: &ConfigSettingSpec) -> bool {
    let candidate_constraints: BTreeSet<&CanonicalLabel> =
        candidate.constraint_values.iter().collect();
    let base_constraints: BTreeSet<&CanonicalLabel> = base.constraint_values.iter().collect();
    if !base_constraints.is_subset(&candidate_constraints) {
        return false;
    }
    let config_subset = base
        .config_values
        .iter()
        .all(|(key, val)| candidate.config_values.get(key) == Some(val));
    if !config_subset {
        return false;
    }
    candidate_constraints.len() > base_constraints.len()
        || candidate.config_values.len() > base.config_values.len()
}

fn resolve_concat(
    parts: &[RawAttrValue],
    settings: &BTreeMap<String, ConfigSettingSpec>,
    config: &ConfigContext,
) -> Result<RawAttrValue> {
    let mut resolved_parts = Vec::with_capacity(parts.len());
    for part in parts {
        resolved_parts.push(resolve_attr_value(part, settings, config)?);
    }
    let Some(first) = resolved_parts.first() else {
        return Ok(RawAttrValue::List(Vec::new()));
    };
    match first {
        RawAttrValue::List(_) => concat_lists(resolved_parts),
        RawAttrValue::Str(_) => concat_strings(resolved_parts),
        RawAttrValue::Dict(_) => concat_dicts(resolved_parts),
        other => bail!("cannot concatenate attribute value of kind {:?}", other),
    }
}

fn concat_lists(parts: Vec<RawAttrValue>) -> Result<RawAttrValue> {
    let mut combined = Vec::new();
    for part in parts {
        let RawAttrValue::List(items) = part else {
            bail!("incompatible operand in list concatenation");
        };
        combined.extend(items);
    }
    Ok(RawAttrValue::List(combined))
}

fn concat_strings(parts: Vec<RawAttrValue>) -> Result<RawAttrValue> {
    let mut combined = String::new();
    for part in parts {
        let RawAttrValue::Str(text) = part else {
            bail!("incompatible operand in string concatenation");
        };
        combined.push_str(&text);
    }
    Ok(RawAttrValue::Str(combined))
}

fn concat_dicts(parts: Vec<RawAttrValue>) -> Result<RawAttrValue> {
    let mut combined = BTreeMap::new();
    for part in parts {
        let RawAttrValue::Dict(entries) = part else {
            bail!("incompatible operand in dict concatenation");
        };
        combined.extend(entries);
    }
    Ok(RawAttrValue::Dict(combined))
}
