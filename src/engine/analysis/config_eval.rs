use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::bail;

use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::DEFAULT_SELECT_KEY;
use crate::config::select::resolve_attr_value;
use crate::config::toolchain::ToolchainRegistry;
use crate::config::toolchain::ToolchainSpec;
use crate::config::toolchain::is_compatible;
use crate::engine::CommandSession;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::make_edge;
use crate::model::AnalysisResult;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::SelectExpr;
use crate::model::TargetDecl;
use crate::starlark::AttrKind;
use crate::starlark::ProviderRef;
use crate::starlark::RuleValue;

/// Built-in constraint label repository handled without requiring a `BUILD` file on disk.
pub const WELD_VIRTUAL_REPO: &str = "weld";

/// Resolved toolchain registry paired with the DICE prerequisite records read for each candidate.
pub struct ResolvedToolchainRegistry {
    pub registry: ToolchainRegistry,
    pub prereqs: BTreeMap<CanonicalLabel, Vec<NodeRecord>>,
}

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
                BTreeMap::from([("label".to_string(), ProviderValue::label(label.clone()))]),
            );
        }
        ("cpu", "cpu") => {
            providers.insert(
                CanonicalProviderId::constraint_setting_info(),
                BTreeMap::from([("label".to_string(), ProviderValue::label(label.clone()))]),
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
                    ("label".to_string(), ProviderValue::label(label.clone())),
                    ("setting".to_string(), ProviderValue::label(setting)),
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
                    ("label".to_string(), ProviderValue::label(canonical_cpu)),
                    ("setting".to_string(), ProviderValue::label(setting)),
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
                            ProviderValue::label(os_label),
                            ProviderValue::label(cpu_label),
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
    session: &CommandSession<'_>,
    decl: &TargetDecl,
    _rule: &RuleValue,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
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
            let target = session
                .resolve_dep_label_tracked(&decl.label, &raw, alias_reads)?
                .target;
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
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: Option<&RawAttrValue>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
) -> Result<Vec<CanonicalLabel>> {
    let Some(RawAttrValue::List(items)) = raw else {
        return Ok(Vec::new());
    };
    let mut labels = Vec::with_capacity(items.len());
    for item in items {
        if let RawAttrValue::Str(text) = item {
            labels.push(normalize_constraint_label(
                session
                    .resolve_dep_label_tracked(owner, text, alias_reads)?
                    .target,
            ));
        }
    }
    Ok(labels)
}

/// Converts a `ConfigSettingInfo` or `ConstraintValueInfo` analysis result into a `ConfigSettingSpec`.
pub(super) fn config_setting_from_analysis(
    raw_cond: &str,
    cond_label: &CanonicalLabel,
    analysis: &AnalysisResult,
) -> Result<ConfigSettingSpec> {
    if let Some(fields) = analysis
        .providers
        .get(&CanonicalProviderId::config_setting_info())
    {
        return config_setting_from_fields(fields);
    }
    if let Some(fields) = analysis
        .providers
        .get(&CanonicalProviderId::constraint_value_info())
        && let Some(ProviderValue::Label { label, .. }) = fields.get("label")
    {
        return Ok(ConfigSettingSpec {
            constraint_values: BTreeSet::from([label.clone()]),
            config_values: BTreeMap::new(),
        });
    }
    bail!(
        "select condition '{raw_cond}' ({}) does not provide ConfigSettingInfo or ConstraintValueInfo",
        cond_label.canonical()
    )
}

/// Converts a `ConfigSettingInfo` provider field map into a `ConfigSettingSpec`.
pub fn config_setting_from_fields(
    fields: &BTreeMap<String, ProviderValue>,
) -> Result<ConfigSettingSpec> {
    let mut constraint_values = BTreeSet::new();
    if let Some(ProviderValue::List(items)) = fields.get("constraint_values") {
        for item in items {
            if let ProviderValue::Label { label, .. } = item {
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

/// Resolves omitted `AttrKind::ToolchainDep` attributes from the session's `ToolchainRegistry`,
/// recording `TargetDecl`, `RepoToolchains`, and probed `TargetAnalysis` edges for every candidate inspected.
pub fn resolve_missing_toolchain_deps(
    session: &CommandSession<'_>,
    decl: &TargetDecl,
    rule: &RuleValue,
    resolved_attrs: &mut BTreeMap<String, RawAttrValue>,
    edges: &mut Vec<Edge>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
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
            RawAttrValue::Str(raw) => session
                .resolve_dep_label_tracked(&decl.label, raw, alias_reads)
                .ok(),
            _ => None,
        })
        .map(|label_ref| label_ref.target);
    let exec_cfg = session.exec_config_id();
    for (attr_name, required_providers) in missing {
        let chosen = if let Some(tc_type) = &explicit_type {
            find_matching_toolchain_by_type(session, registry, tc_type, edges, stack)?
        } else {
            find_matching_toolchain_by_providers(
                session,
                registry,
                &required_providers,
                &exec_cfg,
                edges,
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

fn normalize_constraint_label(label: CanonicalLabel) -> CanonicalLabel {
    if label.repo.as_str() == WELD_VIRTUAL_REPO && label.package == "cpu" && label.name == "aarch64"
    {
        return CanonicalLabel {
            name: "arm64".to_string(),
            ..label
        };
    }
    label
}

fn ensure_toolchain_registry<'a, 'rt>(
    session: &'a CommandSession<'rt>,
    stack: &CallStack,
) -> Result<&'a ResolvedToolchainRegistry> {
    if let Some(existing) = session.toolchain_registry.get() {
        return Ok(existing);
    }
    let exec_config = session.config.for_exec();
    let mut registry = ToolchainRegistry::new();
    let mut prereqs_by_label = BTreeMap::new();
    for label in &session.toolchain_candidates {
        let mut prereqs = Vec::new();
        let mut seen_prereqs = BTreeSet::new();
        let (decl, _) = session.demand_target_decl(label, stack)?;
        let (rule, _, rule_bzl_rec) = session.lookup_rule(&decl.rule, stack)?;
        if let Some(bzl_rec) = rule_bzl_rec {
            push_unique_prereq(&mut prereqs, &mut seen_prereqs, bzl_rec);
        }
        let mut tc_alias_reads = BTreeSet::new();
        let toolchain_type = match decl.attrs.get("toolchain_type") {
            Some(RawAttrValue::Str(raw)) => {
                session
                    .resolve_dep_label_tracked(label, raw, &mut tc_alias_reads)?
                    .target
            }
            _ => label.clone(),
        };
        let mut exec_compatible_with = resolve_compat_labels_with_select(
            session,
            label,
            decl.exec_compatible_with.as_ref(),
            &exec_config,
            stack,
            &mut tc_alias_reads,
            &mut prereqs,
            &mut seen_prereqs,
        )?;
        for raw_rule_exec in &rule.exec_compatible_with {
            exec_compatible_with.push(normalize_constraint_label(
                session
                    .resolve_dep_label_tracked(label, raw_rule_exec, &mut tc_alias_reads)?
                    .target,
            ));
        }
        let target_compatible_with = resolve_compat_labels_with_select(
            session,
            label,
            decl.target_compatible_with.as_ref(),
            &session.config,
            stack,
            &mut tc_alias_reads,
            &mut prereqs,
            &mut seen_prereqs,
        )?;
        for (alias_repo, alias) in tc_alias_reads {
            let alias_rec = session.demand_node(
                &Key::RepoAlias {
                    repo: alias_repo,
                    alias,
                },
                stack,
            )?;
            push_unique_prereq(&mut prereqs, &mut seen_prereqs, alias_rec);
        }
        prereqs_by_label.insert(label.clone(), prereqs);
        registry.register(ToolchainSpec {
            label: label.clone(),
            toolchain_type,
            exec_compatible_with,
            target_compatible_with,
        });
    }
    let _ = session.toolchain_registry.set(ResolvedToolchainRegistry {
        registry,
        prereqs: prereqs_by_label,
    });
    Ok(session
        .toolchain_registry
        .get()
        .expect("toolchain registry initialized"))
}

fn push_unique_prereq(
    prereqs: &mut Vec<NodeRecord>,
    seen: &mut BTreeSet<Vec<u8>>,
    rec: NodeRecord,
) {
    if seen.insert(rec.key.clone()) {
        prereqs.push(rec);
    }
}

fn append_toolchain_prereqs(
    edges: &mut Vec<Edge>,
    resolved: &ResolvedToolchainRegistry,
    label: &CanonicalLabel,
) {
    if let Some(prereqs) = resolved.prereqs.get(label) {
        for rec in prereqs {
            edges.push(make_edge(edges.len(), rec));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_compat_labels_with_select(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: Option<&RawAttrValue>,
    config: &ConfigContext,
    stack: &CallStack,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    prereqs: &mut Vec<NodeRecord>,
    seen_prereqs: &mut BTreeSet<Vec<u8>>,
) -> Result<Vec<CanonicalLabel>> {
    let Some(expr) = raw else {
        return Ok(Vec::new());
    };
    let mut conditions = BTreeSet::new();
    collect_select_conditions(expr, &mut conditions);
    let mut settings = BTreeMap::new();
    let cfg_id = config.config_id();
    for cond in conditions {
        if cond == DEFAULT_SELECT_KEY {
            continue;
        }
        let cond_label = session
            .resolve_dep_label_tracked(owner, &cond, alias_reads)?
            .target;
        let (analysis, cond_rec) = session.demand_target_analysis(
            &ConfiguredLabel {
                target: cond_label.clone(),
                config: cfg_id.clone(),
            },
            stack,
        )?;
        push_unique_prereq(prereqs, seen_prereqs, cond_rec);
        let spec = config_setting_from_analysis(&cond, &cond_label, &analysis)?;
        for (section, entries) in &spec.config_values {
            for key in entries.keys() {
                let cfg_rec = session.demand_node(
                    &Key::ConfigValue {
                        repo: None,
                        section: section.clone(),
                        key: key.clone(),
                    },
                    stack,
                )?;
                push_unique_prereq(prereqs, seen_prereqs, cfg_rec);
            }
        }
        settings.insert(cond.clone(), spec);
    }
    let resolved = resolve_attr_value(expr, &settings, config)?;
    collect_compat_labels(session, owner, Some(&resolved), alias_reads)
}

fn find_matching_toolchain_by_type(
    session: &CommandSession<'_>,
    resolved: &ResolvedToolchainRegistry,
    toolchain_type: &CanonicalLabel,
    edges: &mut Vec<Edge>,
    stack: &CallStack,
) -> Result<Option<CanonicalLabel>> {
    let tc_rec = session.demand_node(&Key::RepoToolchains, stack)?;
    edges.push(make_edge(edges.len(), &tc_rec));
    for spec in resolved.registry.entries() {
        let (_, decl_rec) = session.demand_target_decl(&spec.label, stack)?;
        edges.push(make_edge(edges.len(), &decl_rec));
        append_toolchain_prereqs(edges, resolved, &spec.label);
        if spec.toolchain_type == *toolchain_type && is_compatible(spec, &session.config) {
            return Ok(Some(spec.label.clone()));
        }
    }
    Ok(None)
}

fn find_matching_toolchain_by_providers(
    session: &CommandSession<'_>,
    resolved: &ResolvedToolchainRegistry,
    required_providers: &[ProviderRef],
    exec_cfg: &ConfigId,
    edges: &mut Vec<Edge>,
    stack: &CallStack,
) -> Result<Option<CanonicalLabel>> {
    let tc_rec = session.demand_node(&Key::RepoToolchains, stack)?;
    edges.push(make_edge(edges.len(), &tc_rec));
    let required_ids: Vec<CanonicalProviderId> = required_providers
        .iter()
        .map(ProviderRef::resolve)
        .collect::<Result<_>>()?;
    for spec in resolved.registry.entries() {
        let (_, decl_rec) = session.demand_target_decl(&spec.label, stack)?;
        edges.push(make_edge(edges.len(), &decl_rec));
        append_toolchain_prereqs(edges, resolved, &spec.label);
        if !is_compatible(spec, &session.config) {
            continue;
        }
        let configured = ConfiguredLabel {
            target: spec.label.clone(),
            config: exec_cfg.clone(),
        };
        let encoded = Key::TargetAnalysis {
            label: configured.clone(),
        }
        .encode();
        if stack.active.contains(&encoded) {
            continue;
        }
        let (analysis, tc_rec) = session.demand_target_analysis(&configured, stack)?;
        edges.push(make_edge(edges.len(), &tc_rec));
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
