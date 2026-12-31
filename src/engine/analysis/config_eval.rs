use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::bail;

use crate::config::ConfigId;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::DEFAULT_SELECT_KEY;
use crate::config::toolchain::ToolchainRegistry;
use crate::config::toolchain::ToolchainSpec;
use crate::engine::Session;
use crate::engine::scheduler::CallStack;
use crate::model::AnalysisResult;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::SelectExpr;
use crate::model::TargetDecl;
use crate::starlark::AttrKind;
use crate::starlark::ProviderRef;
use crate::starlark::RuleValue;

/// Built-in constraint label repository handled without requiring a `BUILD` file on disk.
pub const WELD_VIRTUAL_REPO: &str = "weld";

/// Returns a synthetic `AnalysisResult` for built-in `@weld//os:*`, `@weld//cpu:*`, and `@weld//platforms:*` targets.
pub fn virtual_weld_target(label: &CanonicalLabel) -> Option<AnalysisResult> {
    if label.repo.as_str() != WELD_VIRTUAL_REPO {
        return None;
    }
    let mut providers = ProviderMap::new();
    match (label.package.as_str(), label.name.as_str()) {
        ("os", "os") => {
            providers.insert(
                CanonicalProviderId::constraint_setting_info(),
                BTreeMap::from([("label".to_string(), ProviderValue::Label(label.clone()))]),
            );
        }
        ("cpu", "cpu") => {
            providers.insert(
                CanonicalProviderId::constraint_setting_info(),
                BTreeMap::from([("label".to_string(), ProviderValue::Label(label.clone()))]),
            );
        }
        ("os", "linux" | "macos" | "windows") => {
            let setting = CanonicalLabel {
                repo: label.repo.clone(),
                package: "os".to_string(),
                name: "os".to_string(),
            };
            providers.insert(
                CanonicalProviderId::constraint_value_info(),
                BTreeMap::from([
                    ("label".to_string(), ProviderValue::Label(label.clone())),
                    ("setting".to_string(), ProviderValue::Label(setting)),
                ]),
            );
        }
        ("cpu", name @ ("x86_64" | "arm64" | "aarch64")) => {
            let canonical_cpu = CanonicalLabel {
                repo: label.repo.clone(),
                package: "cpu".to_string(),
                name: if name == "aarch64" {
                    "arm64".to_string()
                } else {
                    name.to_string()
                },
            };
            let setting = CanonicalLabel {
                repo: label.repo.clone(),
                package: "cpu".to_string(),
                name: "cpu".to_string(),
            };
            providers.insert(
                CanonicalProviderId::constraint_value_info(),
                BTreeMap::from([
                    ("label".to_string(), ProviderValue::Label(canonical_cpu)),
                    ("setting".to_string(), ProviderValue::Label(setting)),
                ]),
            );
        }
        (
            "platforms",
            name @ ("linux_x86_64" | "linux_arm64" | "macos_x86_64" | "macos_arm64"
            | "windows_x86_64" | "windows_arm64"),
        ) => {
            let (os_name, cpu_name) = name.split_once('_')?;
            let os_label = CanonicalLabel {
                repo: label.repo.clone(),
                package: "os".to_string(),
                name: os_name.to_string(),
            };
            let cpu_label = CanonicalLabel {
                repo: label.repo.clone(),
                package: "cpu".to_string(),
                name: cpu_name.to_string(),
            };
            providers.insert(
                CanonicalProviderId::config_setting_info(),
                BTreeMap::from([
                    (
                        "constraint_values".to_string(),
                        ProviderValue::List(vec![
                            ProviderValue::Label(os_label),
                            ProviderValue::Label(cpu_label),
                        ]),
                    ),
                    ("values".to_string(), ProviderValue::Dict(BTreeMap::new())),
                ]),
            );
        }
        _ => return None,
    }
    Some(AnalysisResult {
        providers,
        actions: Vec::new(),
        maps: Vec::new(),
        dynamics: Vec::new(),
        incompatible: false,
        has_transitive_validations: false,
    })
}

/// Collects all `select()` condition targets referenced by `decl`'s attrs and compatibility fields.
pub fn gather_config_prereqs(
    session: &Session,
    decl: &TargetDecl,
    _rule: &RuleValue,
) -> Result<Vec<(String, CanonicalLabel)>> {
    let mut conditions = BTreeSet::new();
    for val in decl.attrs.values() {
        collect_select_conditions(val, &mut conditions);
    }
    if let Some(compat) = &decl.target_compatible_with {
        collect_select_conditions(compat, &mut conditions);
    }
    if let Some(exec_compat) = &decl.exec_compatible_with {
        collect_select_conditions(exec_compat, &mut conditions);
    }
    let mut select_conds = Vec::new();
    for raw in conditions {
        if raw != DEFAULT_SELECT_KEY {
            let target = session.resolve_dep_label(&decl.label, &raw)?.target;
            select_conds.push((raw, target));
        }
    }
    Ok(select_conds)
}

/// Recursively collects every condition key occurring inside `select()` expressions.
pub fn collect_select_conditions(raw: &RawAttrValue, out: &mut BTreeSet<String>) {
    match raw {
        RawAttrValue::Select(SelectExpr { branches }) => {
            for (cond, val) in branches {
                out.insert(cond.clone());
                collect_select_conditions(val, out);
            }
        }
        RawAttrValue::Concat(parts) | RawAttrValue::List(parts) => {
            for part in parts {
                collect_select_conditions(part, out);
            }
        }
        RawAttrValue::Dict(entries) => {
            for val in entries.values() {
                collect_select_conditions(val, out);
            }
        }
        _ => {}
    }
}

