use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::config::WELD_VIRTUAL_REPO;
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
use crate::starlark::AttrKind;
use crate::starlark::ProviderRef;
use crate::starlark::RuleValue;

/// Resolved toolchain registry paired with the DICE prerequisite records read for each candidate.
pub struct ResolvedToolchainRegistry {
    pub registry: ToolchainRegistry,
    pub prereqs: BTreeMap<CanonicalLabel, Vec<NodeRecord>>,
}

/// Returns a synthetic `AnalysisResult` for built-in `@weld//os:*`, `@weld//cpu:*`, and `@weld//platforms:*` targets.
pub(super) fn virtual_weld_target(label: &CanonicalLabel) -> Option<AnalysisResult> {
    if label.repo.as_str() != WELD_VIRTUAL_REPO {
        return None;
    }
    let weld_label = |pkg: &str, name: &str| CanonicalLabel {
        repo: label.repo.clone(),
        package: pkg.to_string(),
        name: name.to_string(),
    };
    let mut providers = ProviderMap::new();
    match (label.package.as_str(), label.name.as_str()) {
        ("os", "os") | ("cpu", "cpu") => {
            providers.insert(
                CanonicalProviderId::constraint_setting_info(),
                BTreeMap::from([("label".to_string(), ProviderValue::label(label.clone()))]),
            );
        }
        ("os", "linux" | "macos" | "windows") => {
            insert_constraint_value(&mut providers, label.clone(), weld_label("os", "os"));
        }
        ("cpu", name @ ("x86_64" | "arm64" | "aarch64")) => {
            let cpu = if name == "aarch64" { "arm64" } else { name };
            insert_constraint_value(
                &mut providers,
                weld_label("cpu", cpu),
                weld_label("cpu", "cpu"),
            );
        }
        (
            "platforms",
            name @ ("linux_x86_64" | "linux_arm64" | "macos_x86_64" | "macos_arm64"
            | "windows_x86_64" | "windows_arm64"),
        ) => {
            let (os_name, cpu_name) = name.split_once('_')?;
            providers.insert(
                CanonicalProviderId::config_setting_info(),
                BTreeMap::from([
                    (
                        "constraint_values".to_string(),
                        ProviderValue::List(vec![
                            ProviderValue::label(weld_label("os", os_name)),
                            ProviderValue::label(weld_label("cpu", cpu_name)),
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
pub(super) fn gather_config_prereqs(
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

/// Resolves a resolved `target_compatible_with` / `exec_compatible_with` value into constraint labels.
pub(super) fn collect_compat_labels(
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

pub(super) fn resolve_rule_exec_compat(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw_labels: &[String],
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    out: &mut Vec<CanonicalLabel>,
) -> Result<()> {
    for raw in raw_labels {
        out.push(
            session
                .resolve_dep_label_tracked(owner, raw, alias_reads)?
                .target,
        );
    }
    Ok(())
}

/// Extracts the canonical `ConstraintValueInfo.label` from `analysis`, bailing if invalid or absent.
pub(super) fn constraint_value_label(
    analysis: &AnalysisResult,
    compat_label: &CanonicalLabel,
    attr_name: &str,
) -> Result<CanonicalLabel> {
    let Some(fields) = analysis
        .providers
        .get(&CanonicalProviderId::constraint_value_info())
    else {
        bail!(
            "{attr_name} entry '{}' does not provide ConstraintValueInfo",
            compat_label.canonical()
        );
    };
    match fields.get("label") {
        Some(ProviderValue::Label { label, .. }) => Ok(label.clone()),
        _ => bail!(
            "{attr_name} entry '{}' has invalid ConstraintValueInfo.label",
            compat_label.canonical()
        ),
    }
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

/// Resolves omitted `AttrKind::ToolchainDep` attributes from the session's `ToolchainRegistry`,
/// recording `TargetDecl`, `RepoToolchains`, and probed `TargetAnalysis` edges for every candidate inspected.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_missing_toolchain_deps(
    session: &CommandSession<'_>,
    decl: &TargetDecl,
    rule: &RuleValue,
    target_config: &ConfigContext,
    target_cfg: &ConfigId,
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
    let registry = ensure_toolchain_registry(session, target_config, target_cfg, stack)?;
    let explicit_type = parse_toolchain_type(
        session,
        &decl.label,
        resolved_attrs.get("toolchain_type"),
        alias_reads,
    )?;
    let tc_rec = session.demand_node(&Key::RepoToolchains, stack)?;
    edges.push(make_edge(edges.len(), &tc_rec));
    let exec_cfg = session.exec_config_id();
    let mut recorded_candidates = BTreeSet::new();
    let mut probed_analyses = BTreeMap::new();
    for (attr_name, required_providers) in missing {
        let required_ids: Vec<CanonicalProviderId> = required_providers
            .iter()
            .map(ProviderRef::resolve)
            .collect::<Result<_>>()?;
        let chosen = probe_compatible_toolchain(
            session,
            registry,
            target_config,
            &exec_cfg,
            explicit_type.as_ref(),
            &required_ids,
            &mut recorded_candidates,
            &mut probed_analyses,
            edges,
            stack,
        )?;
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

fn insert_constraint_value(
    providers: &mut ProviderMap,
    value_label: CanonicalLabel,
    setting_label: CanonicalLabel,
) {
    providers.insert(
        CanonicalProviderId::constraint_value_info(),
        BTreeMap::from([
            ("label".to_string(), ProviderValue::label(value_label)),
            ("setting".to_string(), ProviderValue::label(setting_label)),
        ]),
    );
}

fn collect_select_conditions(raw: &RawAttrValue, out: &mut BTreeSet<String>) {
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

fn config_setting_from_fields(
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

fn parse_toolchain_type(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    raw: Option<&RawAttrValue>,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
) -> Result<Option<CanonicalLabel>> {
    match raw {
        None | Some(RawAttrValue::None) => Ok(None),
        Some(RawAttrValue::Str(raw_label)) => Ok(Some(
            session
                .resolve_dep_label_tracked(owner, raw_label, alias_reads)?
                .target,
        )),
        Some(_) => bail!(
            "toolchain_type attribute on '{}' must be a label string",
            owner.canonical()
        ),
    }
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
    target_config: &ConfigContext,
    target_cfg: &ConfigId,
    stack: &CallStack,
) -> Result<&'a ResolvedToolchainRegistry> {
    let slot = if *target_cfg == session.exec_config_id {
        &session.exec_toolchain_registry
    } else {
        &session.toolchain_registry
    };
    if let Some(existing) = slot.get() {
        return Ok(existing);
    }
    let exec_config = session.config.for_exec();
    let exec_cfg = session.exec_config_id();
    let mut registry = ToolchainRegistry::new();
    let mut prereqs_by_label = BTreeMap::new();
    for label in &session.toolchain_candidates {
        let (spec, prereqs) = resolve_toolchain_candidate(
            session,
            label,
            &exec_config,
            &exec_cfg,
            target_config,
            target_cfg,
            stack,
        )?;
        prereqs_by_label.insert(label.clone(), prereqs);
        registry.register(spec);
    }
    let _ = slot.set(ResolvedToolchainRegistry {
        registry,
        prereqs: prereqs_by_label,
    });
    Ok(slot.get().expect("toolchain registry initialized"))
}

fn resolve_toolchain_candidate(
    session: &CommandSession<'_>,
    label: &CanonicalLabel,
    exec_config: &ConfigContext,
    exec_cfg: &ConfigId,
    target_config: &ConfigContext,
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
    let resolved_tc_type = decl
        .attrs
        .get("toolchain_type")
        .map(|expr| {
            resolve_attr_with_select(
                session,
                label,
                expr,
                target_config,
                stack,
                &mut tc_alias_reads,
                &mut prereqs,
            )
        })
        .transpose()?;
    let toolchain_type = parse_toolchain_type(
        session,
        label,
        resolved_tc_type.as_ref(),
        &mut tc_alias_reads,
    )?
    .unwrap_or_else(|| label.clone());
    let mut exec_compat_raw = resolve_compat_labels_with_select(
        session,
        label,
        decl.exec_compatible_with.as_ref(),
        exec_config,
        stack,
        &mut tc_alias_reads,
        &mut prereqs,
    )?;
    resolve_rule_exec_compat(
        session,
        label,
        &rule.exec_compatible_with,
        &mut tc_alias_reads,
        &mut exec_compat_raw,
    )?;
    let target_compat_raw = resolve_compat_labels_with_select(
        session,
        label,
        decl.target_compatible_with.as_ref(),
        target_config,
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

fn demand_analysis_record(
    session: &CommandSession<'_>,
    target: &CanonicalLabel,
    config_id: &ConfigId,
    stack: &CallStack,
) -> Result<NodeRecord> {
    let configured = ConfiguredLabel {
        target: target.clone(),
        config: config_id.clone(),
    };
    let rec = session.demand_target_analysis_iterative(&configured, stack)?;
    super::analysis_ref(&rec, target)?;
    Ok(rec)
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
        let encoded = Key::TargetAnalysis { label: configured }.encode();
        if stack.active.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_encoded_cycle(&stack.stack, &encoded)
            );
        }
        let rec = demand_analysis_record(session, compat_label, config_id, stack)?;
        let analysis = super::analysis_ref(&rec, compat_label)?;
        resolved.push(constraint_value_label(analysis, compat_label, attr_name)?);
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
    let resolved =
        resolve_attr_with_select(session, owner, expr, config, stack, alias_reads, prereqs)?;
    collect_compat_labels(session, owner, Some(&resolved), alias_reads)
}

fn resolve_attr_with_select(
    session: &CommandSession<'_>,
    owner: &CanonicalLabel,
    expr: &RawAttrValue,
    config: &ConfigContext,
    stack: &CallStack,
    alias_reads: &mut BTreeSet<(RepoId, String)>,
    prereqs: &mut PrereqCollector,
) -> Result<RawAttrValue> {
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
        let cond_rec = demand_analysis_record(session, &cond_label, &cfg_id, stack)?;
        let analysis = super::analysis_ref(&cond_rec, &cond_label)?;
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
    resolve_attr_value(expr, &settings, config)
}

#[allow(clippy::too_many_arguments)]
fn probe_compatible_toolchain<'a>(
    session: &CommandSession<'_>,
    resolved: &'a ResolvedToolchainRegistry,
    target_config: &ConfigContext,
    exec_cfg: &ConfigId,
    explicit_type: Option<&CanonicalLabel>,
    required_ids: &[CanonicalProviderId],
    recorded_candidates: &mut BTreeSet<&'a CanonicalLabel>,
    probed_analyses: &mut BTreeMap<CanonicalLabel, Option<NodeRecord>>,
    edges: &mut Vec<Edge>,
    stack: &CallStack,
) -> Result<Option<CanonicalLabel>> {
    for spec in resolved.registry.entries() {
        if recorded_candidates.insert(&spec.label)
            && let Some(prereqs) = resolved.prereqs.get(&spec.label)
        {
            for rec in prereqs {
                edges.push(make_edge(edges.len(), rec));
            }
        }
        if !is_compatible(spec, target_config) {
            continue;
        }
        if explicit_type.is_some_and(|tc_type| spec.toolchain_type != *tc_type) {
            continue;
        }
        if toolchain_provides_all(
            session,
            spec,
            exec_cfg,
            required_ids,
            probed_analyses,
            edges,
            stack,
        )? {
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
    probed_analyses: &mut BTreeMap<CanonicalLabel, Option<NodeRecord>>,
    edges: &mut Vec<Edge>,
    stack: &CallStack,
) -> Result<bool> {
    let rec_opt = match probed_analyses.get(&spec.label) {
        Some(cached) => cached.as_ref(),
        None => {
            let configured = ConfiguredLabel {
                target: spec.label.clone(),
                config: exec_cfg.clone(),
            };
            let encoded = Key::TargetAnalysis { label: configured }.encode();
            let loaded = if stack.active.contains(&encoded) {
                None
            } else {
                let rec = demand_analysis_record(session, &spec.label, exec_cfg, stack)?;
                edges.push(make_edge(edges.len(), &rec));
                Some(rec)
            };
            probed_analyses
                .entry(spec.label.clone())
                .or_insert(loaded)
                .as_ref()
        }
    };
    let Some(rec) = rec_opt else {
        return Ok(false);
    };
    let analysis = super::analysis_ref(rec, &spec.label)?;
    Ok(!analysis.incompatible
        && required_ids
            .iter()
            .all(|prov| analysis.providers.contains(prov)))
}
