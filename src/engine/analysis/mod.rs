pub mod config_eval;
pub mod hydrate;
pub mod normalize;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::environment::FrozenModule;

use crate::config::ConfigId;
use crate::config::select::ConfigSettingSpec;
use crate::config::select::resolve_attr_value;
use crate::engine::Session;
use crate::engine::analysis::config_eval::WELD_VIRTUAL_REPO as VIRTUAL_REPO;
use crate::engine::analysis::config_eval::collect_compat_labels;
use crate::engine::analysis::config_eval::config_setting_from_fields;
use crate::engine::analysis::config_eval::gather_config_prereqs;
use crate::engine::analysis::config_eval::resolve_missing_toolchain_deps;
use crate::engine::analysis::hydrate::ResolvedDepMap;
use crate::engine::analysis::hydrate::build_attrs_struct;
use crate::engine::analysis::hydrate::collect_dep_refs_for_attr;
use crate::engine::analysis::normalize::normalize_declared_action_indices;
use crate::engine::loading::SessionEvalHost;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::InFlightGuard;
use crate::engine::scheduler::SlotAcquire;
use crate::engine::scheduler::make_edge;
use crate::model::AnalysisResult;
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
use crate::model::TargetDecl;
use crate::model::Value;
use crate::model::format_cycle;
use crate::starlark::RuleValue;
use crate::starlark::eval_rule_impl;

pub use crate::engine::analysis::config_eval::WELD_VIRTUAL_REPO;
pub use crate::engine::analysis::config_eval::virtual_weld_target;

impl Session {
    /// Returns the active `ConfigId` for target-configured analysis.
    pub fn target_config_id(&self) -> ConfigId {
        self.config.config_id()
    }