/// Resolves a resolved `target_compatible_with` / `exec_compatible_with` value into constraint labels.
pub fn collect_compat_labels(
    session: &Session,
    owner: &CanonicalLabel,
    raw: Option<&RawAttrValue>,
) -> Result<Vec<CanonicalLabel>> {
    let Some(RawAttrValue::List(items)) = raw else {
        return Ok(Vec::new());
    };
    let mut labels = Vec::with_capacity(items.len());
    for item in items {
        if let RawAttrValue::Str(text) = item {
            labels.push(session.resolve_dep_label(owner, text)?.target);
        }
    }
    Ok(labels)
}

/// Converts a `ConfigSettingInfo` provider field map into a `ConfigSettingSpec`.
pub fn config_setting_from_fields(
    fields: &BTreeMap<String, ProviderValue>,
) -> Result<ConfigSettingSpec> {
    let mut constraint_values = BTreeSet::new();
    if let Some(ProviderValue::List(items)) = fields.get("constraint_values") {
        for item in items {
            if let ProviderValue::Label(label) = item {
                constraint_values.insert(label.clone());
            }
        }
    }
    let mut config_values: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    if let Some(ProviderValue::Dict(entries)) = fields.get("values") {
        for (full_key, val) in entries {
            let ProviderValue::Str(expected) = val else {
                continue;
            };
            let Some((section, key)) = full_key.split_once('.') else {
                bail!("config_setting value key '{full_key}' must have form 'section.key'");
            };
            config_values
                .entry(section.to_string())
                .or_default()
                .insert(key.to_string(), expected.clone());
        }
    }
    Ok(ConfigSettingSpec {
        constraint_values,
        config_values,
    })
}

/// Resolves omitted `AttrKind::ToolchainDep` attributes from the session's `ToolchainRegistry`.
pub fn resolve_missing_toolchain_deps(
    session: &Session,
    decl: &TargetDecl,
    rule: &RuleValue,
    resolved_attrs: &mut BTreeMap<String, RawAttrValue>,
    stack: &CallStack,
) -> Result<()> {
    let mut missing = Vec::new();
    for (attr_name, spec) in &rule.attrs {
        if resolved_attrs.contains_key(attr_name) {
            continue;
        }
        let required_providers = match &spec.kind {
            AttrKind::ToolchainDep { providers } => providers.clone(),
            _ => continue,
        };
        missing.push((attr_name.clone(), required_providers));
    }
    if missing.is_empty() {
        return Ok(());
    }
    let registry = ensure_toolchain_registry(session, stack)?;
    let explicit_type = resolved_attrs
        .get("toolchain_type")
        .and_then(|val| match val {
            RawAttrValue::Str(raw) => session.resolve_dep_label(&decl.label, raw).ok(),
            _ => None,
        })
        .map(|label_ref| label_ref.target);
    let exec_cfg = session.exec_config_id();
    for (attr_name, required_providers) in missing {
        let chosen = if let Some(tc_type) = &explicit_type {
            registry.resolve_first(tc_type, &session.config).cloned()
        } else {
            find_matching_toolchain_by_providers(
                session,
                registry,
                &required_providers,
                &exec_cfg,
                stack,
            )?
        };
        let Some(label) = chosen else {
            bail!(
                "no compatible toolchain registered for attribute '{attr_name}' on '{}'",
                decl.label.canonical()
            );
        };
        resolved_attrs.insert(attr_name, RawAttrValue::Str(label.canonical()));
    }
    Ok(())
}

fn ensure_toolchain_registry<'a>(
    session: &'a Session,
    stack: &CallStack,
) -> Result<&'a ToolchainRegistry> {
    if let Some(existing) = session.toolchain_registry.get() {
        return Ok(existing);
    }
    let mut registry = ToolchainRegistry::new();
    for label in &session.toolchain_candidates {
        let (decl, _) = session.demand_target_decl(label, stack)?;
        let toolchain_type = match decl.attrs.get("toolchain_type") {
            Some(RawAttrValue::Str(raw)) => session.resolve_dep_label(label, raw)?.target,
            _ => label.clone(),
        };
        let exec_compatible_with =
            collect_compat_labels(session, label, decl.exec_compatible_with.as_ref())?;
        let target_compatible_with =
            collect_compat_labels(session, label, decl.target_compatible_with.as_ref())?;
        registry.register(ToolchainSpec {
            label: label.clone(),
            toolchain_type,
            exec_compatible_with,
            target_compatible_with,
        });
    }
    let _ = session.toolchain_registry.set(registry);
    Ok(session
        .toolchain_registry
        .get()
        .expect("toolchain registry initialized"))
}

fn find_matching_toolchain_by_providers(
    session: &Session,
    registry: &ToolchainRegistry,
    required_providers: &[ProviderRef],
    exec_cfg: &ConfigId,
    stack: &CallStack,
) -> Result<Option<CanonicalLabel>> {
    let required_ids: Vec<CanonicalProviderId> = required_providers
        .iter()
        .map(ProviderRef::resolve)
        .collect::<Result<_>>()?;
    for spec in registry.entries() {
        let exec_ok = spec
            .exec_compatible_with
            .iter()
            .all(|c| session.config.exec_platform.constraints.contains(c));
        let target_ok = spec
            .target_compatible_with
            .iter()
            .all(|c| session.config.target_platform.constraints.contains(c));
        if !exec_ok || !target_ok {
            continue;
        }
        let (analysis, _) = session.demand_target_analysis(
            &ConfiguredLabel {
                target: spec.label.clone(),
                config: exec_cfg.clone(),
            },
            stack,
        )?;
        if analysis.incompatible {
            continue;
        }
        if required_ids
            .iter()
            .all(|prov| analysis.providers.contains(prov))
        {
            return Ok(Some(spec.label.clone()));
        }
    }
    Ok(None)
}
