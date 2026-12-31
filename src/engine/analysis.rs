use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::values::Heap;
use starlark::values::dict::Dict;
use starlark::values::structs::AllocStruct;

use crate::config::ConfigId;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::DEFAULT_SELECT_KEY;
use crate::config::select::resolve_attr_value;
use crate::engine::Session;
use crate::engine::loading::SessionEvalHost;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::exec::local::is_abs_host_path;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::Key;
use crate::model::LabelRef;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::SelectExpr;
use crate::model::TargetDecl;
use crate::model::Value;
use crate::model::format_cycle;
use crate::model::label::join_repo_rel;
use crate::model::label::unwrap_location_ref;
use crate::starlark::AttrKind;
use crate::starlark::RuleValue;
use crate::starlark::StarlarkArtifact;
use crate::starlark::StarlarkDep;
use crate::starlark::eval_rule_impl;
use crate::starlark::value_conv::provider_value_to_starlark;
use crate::starlark::value_conv::raw_attr_to_starlark;

type ConfigPrereqs = (Vec<(String, CanonicalLabel)>, Vec<CanonicalLabel>);
type ResolvedDepEntry = (CanonicalLabel, Option<String>, ProviderMap);
type ResolvedDepMap = BTreeMap<String, ResolvedDepEntry>;

/// Built-in constraint label prefixes handled without requiring a `BUILD` file on disk.
pub const WELD_VIRTUAL_REPO: &str = "weld";

impl Session {
    /// Returns the active `ConfigId` for target-configured analysis.
    pub fn target_config_id(&self) -> ConfigId {
        self.config.config_id()
    }

    /// Computes `Key::TargetAnalysis` for `configured`.
    pub(super) fn compute_target_analysis(
        &self,
        configured: &ConfiguredLabel,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let (_, rec) = self.demand_target_analysis(configured, stack)?;
        Ok(ComputedNode {
            value: rec.value.ok_or_else(|| {
                anyhow!(
                    "missing TargetAnalysis value for '{}'",
                    configured.target.canonical()
                )
            })?,
            edges: Vec::new(),
        })
    }

    /// Loads `AnalysisResult` for `configured` iteratively (safe for 512+ deep dependency chains).
    pub fn demand_target_analysis(
        &self,
        configured: &ConfiguredLabel,
        stack: &CallStack,
    ) -> Result<(AnalysisResult, NodeRecord)> {
        let rec = self.demand_target_analysis_iterative(configured, stack)?;
        let Some(Value::TargetAnalysis(analysis)) = rec.value.clone() else {
            bail!(
                "missing TargetAnalysis value for '{}'",
                configured.target.canonical()
            );
        };
        Ok((analysis, rec))
    }