    /// Returns the active `ConfigId` for exec-configured dependencies (identical when exec == target).
    pub fn exec_config_id(&self) -> ConfigId {
        self.config.for_exec().config_id()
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

    /// Evaluates `Key::TargetAnalysis` using an explicit heap stack and single-flight slots.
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
        let mut owned_slots: BTreeMap<String, InFlightGuard<'_>> = BTreeMap::new();
        let mut work = vec![AnalysisFrame::inspect(root.clone())];
        let mut last_result: Option<NodeRecord> = None;
        while let Some(mut frame) = work.pop() {
            match frame.phase {
                FramePhase::Inspect => {
                    if let Some(existing) = self.store.get_node(&frame.encoded)?
                        && existing.state == NodeState::Valid
                        && existing.value.is_some()
                    {
                        self.record_clean_skip(&frame.encoded);
                        if frame.encoded == root_key {
                            return Ok(existing);
                        }
                        last_result = Some(existing);
                        continue;
                    }
                    if active_set.contains(&frame.encoded) {
                        bail!(
                            "dependency cycle detected: {}",
                            format_cycle(&active_order, &frame.encoded)
                        );
                    }
                    match self.scheduler.acquire_slot(&frame.encoded, &active_order)? {
                        SlotAcquire::Wait(slot, caller) => {
                            let rec =
                                self.scheduler
                                    .wait_for_target(slot, &frame.encoded, caller)?;
                            if frame.encoded == root_key {
                                return Ok(rec);
                            }
                            last_result = Some(rec);
                            continue;
                        }
                        SlotAcquire::Own(guard) => {
                            owned_slots.insert(frame.encoded.clone(), guard);
                        }
                    }
                    if let Some(existing) = self.store.get_node(&frame.encoded)? {
                        if existing.state == NodeState::Valid && existing.value.is_some() {
                            self.record_clean_skip(&frame.encoded);
                            finish_frame(
                                &mut owned_slots,
                                &mut active_order,
                                &mut active_set,
                                &frame.encoded,
                                existing.clone(),
                            );
                            if frame.encoded == root_key {
                                return Ok(existing);
                            }
                            last_result = Some(existing);
                            continue;
                        }
                        if existing.state == NodeState::Suspect && existing.value.is_some() {
                            active_order.push(frame.encoded.clone());
                            active_set.insert(frame.encoded.clone());
                            let edges = self.store.get_forward_edges(&frame.encoded)?;
                            frame.phase = FramePhase::VerifySuspect {
                                existing,
                                edges,
                                edge_idx: 0,
                            };
                            work.push(frame);
                            continue;
                        }
                    }
                    active_order.push(frame.encoded.clone());
                    active_set.insert(frame.encoded.clone());
                    let step_stack = make_stack(&active_order, &active_set);
                    if let Some(rec) = self.try_finish_virtual(&frame.configured, &frame.encoded)? {
                        finish_frame(
                            &mut owned_slots,
                            &mut active_order,
                            &mut active_set,
                            &frame.encoded,
                            rec.clone(),
                        );
                        last_result = Some(rec);
                        continue;
                    }
                    let (next_phase, needed) =
                        self.begin_recompute(&frame.configured, &step_stack)?;
                    frame.phase = next_phase;
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::VerifySuspect {
                    existing,
                    edges,
                    edge_idx,
                } => {
                    if edge_idx >= edges.len() {
                        let promoted = NodeRecord {
                            state: NodeState::Valid,
                            error: None,
                            updated_run_id: self.store.run_id(),
                            ..existing
                        };
                        self.store.put_node(promoted.clone(), None)?;
                        self.record_clean_skip(&frame.encoded);
                        finish_frame(
                            &mut owned_slots,
                            &mut active_order,
                            &mut active_set,
                            &frame.encoded,
                            promoted.clone(),
                        );
                        last_result = Some(promoted);
                        continue;
                    }
                    let dep_edge = edges[edge_idx].clone();
                    let dep_key = Key::decode(&dep_edge.dep_key)?;
                    if let Key::TargetAnalysis { label } = &dep_key
                        && self.needs_target_work(&dep_edge.dep_key)?
                    {
                        let dep_encoded = dep_edge.dep_key.clone();
                        if active_set.contains(&dep_encoded) {
                            bail!(
                                "dependency cycle detected: {}",
                                format_cycle(&active_order, &dep_encoded)
                            );
                        }
                        frame.phase = FramePhase::VerifySuspect {
                            existing,
                            edges,
                            edge_idx,
                        };
                        work.push(frame);
                        work.push(AnalysisFrame::inspect(label.clone()));
                        continue;
                    }
                    let step_stack = make_stack(&active_order, &active_set);
                    let dep_rec = match dep_key {
                        Key::TargetAnalysis { .. } => self.store.get_node(&dep_edge.dep_key)?,
                        other => Some(self.demand_node(&other, &step_stack)?),
                    };
                    if let Some(rec) = dep_rec
                        && rec.value_rev <= dep_edge.observed_rev
                    {
                        frame.phase = FramePhase::VerifySuspect {
                            existing,
                            edges,
                            edge_idx: edge_idx + 1,
                        };
                        work.push(frame);
                        continue;
                    }
                    if let Some(rec) = self.try_finish_virtual(&frame.configured, &frame.encoded)? {
                        finish_frame(
                            &mut owned_slots,
                            &mut active_order,
                            &mut active_set,
                            &frame.encoded,
                            rec.clone(),
                        );
                        last_result = Some(rec);
                        continue;
                    }
                    let (next_phase, needed) =
                        self.begin_recompute(&frame.configured, &step_stack)?;
                    frame.phase = next_phase;
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::AfterSelects {
                    decl,
                    rule,
                    bzl_module,
                    select_conds,
                    mut edges,
                } => {
                    let mut settings = BTreeMap::new();
                    for (raw_cond, cond_label) in select_conds {
                        let (analysis, rec) = self.read_ready_analysis(&ConfiguredLabel {
                            target: cond_label.clone(),
                            config: frame.configured.config.clone(),
                        })?;
                        edges.push(make_edge(edges.len(), &rec));
                        let spec = config_setting_from_analysis(&raw_cond, &cond_label, &analysis)?;
                        settings.insert(raw_cond, spec);
                    }
                    let target_compat_raw = decl
                        .target_compatible_with
                        .as_ref()
                        .map(|raw| resolve_attr_value(raw, &settings, &self.config))
                        .transpose()?;
                    let exec_compat_raw = decl
                        .exec_compatible_with
                        .as_ref()
                        .map(|raw| resolve_attr_value(raw, &settings, &self.config))
                        .transpose()?;
                    let target_compat_labels =
                        collect_compat_labels(self, &decl.label, target_compat_raw.as_ref())?;
                    let mut exec_compat_labels =
                        collect_compat_labels(self, &decl.label, exec_compat_raw.as_ref())?;
                    for raw_rule_exec in &rule.exec_compatible_with {
                        exec_compat_labels
                            .push(self.resolve_dep_label(&decl.label, raw_rule_exec)?.target);
                    }
                    let mut needed = Vec::new();
                    for label in target_compat_labels.iter().chain(exec_compat_labels.iter()) {
                        needed.push(ConfiguredLabel {
                            target: label.clone(),
                            config: frame.configured.config.clone(),
                        });
                    }
                    let mut resolved_attrs = BTreeMap::new();
                    for (attr_name, raw_val) in &decl.attrs {
                        resolved_attrs.insert(
                            attr_name.clone(),
                            resolve_attr_value(raw_val, &settings, &self.config)?,
                        );
                    }
                    frame.phase = FramePhase::CheckCompat {
                        decl,
                        rule,
                        bzl_module,
                        resolved_attrs,
                        target_compat_labels,
                        exec_compat_labels,
                        edges,
                    };
                    work.push(frame);
                    push_missing_targets(self, &mut work, &active_order, &active_set, needed)?;
                }
                FramePhase::CheckCompat {
                    decl,
                    rule,
                    bzl_module,
                    resolved_attrs,
                    target_compat_labels,
                    exec_compat_labels,
                    mut edges,
                } => {
                    let target_ok = self.check_constraints(
                        &target_compat_labels,
                        &frame.configured.config,
                        &self.config.target_platform.constraints,
                        "target_compatible_with",
                        &mut edges,
                    )?;
                    let exec_ok = self.check_constraints(
                        &exec_compat_labels,
                        &frame.configured.config,
                        &self.config.exec_platform.constraints,
                        "exec_compatible_with",
                        &mut edges,
                    )?;
                    if !target_ok || !exec_ok {
                        let rec = self.store_incompatible(&frame.encoded, edges)?;
                        finish_frame(
                            &mut owned_slots,
                            &mut active_order,
                            &mut active_set,
                            &frame.encoded,
                            rec.clone(),
                        );
                        last_result = Some(rec);
                        continue;
                    }
                    let step_stack = make_stack(&active_order, &active_set);
                    let mut resolved_attrs = resolved_attrs;
                    resolve_missing_toolchain_deps(
                        self,
                        &decl,
                        &rule,
                        &mut resolved_attrs,
                        &step_stack,
                    )?;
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
                    let exec_cfg = self.exec_config_id();
                    let mut needed = Vec::new();
                    let mut decl_checks = Vec::new();
                    for (raw, (label_ref, is_exec)) in &dep_refs {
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
                        let dep_cfg = if *is_exec {
                            exec_cfg.clone()
                        } else {
                            frame.configured.config.clone()
                        };
                        decl_checks.push((
                            raw.clone(),
                            label_ref.clone(),
                            dep_cfg.clone(),
                            dep_decl_rec,
                        ));
                        needed.push(ConfiguredLabel {
                            target: label_ref.target.clone(),
                            config: dep_cfg,
                        });
                    }
                    frame.phase = FramePhase::Ready {
                        decl,
                        rule,
                        bzl_module,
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
                    bzl_module,
                    resolved_attrs,
                    dep_checks,
                    mut edges,
                } => {
                    let mut dep_cache: ResolvedDepMap = BTreeMap::new();
                    let mut dep_incompatible = false;
                    let mut dep_has_validations = false;
                    for (raw, label_ref, dep_cfg, dep_decl_rec) in dep_checks {
                        let (dep_analysis, dep_rec) =
                            self.read_ready_analysis(&ConfiguredLabel {
                                target: label_ref.target.clone(),
                                config: dep_cfg,
                            })?;
                        edges.push(make_edge(edges.len(), &dep_decl_rec));
                        edges.push(make_edge(edges.len(), &dep_rec));
                        if dep_analysis.incompatible {
                            dep_incompatible = true;
                            continue;
                        }
                        dep_has_validations |= dep_analysis.has_transitive_validations;
                        let providers = self.select_subtarget_providers(
                            &label_ref.target,
                            label_ref.subtarget.as_deref(),
                            &dep_analysis,
                        )?;
                        dep_cache.insert(raw, (label_ref.target, label_ref.subtarget, providers));
                    }
                    if dep_incompatible {
                        let rec = self.store_incompatible(&frame.encoded, edges)?;
                        finish_frame(
                            &mut owned_slots,
                            &mut active_order,
                            &mut active_set,
                            &frame.encoded,
                            rec.clone(),
                        );
                        last_result = Some(rec);
                        continue;
                    }
                    let host = SessionEvalHost { session: self };
                    self.counters
                        .targets_analyzed
                        .fetch_add(1, Ordering::Relaxed);
                    let eval_out = eval_rule_impl(
                        &rule,
                        &frame.configured,
                        bzl_module,
                        |heap| {
                            build_attrs_struct(
                                &decl,
                                &rule,
                                &resolved_attrs,
                                &dep_cache,
                                self.root_repo_name(),
                                heap,
                            )
                        },
                        &host,
                    )?;
                    let mut analysis = eval_out.analysis;
                    analysis.has_transitive_validations = dep_has_validations
                        || analysis
                            .providers
                            .contains(&CanonicalProviderId::validation_info());
                    normalize_declared_action_indices(&mut analysis, &frame.configured);
                    let step_stack = make_stack(&active_order, &active_set);
                    for host_path in eval_out.host_files {
                        let rec =
                            self.demand_node(&Key::HostFile { path: host_path }, &step_stack)?;
                        edges.push(make_edge(edges.len(), &rec));
                    }
                    for (section, key) in eval_out.config_reads {
                        let rec =
                            self.demand_node(&Key::ConfigValue { section, key }, &step_stack)?;
                        edges.push(make_edge(edges.len(), &rec));
                    }
                    let rec = self.store_analysis_node(&frame.encoded, analysis, edges)?;
                    finish_frame(
                        &mut owned_slots,
                        &mut active_order,
                        &mut active_set,
                        &frame.encoded,
                        rec.clone(),
                    );
                    last_result = Some(rec);
                }
            }
        }
        last_result
            .ok_or_else(|| anyhow!("missing analysis result for '{}'", root.target.canonical()))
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
        if parsed.target.repo == owner.repo || parsed.target.repo.as_str() == VIRTUAL_REPO {
            return Ok(parsed);
        }
        let resolved_repo = self
            .repo_graph
            .resolve_alias(&owner.repo, parsed.target.repo.as_str())
            .or_else(|err| {
                if self.repo_graph.get(&parsed.target.repo).is_some() {
                    Ok(parsed.target.repo)
                } else {
                    Err(err)
                }
            })?;
        Ok(LabelRef {
            target: CanonicalLabel {
                repo: resolved_repo,
                ..parsed.target
            },
            subtarget: parsed.subtarget,
        })
    }

    fn begin_recompute(
        &self,
        configured: &ConfiguredLabel,
        step_stack: &CallStack,
    ) -> Result<(FramePhase, Vec<ConfiguredLabel>)> {
        let (decl, decl_rec) = self.demand_target_decl(&configured.target, step_stack)?;
        let (rule, bzl_module, bzl_rec) = self.lookup_rule(&decl.rule, step_stack)?;
        let mut edges = vec![make_edge(0, &decl_rec)];
        if let Some(rec) = bzl_rec {
            edges.push(make_edge(edges.len(), &rec));
        }
        let select_conds = gather_config_prereqs(self, &decl, &rule)?;
        let needed: Vec<ConfiguredLabel> = select_conds
            .iter()
            .map(|(_, cond_label)| ConfiguredLabel {
                target: cond_label.clone(),
                config: configured.config.clone(),
            })
            .collect();
        Ok((
            FramePhase::AfterSelects {
                decl,
                rule,
                bzl_module,
                select_conds,
                edges,
            },
            needed,
        ))
    }

    fn try_finish_virtual(
        &self,
        configured: &ConfiguredLabel,
        encoded: &str,
    ) -> Result<Option<NodeRecord>> {
        let Some(virtual_result) = virtual_weld_target(&configured.target) else {
            return Ok(None);
        };
        Ok(Some(self.store_analysis_node(
            encoded,
            virtual_result,
            Vec::new(),
        )?))
    }

    fn check_constraints(
        &self,
        labels: &[CanonicalLabel],
        config_id: &ConfigId,
        active_constraints: &BTreeSet<CanonicalLabel>,
        attr_name: &str,
        edges: &mut Vec<Edge>,
    ) -> Result<bool> {
        let mut compatible = true;
        for compat_label in labels {
            let (analysis, rec) = self.read_ready_analysis(&ConfiguredLabel {
                target: compat_label.clone(),
                config: config_id.clone(),
            })?;
            edges.push(make_edge(edges.len(), &rec));
            let Some(fields) = analysis
                .providers
                .get(&CanonicalProviderId::constraint_value_info())
            else {
                bail!(
                    "{attr_name} entry '{}' does not provide ConstraintValueInfo",
                    compat_label.canonical()
                );
            };
            if let Some(ProviderValue::Label(label)) = fields.get("label")
                && !active_constraints.contains(label)
            {
                compatible = false;
            }
        }
        Ok(compatible)
    }

    fn store_incompatible(&self, encoded: &str, edges: Vec<Edge>) -> Result<NodeRecord> {
        self.store_analysis_node(
            encoded,
            AnalysisResult {
                providers: ProviderMap::new(),
                actions: Vec::new(),
                maps: Vec::new(),
                dynamics: Vec::new(),
                incompatible: true,
                has_transitive_validations: false,
            },
            edges,
        )
    }

    fn record_clean_skip(&self, encoded: &str) {
        if self.counted_clean_targets.insert(encoded.to_string()) {
            self.counters
                .targets_skipped_clean
                .fetch_add(1, Ordering::Relaxed);
        }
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
        edge_idx: usize,
    },
    AfterSelects {
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        select_conds: Vec<(String, CanonicalLabel)>,
        edges: Vec<Edge>,
    },
    CheckCompat {
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        target_compat_labels: Vec<CanonicalLabel>,
        exec_compat_labels: Vec<CanonicalLabel>,
        edges: Vec<Edge>,
    },
    Ready {
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        dep_checks: Vec<(String, LabelRef, ConfigId, NodeRecord)>,
        edges: Vec<Edge>,
    },
}

fn config_setting_from_analysis(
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
        && let Some(ProviderValue::Label(label)) = fields.get("label")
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

fn make_stack(active_order: &[String], active_set: &BTreeSet<String>) -> CallStack {
    CallStack {
        stack: active_order.to_vec(),
        active: active_set.iter().cloned().collect(),
    }
}

fn finish_frame(
    owned_slots: &mut BTreeMap<String, InFlightGuard<'_>>,
    active_order: &mut Vec<String>,
    active_set: &mut BTreeSet<String>,
    encoded: &str,
    record: NodeRecord,
) {
    active_set.remove(encoded);
    if active_order.last().is_some_and(|top| top == encoded) {
        active_order.pop();
    }
    if let Some(guard) = owned_slots.remove(encoded) {
        guard.complete(Ok(record));
    }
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
