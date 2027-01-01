use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::anyhow;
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
use crate::engine::scheduler::format_encoded_cycle;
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
use crate::model::Value;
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
        ("os", "os") | ("cpu", "cpu") => {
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
    let Some(value) = raw else {
        return Ok(Vec::new());
    };
    if matches!(value, RawAttrValue::None) {
        return Ok(Vec::new());
    }
    let RawAttrValue::List(items) = value else {
        bail!(
            "compatibility attribute on '{}' must be a list of labels",
            owner.canonical()
        );
    };
    let mut labels = Vec::with_capacity(items.len());
    for item in items {
        let RawAttrValue::Str(text) = item else {
            bail!(
                "compatibility attribute entry on '{}' must be a label string",
                owner.canonical()
            );
        };
        labels.push(
            session
                .resolve_dep_label_tracked(owner, text, alias_reads)?
                .target,
        );
    }
    Ok(labels)
}

/// Extracts the canonical `ConstraintValueInfo.label` from `analysis`, bailing if the provider is absent.
pub(super) fn constraint_value_label(
    analysis: &AnalysisResult,
    compat_label: &CanonicalLabel,
    attr_name: &str,
) -> Result<Option<CanonicalLabel>> {
    let Some(fields) = analysis
        .providers
        .get(&CanonicalProviderId::constraint_value_info())
    else {
        bail!(
            "{attr_name} entry '{}' does not provide ConstraintValueInfo",
            compat_label.canonical()
        );
    };
    Ok(match fields.get("label") {
        Some(ProviderValue::Label { label, .. }) => Some(label.clone()),
        _ => None,
    })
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
    match fields.get("constraint_values") {
        None | Some(ProviderValue::None) => {}
        Some(ProviderValue::List(items)) => {
            for item in items {
                let ProviderValue::Label { label, .. } = item else {
                    bail!("config_setting constraint_values entry must be a label");
                };
                constraint_values.insert(label.clone());
            }
        }
        Some(_) => bail!("config_setting constraint_values must be a list of labels"),
    }
    let mut config_values: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    match fields.get("values") {
        None | Some(ProviderValue::None) => {}
        Some(ProviderValue::Dict(entries)) => {
            for (full_key, val) in entries {
                let ProviderValue::Str(expected) = val else {
                    bail!("config_setting value for '{full_key}' must be a string");
                };
                let (section, key) = full_key
                    .split_once('.')
                    .filter(|(s, k)| !s.is_empty() && !k.is_empty() && !k.contains('.'))
                    .ok_or_else(|| {
                        anyhow!(
                            "config_setting value key '{full_key}' must have form 'section.key'"
                        )
                    })?;
                config_values
                    .entry(section.to_string())
                    .or_default()
                    .insert(key.to_string(), expected.clone());
            }
        }
        Some(_) => bail!("config_setting values must be a dict"),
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
    let missing: Vec<(&str, &[ProviderRef])> = rule
        .attrs
        .iter()
        .filter_map(|(attr_name, spec)| {
            if resolved_attrs.contains_key(attr_name) {
                return None;
            }
            match &spec.kind {
                AttrKind::ToolchainDep { providers } => {
                    Some((attr_name.as_str(), providers.as_slice()))
                }
                _ => None,
            }
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let registry = ensure_toolchain_registry(session, stack)?;
    let explicit_type = match resolved_attrs.get("toolchain_type") {
        None | Some(RawAttrValue::None) => None,
        Some(RawAttrValue::Str(raw)) => Some(
            session
                .resolve_dep_label_tracked(&decl.label, raw, alias_reads)?
                .target,
        ),
        Some(_) => bail!(
            "toolchain_type attribute on '{}' must be a label string",
            decl.label.canonical()
        ),
    };
    let tc_rec = session.demand_node(&Key::RepoToolchains, stack)?;
    edges.push(make_edge(edges.len(), &tc_rec));
    let exec_cfg = session.exec_config_id();
    let mut recorded_candidates = BTreeSet::new();
    for (attr_name, required_providers) in missing {
        let chosen = match &explicit_type {
            Some(tc_type) => probe_compatible_toolchain(
                session,
                registry,
                &mut recorded_candidates,
                edges,
                |spec, _| Ok(spec.toolchain_type == *tc_type),
            )?,
            None => {
                let required_ids: Vec<CanonicalProviderId> = required_providers
                    .iter()
                    .map(ProviderRef::resolve)
                    .collect::<Result<_>>()?;
                probe_compatible_toolchain(
                    session,
                    registry,
                    &mut recorded_candidates,
                    edges,
                    |spec, probe_edges| {
                        toolchain_provides_all(
                            session,
                            spec,
                            &exec_cfg,
                            &required_ids,
                            probe_edges,
                            stack,
                        )
                    },
                )?
            }
        };
        let Some(label) = chosen else {
            bail!(
                "no compatible toolchain registered for attribute '{attr_name}' on '{}'",
                decl.label.canonical()
            );
        };
        resolved_attrs.insert(attr_name.to_string(), RawAttrValue::Str(label.canonical()));
    }
    Ok(())
}

struct PrereqCollector {
    records: Vec<NodeRecord>,
    seen: BTreeSet<Vec<u8>>,
}

impl PrereqCollector {
    fn new() -> Self {
        Self {
            records: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    fn push(&mut self, rec: NodeRecord) {
        if self.seen.insert(rec.key.clone()) {
            self.records.push(rec);
        }
    }
}

fn ensure_toolchain_registry<'a, 'rt>(
    session: &'a CommandSession<'rt>,
    stack: &CallStack,
) -> Result<&'a ResolvedToolchainRegistry> {
    if let Some(existing) = session.toolchain_registry.get() {
        return Ok(existing);
    }
    let exec_config = session.config.for_exec();
    let exec_cfg = session.exec_config_id();
    let target_cfg = session.target_config_id();
    let mut registry = ToolchainRegistry::new();
    let mut prereqs_by_label = BTreeMap::new();
    for label in &session.toolchain_candidates {
        let (spec, prereqs) = resolve_toolchain_candidate(
            session,
            label,
            &exec_config,
            &exec_cfg,
            &target_cfg,
            stack,
        )?;
        prereqs_by_label.insert(label.clone(), prereqs);
        registry.register(spec);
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

fn resolve_toolchain_candidate(
    session: &CommandSession<'_>,
    label: &CanonicalLabel,
    exec_config: &ConfigContext,
    exec_cfg: &ConfigId,
    target_cfg: &ConfigId,
    stack: &CallStack,
) -> Result<(ToolchainSpec, Vec<NodeRecord>)> {
    let mut prereqs = PrereqCollector::new();
    let (decl, decl_rec) = session.demand_target_decl(label, stack)?;
    prereqs.push(decl_rec);
    let (rule, _, rule_bzl_rec) = session.lookup_rule(&decl.rule, stack)?;
    if let Some(bzl_rec) = rule_bzl_rec {
        prereqs.push(bzl_rec);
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
    let mut exec_compat_raw = resolve_compat_labels_with_select(
        session,
        label,
        decl.exec_compatible_with.as_ref(),
        exec_config,
        stack,
        &mut tc_alias_reads,
        &mut prereqs,
    )?;
    for raw_rule_exec in &rule.exec_compatible_with {
        exec_compat_raw.push(
            session
                .resolve_dep_label_tracked(label, raw_rule_exec, &mut tc_alias_reads)?
                .target,
        );
    }
    let target_compat_raw = resolve_compat_labels_with_select(
        session,
        label,
        decl.target_compatible_with.as_ref(),
        &session.config,
        stack,
        &mut tc_alias_reads,
        &mut prereqs,
    )?;
    let exec_compatible_with = resolve_constraint_values(
        session,
        &exec_compat_raw,
        exec_cfg,
        "exec_compatible_with",
        stack,
        &mut prereqs,
    )?;
    let target_compatible_with = resolve_constraint_values(
        session,
        &target_compat_raw,
        target_cfg,
        "target_compatible_with",
        stack,
        &mut prereqs,
    )?;
    for (repo, alias) in tc_alias_reads {
        prereqs.push(session.demand_node(&Key::RepoAlias { repo, alias }, stack)?);
    }
    Ok((
        ToolchainSpec {
            label: label.clone(),
            toolchain_type,
            exec_compatible_with,
            target_compatible_with,
        },
        prereqs.records,
    ))
}

fn resolve_constraint_values(
    session: &CommandSession<'_>,
    labels: &[CanonicalLabel],
    config_id: &ConfigId,
    attr_name: &str,
    stack: &CallStack,
    prereqs: &mut PrereqCollector,
) -> Result<Vec<CanonicalLabel>> {
    let mut resolved = Vec::with_capacity(labels.len());
    for compat_label in labels {
        let configured = ConfiguredLabel {
            target: compat_label.clone(),
            config: config_id.clone(),
        };
        let encoded = Key::TargetAnalysis {
            label: configured.clone(),
        }
        .encode();
        if stack.active.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_encoded_cycle(&stack.stack, &encoded)
            );
        }
        let rec = session.demand_target_analysis_iterative(&configured, stack)?;
        let Some(Value::TargetAnalysis(analysis)) = rec.value.as_deref() else {
            bail!(
                "invalid TargetAnalysis value for '{}'",
                compat_label.canonical()
            );
        };
        if let Some(canonical_val) = constraint_value_label(analysis, compat_label, attr_name)? {
            resolved.push(canonical_val);
        }
        prereqs.push(rec);
    }
    Ok(resolved)
}

fn resolve_compat_labels_with_select(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: Option<&RawAttrValue>,
    config: &ConfigContext,
    stack: &CallStack,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    prereqs: &mut PrereqCollector,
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
        let cond_rec = session.demand_target_analysis_iterative(
            &ConfiguredLabel {
                target: cond_label.clone(),
                config: cfg_id.clone(),
            },
            stack,
        )?;
        let Some(Value::TargetAnalysis(analysis)) = cond_rec.value.as_deref() else {
            bail!(
                "invalid TargetAnalysis value for '{}'",
                cond_label.canonical()
            );
        };
        let spec = config_setting_from_analysis(&cond, &cond_label, analysis)?;
        prereqs.push(cond_rec);
        for (section, entries) in &spec.config_values {
            for key in entries.keys() {
                prereqs.push(session.demand_node(
                    &Key::ConfigValue {
                        repo: None,
                        section: section.clone(),
                        key: key.clone(),
                    },
                    stack,
                )?);
            }
        }
        settings.insert(cond, spec);
    }
    let resolved = resolve_attr_value(expr, &settings, config)?;
    collect_compat_labels(session, owner, Some(&resolved), alias_reads)
}

fn probe_compatible_toolchain<'a>(
    session: &CommandSession<'_>,
    resolved: &'a ResolvedToolchainRegistry,
    recorded_candidates: &mut BTreeSet<&'a CanonicalLabel>,
    edges: &mut Vec<Edge>,
    mut predicate: impl FnMut(&ToolchainSpec, &mut Vec<Edge>) -> Result<bool>,
) -> Result<Option<CanonicalLabel>> {
    for spec in resolved.registry.entries() {
        if recorded_candidates.insert(&spec.label)
            && let Some(prereqs) = resolved.prereqs.get(&spec.label)
        {
            for rec in prereqs {
                edges.push(make_edge(edges.len(), rec));
            }
        }
        if is_compatible(spec, &session.config) && predicate(spec, edges)? {
            return Ok(Some(spec.label.clone()));
        }
    }
    Ok(None)
}

fn toolchain_provides_all(
    session: &CommandSession<'_>,
    spec: &ToolchainSpec,
    exec_cfg: &ConfigId,
    required_ids: &[CanonicalProviderId],
    edges: &mut Vec<Edge>,
    stack: &CallStack,
) -> Result<bool> {
    let configured = ConfiguredLabel {
        target: spec.label.clone(),
        config: exec_cfg.clone(),
    };
    let encoded = Key::TargetAnalysis {
        label: configured.clone(),
    }
    .encode();
    if stack.active.contains(&encoded) {
        return Ok(false);
    }
    let rec = session.demand_target_analysis_iterative(&configured, stack)?;
    edges.push(make_edge(edges.len(), &rec));
    let Some(Value::TargetAnalysis(analysis)) = rec.value.as_deref() else {
        bail!(
            "invalid TargetAnalysis value for '{}'",
            spec.label.canonical()
        );
    };
    Ok(!analysis.incompatible
        && required_ids
            .iter()
            .all(|prov| analysis.providers.contains(prov)))
}