    /// Evaluates `Key::TargetAnalysis` using an explicit heap stack to prevent stack overflows.
    pub(super) fn demand_target_analysis_iterative(
        &self,
        root: &ConfiguredLabel,
        outer_stack: &CallStack,
    ) -> Result<NodeRecord> {
        let root_key = Key::TargetAnalysis {
            label: root.clone(),
        }
        .encode();
        let mut active_order: Vec<String> = outer_stack.stack.clone();
        let mut active_set: BTreeSet<String> = outer_stack.active.iter().cloned().collect();
        let mut work = vec![AnalysisFrame::inspect(root.clone())];
        let mut last_result: Option<NodeRecord> = None;
        while let Some(mut frame) = work.pop() {
            match frame.phase {
                FramePhase::Inspect => {
                    if let Some(existing) = self.store.get_node(&frame.encoded)? {
                        if existing.state == NodeState::Valid && existing.value.is_some() {
                            self.counters
                                .targets_skipped_clean
                                .fetch_add(1, Ordering::Relaxed);
                            if frame.encoded == root_key {
                                return Ok(existing);
                            }
                            last_result = Some(existing);
                            continue;
                        }
                        if existing.state == NodeState::Suspect && existing.value.is_some() {
                            if active_set.contains(&frame.encoded) {
                                bail!(
                                    "dependency cycle detected: {}",
                                    format_cycle(&active_order, &frame.encoded)
                                );
                            }
                            active_order.push(frame.encoded.clone());
                            active_set.insert(frame.encoded.clone());
                            let edges = self.store.get_forward_edges(&frame.encoded)?;
                            let mut pending = Vec::new();
                            for dep_edge in &edges {
                                let dep_key = Key::decode(&dep_edge.dep_key)?;
                                if let Key::TargetAnalysis { label } = dep_key
                                    && self.needs_target_work(&dep_edge.dep_key)?
                                {
                                    pending.push(label);
                                }
                            }
                            frame.phase = FramePhase::VerifySuspect { existing, edges };
                            work.push(frame);
                            for dep_label in pending.into_iter().rev() {
                                let dep_encoded = Key::TargetAnalysis {
                                    label: dep_label.clone(),
                                }
                                .encode();
                                if active_set.contains(&dep_encoded) {
                                    bail!(
                                        "dependency cycle detected: {}",
                                        format_cycle(&active_order, &dep_encoded)
                                    );
                                }
                                work.push(AnalysisFrame::inspect(dep_label));
                            }
                            continue;
                        }
                    }
                    if active_set.contains(&frame.encoded) {
                        bail!(
                            "dependency cycle detected: {}",
                            format_cycle(&active_order, &frame.encoded)
                        );
                    }
                    active_order.push(frame.encoded.clone());
                    active_set.insert(frame.encoded.clone());
                    let step_stack = CallStack {
                        stack: active_order.clone(),
                        active: active_set.iter().cloned().collect(),
                    };
                    if let Some(virtual_result) = virtual_weld_target(&frame.configured.target) {
                        let rec =
                            self.store_analysis_node(&frame.encoded, virtual_result, Vec::new())?;
                        active_order.pop();
                        active_set.remove(&frame.encoded);
                        last_result = Some(rec);
                        continue;
                    }
                    let (decl, decl_rec) =
                        self.demand_target_decl(&frame.configured.target, &step_stack)?;
                    let rule = self.lookup_rule(&decl.rule, &step_stack)?;
                    let edges = vec![make_edge(0, &decl_rec)];
                    let (select_conds, compat_labels) = self.gather_config_prereqs(&decl)?;
                    let mut needed = Vec::new();
                    for (_, cond_label) in &select_conds {
                        needed.push(ConfiguredLabel {
                            target: cond_label.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    for compat_label in &compat_labels {
                        needed.push(ConfiguredLabel {
                            target: compat_label.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    frame.phase = FramePhase::AfterSelects {
                        decl,
                        rule,
                        select_conds,
                        compat_labels,
                        edges,
                    };
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::VerifySuspect { existing, edges } => {
                    let step_stack = CallStack {
                        stack: active_order.clone(),
                        active: active_set.iter().cloned().collect(),
                    };
                    let mut clean = true;
                    for dep_edge in &edges {
                        let dep_key = Key::decode(&dep_edge.dep_key)?;
                        let dep_rec = match dep_key {
                            Key::TargetAnalysis { .. } => {
                                self.store.get_node(&dep_edge.dep_key)?.ok_or_else(|| {
                                    anyhow!("missing verified dep '{}'", dep_edge.dep_key)
                                })?
                            }
                            other => self.demand_node(&other, &step_stack)?,
                        };
                        if dep_rec.value_rev > dep_edge.observed_rev {
                            clean = false;
                            break;
                        }
                    }
                    if clean {
                        let promoted = NodeRecord {
                            state: NodeState::Valid,
                            error: None,
                            updated_run_id: self.store.run_id(),
                            ..existing
                        };
                        self.store.put_node(promoted.clone(), None)?;
                        self.counters
                            .targets_skipped_clean
                            .fetch_add(1, Ordering::Relaxed);
                        active_order.pop();
                        active_set.remove(&frame.encoded);
                        last_result = Some(promoted);
                        continue;
                    }
                    if let Some(virtual_result) = virtual_weld_target(&frame.configured.target) {
                        let rec =
                            self.store_analysis_node(&frame.encoded, virtual_result, Vec::new())?;
                        active_order.pop();
                        active_set.remove(&frame.encoded);
                        last_result = Some(rec);
                        continue;
                    }
                    let (decl, decl_rec) =
                        self.demand_target_decl(&frame.configured.target, &step_stack)?;
                    let rule = self.lookup_rule(&decl.rule, &step_stack)?;
                    let new_edges = vec![make_edge(0, &decl_rec)];
                    let (select_conds, compat_labels) = self.gather_config_prereqs(&decl)?;
                    let mut needed = Vec::new();
                    for (_, cond_label) in &select_conds {
                        needed.push(ConfiguredLabel {
                            target: cond_label.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    for compat_label in &compat_labels {
                        needed.push(ConfiguredLabel {
                            target: compat_label.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    frame.phase = FramePhase::AfterSelects {
                        decl,
                        rule,
                        select_conds,
                        compat_labels,
                        edges: new_edges,
                    };
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::AfterSelects {
                    decl,
                    rule,
                    select_conds,
                    compat_labels,
                    mut edges,
                } => {
                    let mut settings = BTreeMap::new();
                    for (raw_cond, cond_label) in select_conds {
                        let (analysis, rec) = self.read_ready_analysis(&ConfiguredLabel {
                            target: cond_label.clone(),
                            config: frame.configured.config.clone(),
                        })?;
                        edges.push(make_edge(edges.len(), &rec));
                        let Some(fields) = analysis
                            .providers
                            .get(&CanonicalProviderId::config_setting_info())
                        else {
                            bail!(
                                "select condition '{raw_cond}' ({}) does not provide ConfigSettingInfo",
                                cond_label.canonical()
                            );
                        };
                        settings.insert(raw_cond, config_setting_from_fields(fields)?);
                    }
                    let mut compatible = true;
                    for compat_label in compat_labels {
                        let (analysis, rec) = self.read_ready_analysis(&ConfiguredLabel {
                            target: compat_label.clone(),
                            config: frame.configured.config.clone(),
                        })?;
                        edges.push(make_edge(edges.len(), &rec));
                        let Some(fields) = analysis
                            .providers
                            .get(&CanonicalProviderId::constraint_value_info())
                        else {
                            bail!(
                                "target_compatible_with entry '{}' does not provide ConstraintValueInfo",
                                compat_label.canonical()
                            );
                        };
                        if let Some(ProviderValue::Label(label)) = fields.get("label")
                            && !self.config.target_platform.constraints.contains(label)
                        {
                            compatible = false;
                        }
                    }
                    if !compatible {
                        let rec = self.store_analysis_node(
                            &frame.encoded,
                            AnalysisResult {
                                providers: ProviderMap::new(),
                                actions: Vec::new(),
                                maps: Vec::new(),
                                dynamics: Vec::new(),
                                incompatible: true,
                            },
                            edges,
                        )?;
                        active_order.pop();
                        active_set.remove(&frame.encoded);
                        last_result = Some(rec);
                        continue;
                    }
                    let mut resolved_attrs = BTreeMap::new();
                    for (attr_name, raw_val) in &decl.attrs {
                        resolved_attrs.insert(
                            attr_name.clone(),
                            resolve_attr_value(raw_val, &settings, &self.config)?,
                        );
                    }
                    let mut dep_refs: BTreeMap<String, (LabelRef, bool)> = BTreeMap::new();
                    for (attr_name, val) in &resolved_attrs {
                        let attr_kind = rule.attrs.get(attr_name).map(|spec| &spec.kind);
                        collect_dep_refs_for_attr(
                            self,
                            &decl.label,
                            attr_name,
                            val,
                            attr_kind,
                            &mut dep_refs,
                        )?;
                    }
                    let step_stack = CallStack {
                        stack: active_order.clone(),
                        active: active_set.iter().cloned().collect(),
                    };
                    let mut needed = Vec::new();
                    let mut decl_checks = Vec::new();
                    for (raw, (label_ref, _is_exec)) in &dep_refs {
                        let (dep_decl, dep_decl_rec) =
                            self.demand_target_decl(&label_ref.target, &step_stack)?;
                        if !dep_decl
                            .visibility
                            .is_visible_to(&decl.label, &label_ref.target)
                        {
                            bail!(
                                "visibility error: '{}' cannot depend on '{}'",
                                decl.label.canonical(),
                                label_ref.target.canonical()
                            );
                        }
                        decl_checks.push((raw.clone(), label_ref.clone(), dep_decl_rec));
                        needed.push(ConfiguredLabel {
                            target: label_ref.target.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    frame.phase = FramePhase::Ready {
                        decl,
                        rule,
                        resolved_attrs,
                        dep_checks: decl_checks,
                        edges,
                    };
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::Ready {
                    decl,
                    rule,
                    resolved_attrs,
                    dep_checks,
                    mut edges,
                } => {
                    let mut dep_cache = BTreeMap::new();
                    for (raw, label_ref, dep_decl_rec) in dep_checks {
                        let (dep_analysis, dep_rec) =
                            self.read_ready_analysis(&ConfiguredLabel {
                                target: label_ref.target.clone(),
                                config: frame.configured.config.clone(),
                            })?;
                        if dep_analysis.incompatible {
                            bail!(
                                "target '{}' depends on incompatible target '{}'",
                                decl.label.canonical(),
                                label_ref.target.canonical()
                            );
                        }
                        let providers = self.select_subtarget_providers(
                            &label_ref.target,
                            label_ref.subtarget.as_deref(),
                            &dep_analysis,
                        )?;
                        edges.push(make_edge(edges.len(), &dep_decl_rec));
                        edges.push(make_edge(edges.len(), &dep_rec));
                        dep_cache.insert(raw, (label_ref.target, label_ref.subtarget, providers));
                    }
                    let host = SessionEvalHost { session: self };
                    self.counters
                        .targets_analyzed
                        .fetch_add(1, Ordering::Relaxed);
                    let eval_out = eval_rule_impl(
                        &rule,
                        &frame.configured,
                        |heap| build_attrs_struct(&decl, &rule, &resolved_attrs, &dep_cache, heap),
                        &host,
                    )?;
                    let mut analysis = eval_out.analysis;
                    let host_files = eval_out.host_files;
                    let config_reads = eval_out.config_reads;
                    normalize_declared_action_indices(&mut analysis);
                    let step_stack = CallStack {
                        stack: active_order.clone(),
                        active: active_set.iter().cloned().collect(),
                    };
                    for host_path in host_files {
                        let rec =
                            self.demand_node(&Key::HostFile { path: host_path }, &step_stack)?;
                        edges.push(make_edge(edges.len(), &rec));
                    }
                    for (section, key) in config_reads {
                        let rec =
                            self.demand_node(&Key::ConfigValue { section, key }, &step_stack)?;
                        edges.push(make_edge(edges.len(), &rec));
                    }
                    let rec = self.store_analysis_node(&frame.encoded, analysis, edges)?;
                    active_order.pop();
                    active_set.remove(&frame.encoded);
                    last_result = Some(rec);
                }
            }
        }
        last_result
            .ok_or_else(|| anyhow!("missing analysis result for '{}'", root.target.canonical()))
    }

    fn needs_target_work(&self, encoded: &str) -> Result<bool> {
        let Some(rec) = self.store.get_node(encoded)? else {
            return Ok(true);
        };
        Ok(rec.state != NodeState::Valid || rec.value.is_none())
    }

    fn read_ready_analysis(
        &self,
        configured: &ConfiguredLabel,
    ) -> Result<(AnalysisResult, NodeRecord)> {
        let encoded = Key::TargetAnalysis {
            label: configured.clone(),
        }
        .encode();
        let rec = self.store.get_node(&encoded)?.ok_or_else(|| {
            anyhow!(
                "missing TargetAnalysis for '{}'",
                configured.target.canonical()
            )
        })?;
        let Some(Value::TargetAnalysis(analysis)) = rec.value.clone() else {
            bail!(
                "invalid TargetAnalysis value for '{}'",
                configured.target.canonical()
            );
        };
        Ok((analysis, rec))
    }

    fn gather_config_prereqs(&self, decl: &TargetDecl) -> Result<ConfigPrereqs> {
        let mut conditions = BTreeSet::new();
        for val in decl.attrs.values() {
            collect_select_conditions(val, &mut conditions);
        }
        if let Some(compat) = &decl.target_compatible_with {
            collect_select_conditions(compat, &mut conditions);
        }
        let mut select_conds = Vec::new();
        for raw in conditions {
            if raw != DEFAULT_SELECT_KEY {
                let target = self.resolve_dep_label(&decl.label, &raw)?.target;
                select_conds.push((raw, target));
            }
        }
        let mut compat_labels = Vec::new();
        if let Some(RawAttrValue::List(items)) = &decl.target_compatible_with {
            for item in items {
                if let RawAttrValue::Str(raw) = item {
                    compat_labels.push(self.resolve_dep_label(&decl.label, raw)?.target);
                }
            }
        }
        Ok((select_conds, compat_labels))
    }

    fn store_analysis_node(
        &self,
        encoded: &str,
        analysis: AnalysisResult,
        edges: Vec<Edge>,
    ) -> Result<NodeRecord> {
        let new_val = Value::TargetAnalysis(analysis);
        let prev = self.store.get_node(encoded)?;
        let value_rev = match prev
            .as_ref()
            .and_then(|rec| rec.value.as_ref().map(|val| (rec.value_rev, val)))
        {
            Some((old_rev, old_val)) if old_val.semantic_eq(&new_val) => {
                self.counters
                    .targets_early_cutoff
                    .fetch_add(1, Ordering::Relaxed);
                old_rev
            }
            _ => self.store.alloc_rev(),
        };
        let rec = NodeRecord {
            key: encoded.to_string(),
            kind: "target_analysis".to_string(),
            state: NodeState::Valid,
            value_rev,
            value: Some(new_val),
            error: None,
            updated_run_id: self.store.run_id(),
        };
        self.store.put_node(rec.clone(), Some(edges))?;
        Ok(rec)
    }

    /// Selects providers for `label` (or a named `subtarget`) from `analysis`.
    pub fn select_subtarget_providers(
        &self,
        label: &CanonicalLabel,
        subtarget: Option<&str>,
        analysis: &AnalysisResult,
    ) -> Result<ProviderMap> {
        let Some(sub) = subtarget else {
            return Ok(analysis.providers.clone());
        };
        let Some(default_info) = analysis.providers.get(&CanonicalProviderId::default_info())
        else {
            bail!(
                "target '{}' has no DefaultInfo for subtarget '{sub}'",
                label.canonical()
            );
        };
        let Some(ProviderValue::Dict(sub_targets)) = default_info.get("sub_targets") else {
            bail!("target '{}' has no subtarget '{sub}'", label.canonical());
        };
        let Some(entry) = sub_targets.get(sub) else {
            bail!("target '{}' has no subtarget '{sub}'", label.canonical());
        };
        extract_subtarget_provider_map(entry)
    }

    pub(super) fn resolve_dep_label(&self, owner: &CanonicalLabel, raw: &str) -> Result<LabelRef> {
        let parsed = LabelRef::parse(raw, &owner.repo, &owner.package)?;
        if parsed.target.repo == owner.repo {
            return Ok(parsed);
        }
        if parsed.target.repo.as_str() == WELD_VIRTUAL_REPO {
            return Ok(parsed);
        }
        let resolved_repo = if self.repo_graph.get(&parsed.target.repo).is_some() {
            parsed.target.repo
        } else {
            self.repo_graph
                .resolve_alias(&owner.repo, parsed.target.repo.as_str())?
        };
        Ok(LabelRef {
            target: CanonicalLabel {
                repo: resolved_repo,
                ..parsed.target
            },
            subtarget: parsed.subtarget,
        })
    }
}

/// Returns a synthetic `AnalysisResult` for built-in `@weld//os:*`, `@weld//cpu:*`, and `@weld//platforms:*` targets.
pub fn virtual_weld_target(label: &CanonicalLabel) -> Option<AnalysisResult> {
    if label.repo.as_str() != WELD_VIRTUAL_REPO {
        return None;
    }
    let mut providers = ProviderMap::new();
    match (label.package.as_str(), label.name.as_str()) {
        ("os", "linux" | "macos" | "windows") => {
            let mut fields = BTreeMap::new();
            fields.insert("label".to_string(), ProviderValue::Label(label.clone()));
            fields.insert(
                "setting".to_string(),
                ProviderValue::Label(CanonicalLabel {
                    repo: label.repo.clone(),
                    package: "os".to_string(),
                    name: "os".to_string(),
                }),
            );
            providers.insert(CanonicalProviderId::constraint_value_info(), fields);
        }
        ("cpu", "x86_64" | "arm64") => {
            let mut fields = BTreeMap::new();
            fields.insert("label".to_string(), ProviderValue::Label(label.clone()));
            fields.insert(
                "setting".to_string(),
                ProviderValue::Label(CanonicalLabel {
                    repo: label.repo.clone(),
                    package: "cpu".to_string(),
                    name: "cpu".to_string(),
                }),
            );
            providers.insert(CanonicalProviderId::constraint_value_info(), fields);
        }
        (
            "platforms",
            name @ ("linux_x86_64" | "linux_arm64" | "macos_x86_64" | "macos_arm64"
            | "windows_x86_64"),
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
            let mut fields = BTreeMap::new();
            fields.insert(
                "constraint_values".to_string(),
                ProviderValue::List(vec![
                    ProviderValue::Label(os_label),
                    ProviderValue::Label(cpu_label),
                ]),
            );
            fields.insert("values".to_string(), ProviderValue::Dict(BTreeMap::new()));
            providers.insert(CanonicalProviderId::config_setting_info(), fields);
        }
        _ => return None,
    }
    Some(AnalysisResult {
        providers,
        actions: Vec::new(),
        maps: Vec::new(),
        dynamics: Vec::new(),
        incompatible: false,
    })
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

fn collect_dep_refs_for_attr(
    session: &Session,
    owner: &CanonicalLabel,
    attr_name: &str,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    if matches!(attr_name, "tool" | "discover_tool" | "run_tool")
        && let RawAttrValue::Str(text) = raw
        && is_label_like(text)
    {
        out.insert(
            text.clone(),
            (session.resolve_dep_label(owner, text)?, true),
        );
        return Ok(());
    }
    if matches!(attr_name, "cmd" | "discover_cmd" | "run_cmd")
        && let RawAttrValue::List(items) = raw
        && let Some(RawAttrValue::Str(first)) = items.first()
        && is_label_like(first)
    {
        out.insert(
            first.clone(),
            (session.resolve_dep_label(owner, first)?, true),
        );
    }
    collect_dep_refs(session, owner, raw, kind, out)
}

fn collect_dep_refs(
    session: &Session,
    owner: &CanonicalLabel,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    out: &mut BTreeMap<String, (LabelRef, bool)>,
) -> Result<()> {
    match (raw, kind) {
        (RawAttrValue::Str(text), Some(AttrKind::Dep { .. } | AttrKind::ToolchainDep { .. })) => {
            out.insert(
                text.clone(),
                (session.resolve_dep_label(owner, text)?, false),
            );
        }
        (RawAttrValue::Str(text), Some(AttrKind::ExecDep { .. })) => {
            out.insert(
                text.clone(),
                (session.resolve_dep_label(owner, text)?, true),
            );
        }
        (RawAttrValue::Str(text), Some(AttrKind::OneOf(inners))) => {
            if is_label_like(text) {
                let is_exec = inners.iter().any(|k| matches!(k, AttrKind::ExecDep { .. }));
                out.insert(
                    text.clone(),
                    (session.resolve_dep_label(owner, text)?, is_exec),
                );
            }
        }
        (RawAttrValue::Str(text), _) => {
            if let Some(inner) = unwrap_location_ref(text)
                && is_label_like(inner)
            {
                out.insert(
                    inner.to_string(),
                    (session.resolve_dep_label(owner, inner)?, false),
                );
            }
        }
        (RawAttrValue::List(items), Some(AttrKind::List(inner) | AttrKind::NamedSet(inner))) => {
            for item in items {
                collect_dep_refs(session, owner, item, Some(inner), out)?;
            }
        }
        (RawAttrValue::List(_items), Some(AttrKind::Option(inner))) => {
            collect_dep_refs(session, owner, raw, Some(inner), out)?;
        }
        (RawAttrValue::List(items), Some(AttrKind::OneOf(inners))) => {
            let elem_kind = inners.iter().find_map(|k| match k {
                AttrKind::List(elem) => Some(elem.as_ref()),
                _ => None,
            });
            for item in items {
                collect_dep_refs(session, owner, item, elem_kind, out)?;
            }
        }
        (RawAttrValue::List(items), _) => {
            for item in items {
                collect_dep_refs(session, owner, item, None, out)?;
            }
        }
        (
            RawAttrValue::Dict(entries),
            Some(AttrKind::Dict(_, val_kind) | AttrKind::NamedSet(val_kind)),
        ) => {
            for val in entries.values() {
                collect_dep_refs(session, owner, val, Some(val_kind), out)?;
            }
        }
        (RawAttrValue::Dict(entries), _) => {
            for val in entries.values() {
                collect_dep_refs(session, owner, val, None, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn build_attrs_struct<'v>(
    decl: &TargetDecl,
    rule: &RuleValue,
    resolved_attrs: &BTreeMap<String, RawAttrValue>,
    dep_cache: &ResolvedDepMap,
    heap: Heap<'v>,
) -> Result<starlark::values::Value<'v>> {
    let mut pairs = Vec::with_capacity(resolved_attrs.len() + 2);
    pairs.push(("name".to_string(), heap.alloc(decl.label.name.as_str())));
    let mut tool_deps: Vec<starlark::values::Value<'v>> = Vec::new();
    for (attr_name, val) in resolved_attrs {
        let attr_kind = rule.attrs.get(attr_name).map(|spec| &spec.kind);
        let hydrated = hydrate_attr_value(&decl.label, val, attr_kind, dep_cache, heap)?;
        if matches!(attr_name.as_str(), "tool" | "discover_tool" | "run_tool")
            && let RawAttrValue::Str(text) = val
            && let Some((target, sub, providers)) = dep_cache.get(text)
        {
            tool_deps.push(heap.alloc(StarlarkDep {
                label: target.clone(),
                sub_target: sub.clone(),
                providers: providers.clone(),
            }));
        }
        pairs.push((attr_name.clone(), hydrated));
    }
    if !tool_deps.is_empty() {
        pairs.push(("_resolved_tools".to_string(), heap.alloc(tool_deps)));
    }
    Ok(heap.alloc(AllocStruct(pairs)))
}

fn hydrate_attr_value<'v>(
    owner: &CanonicalLabel,
    raw: &RawAttrValue,
    kind: Option<&AttrKind>,
    dep_cache: &ResolvedDepMap,
    heap: Heap<'v>,
) -> Result<starlark::values::Value<'v>> {
    match (raw, kind) {
        (RawAttrValue::None, _) => Ok(starlark::values::Value::new_none()),
        (RawAttrValue::Str(text), Some(AttrKind::Source { .. })) => {
            if is_label_like(text)
                && let Some((target, sub, _)) = dep_cache.get(text)
            {
                return Ok(heap.alloc(StarlarkDep {
                    label: target.clone(),
                    sub_target: sub.clone(),
                    providers: dep_cache[text].2.clone(),
                }));
            }
            let rel = join_repo_rel(&owner.package, text)?;
            Ok(heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                repo: owner.repo.clone(),
                path: rel,
            })))
        }
        (
            RawAttrValue::Str(text),
            Some(AttrKind::Dep { .. } | AttrKind::ExecDep { .. } | AttrKind::ToolchainDep { .. }),
        ) => {
            let Some((target, sub, providers)) = dep_cache.get(text) else {
                bail!("unresolved dependency '{text}' on '{}'", owner.canonical());
            };
            Ok(heap.alloc(StarlarkDep {
                label: target.clone(),
                sub_target: sub.clone(),
                providers: providers.clone(),
            }))
        }
        (RawAttrValue::Str(text), Some(AttrKind::OneOf(inners))) => {
            if is_label_like(text)
                && let Some((target, sub, providers)) = dep_cache.get(text)
            {
                return Ok(heap.alloc(StarlarkDep {
                    label: target.clone(),
                    sub_target: sub.clone(),
                    providers: providers.clone(),
                }));
            }
            if !is_abs_host_path(text)
                && inners.iter().any(|k| matches!(k, AttrKind::Source { .. }))
                && !inners.iter().any(|k| matches!(k, AttrKind::String))
            {
                let rel = join_repo_rel(&owner.package, text)?;
                return Ok(heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: owner.repo.clone(),
                    path: rel,
                })));
            }
            Ok(heap.alloc(text.as_str()))
        }
        (val, Some(AttrKind::Option(inner))) => {
            hydrate_attr_value(owner, val, Some(inner), dep_cache, heap)
        }
        (RawAttrValue::List(items), Some(AttrKind::List(inner) | AttrKind::NamedSet(inner))) => {
            let vals = items
                .iter()
                .map(|item| hydrate_attr_value(owner, item, Some(inner), dep_cache, heap))
                .collect::<Result<Vec<_>>>()?;
            Ok(heap.alloc(vals))
        }
        (RawAttrValue::List(items), Some(AttrKind::OneOf(inners))) => {
            let elem_kind = inners.iter().find_map(|k| match k {
                AttrKind::List(elem) => Some(elem.as_ref()),
                _ => None,
            });
            let vals = items
                .iter()
                .map(|item| hydrate_attr_value(owner, item, elem_kind, dep_cache, heap))
                .collect::<Result<Vec<_>>>()?;
            Ok(heap.alloc(vals))
        }
        (
            RawAttrValue::Dict(entries),
            Some(AttrKind::Dict(_, val_kind) | AttrKind::NamedSet(val_kind)),
        ) => {
            let mut dict = Dict::default();
            for (k, v) in entries {
                let hashed = heap.alloc(k.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(
                    hashed,
                    hydrate_attr_value(owner, v, Some(val_kind), dep_cache, heap)?,
                );
            }
            Ok(heap.alloc(dict))
        }
        (RawAttrValue::Dict(entries), Some(AttrKind::OneOf(inners))) => {
            let val_kind = inners.iter().find_map(|k| match k {
                AttrKind::Dict(_, v) => Some(v.as_ref()),
                _ => None,
            });
            let mut dict = Dict::default();
            for (k, v) in entries {
                let hashed = heap.alloc(k.as_str()).get_hashed().expect("str hashes");
                dict.insert_hashed(
                    hashed,
                    hydrate_attr_value(owner, v, val_kind, dep_cache, heap)?,
                );
            }
            Ok(heap.alloc(dict))
        }
        (other, _) => Ok(raw_attr_to_starlark(other, heap)),
    }
}

fn config_setting_from_fields(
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

fn extract_subtarget_provider_map(entry: &ProviderValue) -> Result<ProviderMap> {
    let ProviderValue::List(items) = entry else {
        bail!("sub_target entry must be a list of providers");
    };
    let mut map = ProviderMap::new();
    for item in items {
        let ProviderValue::Provider { id, fields } = item else {
            bail!("sub_target entry item must be a provider instance");
        };
        map.insert(id.clone(), fields.clone());
    }
    Ok(map)
}

struct AnalysisFrame {
    configured: ConfiguredLabel,
    encoded: String,
    phase: FramePhase,
}

impl AnalysisFrame {
    fn inspect(configured: ConfiguredLabel) -> Self {
        let encoded = Key::TargetAnalysis {
            label: configured.clone(),
        }
        .encode();
        Self {
            configured,
            encoded,
            phase: FramePhase::Inspect,
        }
    }
}

enum FramePhase {
    Inspect,
    VerifySuspect {
        existing: NodeRecord,
        edges: Vec<Edge>,
    },
    AfterSelects {
        decl: TargetDecl,
        rule: RuleValue,
        select_conds: Vec<(String, CanonicalLabel)>,
        compat_labels: Vec<CanonicalLabel>,
        edges: Vec<Edge>,
    },
    Ready {
        decl: TargetDecl,
        rule: RuleValue,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        dep_checks: Vec<(String, LabelRef, NodeRecord)>,
        edges: Vec<Edge>,
    },
}

fn push_missing_targets(
    session: &Session,
    work: &mut Vec<AnalysisFrame>,
    active_order: &[String],
    active_set: &BTreeSet<String>,
    needed: Vec<ConfiguredLabel>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for label in needed.into_iter().rev() {
        let encoded = Key::TargetAnalysis {
            label: label.clone(),
        }
        .encode();
        if !seen.insert(encoded.clone()) {
            continue;
        }
        if !session.needs_target_work(&encoded)? {
            continue;
        }
        if active_set.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_cycle(active_order, &encoded)
            );
        }
        work.push(AnalysisFrame::inspect(label));
    }
    Ok(())
}

fn is_label_like(raw: &str) -> bool {
    raw.starts_with(':') || raw.starts_with("//") || raw.starts_with('@')
}

fn normalize_declared_action_indices(analysis: &mut AnalysisResult) {
    let mut owner_idx: BTreeMap<String, u32> = BTreeMap::new();
    for action in &analysis.actions {
        for output in &action.outputs {
            owner_idx.insert(output.short_path.clone(), action.idx);
        }
    }
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, &owner_idx);
    for fields in analysis.providers.0.values_mut() {
        for value in fields.values_mut() {
            rewrite_provider_artifacts(value, &rewrite);
        }
    }
    for map in &mut analysis.maps {
        for id in &mut map.inputs {
            rewrite(id);
        }
        for id in &mut map.fingerprint_covered_inputs {
            rewrite(id);
        }
        rewrite_cmd_artifacts(&mut map.discover_cmd, &rewrite);
        rewrite_cmd_artifacts(&mut map.run_cmd, &rewrite);
        for spec in map.env.values_mut() {
            rewrite_cmd_artifacts(spec, &rewrite);
        }
    }
    for action in &mut analysis.actions {
        match &mut action.kind {
            crate::model::ActionKind::Run { cmd, env, cwd, .. } => {
                rewrite_cmd_artifacts(cmd, &rewrite);
                for spec in env.values_mut() {
                    rewrite_cmd_artifacts(spec, &rewrite);
                }
                if let Some(id) = cwd {
                    rewrite(id);
                }
            }
            crate::model::ActionKind::Write { content, .. } => {
                if let crate::model::WriteContent::CmdArgs(spec) = content {
                    rewrite_cmd_artifacts(spec, &rewrite);
                }
            }
            crate::model::ActionKind::WriteJson { inputs, .. } => {
                for id in inputs {
                    rewrite(id);
                }
            }
            crate::model::ActionKind::CopyFile { src, .. } => rewrite(src),
            crate::model::ActionKind::SymlinkedDir { entries, .. }
            | crate::model::ActionKind::CopiedDir { entries, .. } => {
                for id in entries.values_mut() {
                    rewrite(id);
                }
            }
            crate::model::ActionKind::FilteredDir { src_dir, .. } => rewrite(src_dir),
            crate::model::ActionKind::MergedDir { dirs, .. } => {
                for id in dirs {
                    rewrite(id);
                }
            }
            crate::model::ActionKind::ExtractArchive { archive, .. } => rewrite(archive),
            crate::model::ActionKind::DownloadFile { .. } => {}
        }
    }
    let _ = provider_value_to_starlark;
}

fn rewrite_artifact_owner_idx(id: &mut ArtifactId, owner_idx: &BTreeMap<String, u32>) {
    match id {
        ArtifactId::Declared {
            action_idx,
            short_path,
            ..
        } => {
            if let Some(actual) = owner_idx.get(short_path) {
                *action_idx = *actual;
            }
        }
        ArtifactId::Projected { base, .. } => rewrite_artifact_owner_idx(base, owner_idx),
        ArtifactId::Source { .. } => {}
    }
}

fn rewrite_cmd_artifacts(spec: &mut crate::model::CmdArgsSpec, rewrite: &impl Fn(&mut ArtifactId)) {
    for part in &mut spec.parts {
        match part {
            crate::model::CmdArgPart::Artifact(id) | crate::model::CmdArgPart::Output(id) => {
                rewrite(id);
            }
            crate::model::CmdArgPart::Nested(inner) => rewrite_cmd_artifacts(inner, rewrite),
            crate::model::CmdArgPart::Literal(_) => {}
        }
    }
    for hidden in &mut spec.hidden {
        rewrite(hidden);
    }
}

fn rewrite_provider_artifacts(value: &mut ProviderValue, rewrite: &impl Fn(&mut ArtifactId)) {
    match value {
        ProviderValue::Artifact(id) => rewrite(id),
        ProviderValue::CmdArgs(spec) => rewrite_cmd_artifacts(spec, rewrite),
        ProviderValue::List(items) => {
            for item in items {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            for item in entries.values_mut() {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        ProviderValue::Provider { fields, .. } => {
            for item in fields.values_mut() {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        _ => {}
    }
}
