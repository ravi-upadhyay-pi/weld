pub mod config_eval;
pub mod hydrate;
pub mod normalize;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::environment::FrozenModule;

use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::config::select::resolve_attr_value;
use crate::engine::CommandSession;
use crate::engine::analysis::config_eval::WELD_VIRTUAL_REPO as VIRTUAL_REPO;
use crate::engine::analysis::config_eval::collect_compat_labels;
use crate::engine::analysis::config_eval::config_setting_from_analysis;
use crate::engine::analysis::config_eval::gather_config_prereqs;
use crate::engine::analysis::config_eval::resolve_missing_toolchain_deps;
use crate::engine::analysis::hydrate::ResolvedDepMap;
use crate::engine::analysis::hydrate::build_attrs_struct;
use crate::engine::analysis::hydrate::collect_dep_refs_for_attr;
use crate::engine::analysis::normalize::normalize_declared_action_indices;
use crate::engine::loading::SessionEvalHost;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::InFlightGuard;
use crate::engine::scheduler::SlotAcquire;
use crate::engine::scheduler::SlotError;
use crate::engine::scheduler::format_encoded_cycle;
use crate::engine::scheduler::make_edge;
use crate::model::AnalysisResult;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::LabelRef;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::TargetDecl;
use crate::model::Value;
use crate::starlark::RuleValue;
use crate::starlark::eval_rule_impl;
use crate::store::collect_dropped_prune_seeds;

pub use crate::engine::analysis::config_eval::WELD_VIRTUAL_REPO;
pub use crate::engine::analysis::config_eval::virtual_weld_target;

impl CommandSession<'_> {
    /// Returns the cached `ConfigId` for target-configured analysis.
    pub fn target_config_id(&self) -> ConfigId {
        self.target_config_id.clone()
    }

    /// Returns the cached `ConfigId` for exec-configured dependencies (identical when exec == target).
    pub fn exec_config_id(&self) -> ConfigId {
        self.exec_config_id.clone()
    }

    /// Loads `AnalysisResult` for `configured` iteratively (safe for 512+ deep dependency chains).
    pub fn demand_target_analysis(
        &self,
        configured: &ConfiguredLabel,
        stack: &CallStack,
    ) -> Result<(AnalysisResult, NodeRecord)> {
        let rec = self.demand_target_analysis_iterative(configured, stack)?;
        let Some(Value::TargetAnalysis(analysis)) = rec.value.as_deref() else {
            bail!(
                "missing TargetAnalysis value for '{}'",
                configured.target.canonical()
            );
        };
        Ok((analysis.clone(), rec))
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
        let mut owned_slots: BTreeMap<Vec<u8>, InFlightGuard<'_>> = BTreeMap::new();
        let outcome = self.run_analysis_loop(root, &root_key, outer_stack, &mut owned_slots);
        if let Err(err) = &outcome {
            let slot_err = SlotError::from_anyhow(err);
            for (_, guard) in mem::take(&mut owned_slots) {
                guard.complete(Err(slot_err.clone()));
            }
        }
        outcome
    }

    fn run_analysis_loop<'a>(
        &'a self,
        root: &ConfiguredLabel,
        root_key: &[u8],
        outer_stack: &CallStack,
        owned_slots: &mut BTreeMap<Vec<u8>, InFlightGuard<'a>>,
    ) -> Result<NodeRecord> {
        let mut state = AnalysisLoopState {
            root_key,
            active_order: outer_stack.stack.clone(),
            active_set: outer_stack.active.iter().cloned().collect(),
            owned_slots,
            work: vec![AnalysisFrame::inspect(root.clone())],
            last_result: None,
        };
        while let Some(frame) = state.work.pop() {
            let done = match frame.phase {
                FramePhase::Inspect => {
                    self.step_inspect(frame.configured, frame.encoded, &mut state)?
                }
                FramePhase::VerifySuspect {
                    existing,
                    edges,
                    edge_idx,
                } => self.step_verify_suspect(
                    frame.configured,
                    frame.encoded,
                    existing,
                    edges,
                    edge_idx,
                    &mut state,
                )?,
                FramePhase::AfterSelects {
                    decl,
                    rule,
                    bzl_module,
                    select_conds,
                    edges,
                } => self.step_after_selects(
                    frame.configured,
                    frame.encoded,
                    decl,
                    rule,
                    bzl_module,
                    select_conds,
                    edges,
                    &mut state,
                )?,
                FramePhase::CheckCompat {
                    decl,
                    rule,
                    bzl_module,
                    resolved_attrs,
                    target_compat_labels,
                    exec_compat_labels,
                    edges,
                } => self.step_check_compat(
                    frame.configured,
                    frame.encoded,
                    decl,
                    rule,
                    bzl_module,
                    resolved_attrs,
                    target_compat_labels,
                    exec_compat_labels,
                    edges,
                    &mut state,
                )?,
                FramePhase::Ready {
                    decl,
                    rule,
                    bzl_module,
                    resolved_attrs,
                    dep_checks,
                    edges,
                } => {
                    self.step_ready(
                        frame.configured,
                        frame.encoded,
                        decl,
                        rule,
                        bzl_module,
                        resolved_attrs,
                        dep_checks,
                        edges,
                        &mut state,
                    )?;
                    None
                }
            };
            if let Some(rec) = done {
                return Ok(rec);
            }
        }
        state
            .last_result
            .ok_or_else(|| anyhow!("missing analysis result for '{}'", root.target.canonical()))
    }

    fn step_inspect<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        if let Some(existing) = self.store.get_node(&encoded)?
            && existing.state == NodeState::Valid
            && existing.value.is_some()
        {
            self.record_clean_skip(&encoded);
            if encoded.as_slice() == state.root_key {
                return Ok(Some(existing));
            }
            state.last_result = Some(existing);
            return Ok(None);
        }
        if state.active_set.contains(&encoded) {
            bail!(
                "dependency cycle detected: {}",
                format_encoded_cycle(&state.active_order, &encoded)
            );
        }
        match self.scheduler.acquire_slot(&encoded, &state.active_order)? {
            SlotAcquire::Wait(slot, caller) => {
                let rec = self.scheduler.wait_for_target(slot, &encoded, caller)?;
                if encoded.as_slice() == state.root_key {
                    return Ok(Some(rec));
                }
                state.last_result = Some(rec);
                return Ok(None);
            }
            SlotAcquire::Own(guard) => {
                state.owned_slots.insert(encoded.clone(), guard);
            }
        }
        if let Some(existing) = self.store.get_node(&encoded)? {
            if existing.state == NodeState::Valid && existing.value.is_some() {
                self.record_clean_skip(&encoded);
                state.finish(&encoded, existing.clone());
                if encoded.as_slice() == state.root_key {
                    return Ok(Some(existing));
                }
                state.last_result = Some(existing);
                return Ok(None);
            }
            if existing.state == NodeState::Suspect && existing.value.is_some() {
                state.active_order.push(encoded.clone());
                state.active_set.insert(encoded.clone());
                let edges = self.store.get_forward_edges(&encoded)?;
                state.work.push(AnalysisFrame {
                    configured,
                    encoded,
                    phase: FramePhase::VerifySuspect {
                        existing,
                        edges,
                        edge_idx: 0,
                    },
                });
                return Ok(None);
            }
        }
        state.active_order.push(encoded.clone());
        state.active_set.insert(encoded.clone());
        self.start_or_finish_virtual(configured, encoded, state)?;
        Ok(None)
    }

    fn step_verify_suspect<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        existing: NodeRecord,
        edges: Arc<[Edge]>,
        edge_idx: usize,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        if edge_idx >= edges.len() {
            let updated_run_id = self.store.run_id();
            self.store.promote_node_valid(&encoded, updated_run_id)?;
            let promoted = NodeRecord {
                state: NodeState::Valid,
                error: None,
                updated_run_id,
                ..existing
            };
            self.record_clean_skip(&encoded);
            state.finish(&encoded, promoted.clone());
            state.last_result = Some(promoted);
            return Ok(None);
        }
        let dep_edge = edges[edge_idx].clone();
        let dep_key = Key::decode(&dep_edge.dep_key)?;
        if let Key::TargetAnalysis { label } = &dep_key
            && self.needs_target_work(&dep_edge.dep_key)?
        {
            if state.active_set.contains(&dep_edge.dep_key) {
                bail!(
                    "dependency cycle detected: {}",
                    format_encoded_cycle(&state.active_order, &dep_edge.dep_key)
                );
            }
            state.work.push(AnalysisFrame {
                configured,
                encoded,
                phase: FramePhase::VerifySuspect {
                    existing,
                    edges,
                    edge_idx,
                },
            });
            state.work.push(AnalysisFrame::inspect(label.clone()));
            return Ok(None);
        }
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let dep_rec = match dep_key {
            Key::TargetAnalysis { .. } => self.store.get_node(&dep_edge.dep_key)?,
            other => Some(self.demand_node(&other, &step_stack)?),
        };
        if let Some(rec) = dep_rec
            && rec.value_rev <= dep_edge.observed_rev
        {
            state.work.push(AnalysisFrame {
                configured,
                encoded,
                phase: FramePhase::VerifySuspect {
                    existing,
                    edges,
                    edge_idx: edge_idx + 1,
                },
            });
            return Ok(None);
        }
        self.start_or_finish_virtual(configured, encoded, state)?;
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn step_after_selects<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        select_conds: Vec<(String, CanonicalLabel)>,
        mut edges: Vec<Edge>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        let mut settings = BTreeMap::new();
        for (raw_cond, cond_label) in select_conds {
            let (analysis, rec) = self.read_ready_analysis(&ConfiguredLabel {
                target: cond_label.clone(),
                config: configured.config.clone(),
            })?;
            edges.push(make_edge(edges.len(), &rec));
            let spec = config_setting_from_analysis(&raw_cond, &cond_label, &analysis)?;
            settings.insert(raw_cond, spec);
        }
        let effective_config = self.config_for(&configured.config);
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let mut seen_config_keys = BTreeSet::new();
        for spec in settings.values() {
            for (section, entries) in &spec.config_values {
                for key in entries.keys() {
                    if seen_config_keys.insert((section.clone(), key.clone())) {
                        let rec = self.demand_node(
                            &Key::ConfigValue {
                                repo: None,
                                section: section.clone(),
                                key: key.clone(),
                            },
                            &step_stack,
                        )?;
                        edges.push(make_edge(edges.len(), &rec));
                    }
                }
            }
        }
        let target_compat_raw = decl
            .target_compatible_with
            .as_ref()
            .map(|raw| resolve_attr_value(raw, &settings, &effective_config))
            .transpose()?;
        let exec_compat_raw = decl
            .exec_compatible_with
            .as_ref()
            .map(|raw| resolve_attr_value(raw, &settings, &effective_config))
            .transpose()?;
        let mut alias_reads = BTreeSet::new();
        let target_compat_labels = collect_compat_labels(
            self,
            &decl.label,
            target_compat_raw.as_ref(),
            &mut alias_reads,
        )?;
        let mut exec_compat_labels = collect_compat_labels(
            self,
            &decl.label,
            exec_compat_raw.as_ref(),
            &mut alias_reads,
        )?;
        for raw_rule_exec in &rule.exec_compatible_with {
            exec_compat_labels.push(
                self.resolve_dep_label_tracked(&decl.label, raw_rule_exec, &mut alias_reads)?
                    .target,
            );
        }
        self.record_alias_edges(&alias_reads, &step_stack, &mut edges)?;
        let needed: Vec<ConfiguredLabel> = target_compat_labels
            .iter()
            .chain(exec_compat_labels.iter())
            .map(|label| ConfiguredLabel {
                target: label.clone(),
                config: configured.config.clone(),
            })
            .collect();
        let mut resolved_attrs = BTreeMap::new();
        for (attr_name, raw_val) in &decl.attrs {
            resolved_attrs.insert(
                attr_name.clone(),
                resolve_attr_value(raw_val, &settings, &effective_config)?,
            );
        }
        state.work.push(AnalysisFrame {
            configured,
            encoded,
            phase: FramePhase::CheckCompat {
                decl,
                rule,
                bzl_module,
                resolved_attrs,
                target_compat_labels,
                exec_compat_labels,
                edges,
            },
        });
        push_missing_targets(
            self,
            &mut state.work,
            &state.active_order,
            &state.active_set,
            needed,
        )?;
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn step_check_compat<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        mut resolved_attrs: BTreeMap<String, RawAttrValue>,
        target_compat_labels: Vec<CanonicalLabel>,
        exec_compat_labels: Vec<CanonicalLabel>,
        mut edges: Vec<Edge>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        let effective_config = self.config_for(&configured.config);
        let target_ok = self.check_constraints(
            &target_compat_labels,
            &configured.config,
            &effective_config.target_platform.constraints,
            "target_compatible_with",
            &mut edges,
        )?;
        let exec_ok = self.check_constraints(
            &exec_compat_labels,
            &configured.config,
            &effective_config.exec_platform.constraints,
            "exec_compatible_with",
            &mut edges,
        )?;
        if !target_ok || !exec_ok {
            let rec = self.store_incompatible(&encoded, edges)?;
            state.finish(&encoded, rec.clone());
            state.last_result = Some(rec);
            return Ok(None);
        }
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let mut alias_reads = BTreeSet::new();
        resolve_missing_toolchain_deps(
            self,
            &decl,
            &rule,
            &mut resolved_attrs,
            &mut edges,
            &mut alias_reads,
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
                &mut alias_reads,
                &mut dep_refs,
            )?;
        }
        self.record_alias_edges(&alias_reads, &step_stack, &mut edges)?;
        let exec_cfg = self.exec_config_id();
        let dep_entries: Vec<(String, LabelRef, bool)> = dep_refs
            .into_iter()
            .map(|(raw, (label_ref, is_exec))| (raw, label_ref, is_exec))
            .collect();
        let decl_targets: Vec<CanonicalLabel> = dep_entries
            .iter()
            .map(|(_, label_ref, _)| label_ref.target.clone())
            .collect();
        let resolved_decls = if decl_targets.len() > 1 && self.scheduler.has_idle_workers() {
            self.scheduler
                .map_parallel(decl_targets, |target| {
                    self.demand_target_decl(&target, &step_stack)
                })
                .into_iter()
                .collect::<Result<Vec<_>>>()?
        } else {
            decl_targets
                .into_iter()
                .map(|target| self.demand_target_decl(&target, &step_stack))
                .collect::<Result<Vec<_>>>()?
        };
        let mut needed = Vec::new();
        let mut dep_checks = Vec::with_capacity(dep_entries.len());
        for ((raw, label_ref, is_exec), (dep_decl, dep_decl_rec)) in
            dep_entries.into_iter().zip(resolved_decls)
        {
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
            let dep_cfg = if is_exec {
                exec_cfg.clone()
            } else {
                configured.config.clone()
            };
            dep_checks.push((raw, label_ref.clone(), dep_cfg.clone(), dep_decl_rec));
            needed.push(ConfiguredLabel {
                target: label_ref.target,
                config: dep_cfg,
            });
        }
        state.work.push(AnalysisFrame {
            configured,
            encoded,
            phase: FramePhase::Ready {
                decl,
                rule,
                bzl_module,
                resolved_attrs,
                dep_checks,
                edges,
            },
        });
        push_missing_targets(
            self,
            &mut state.work,
            &state.active_order,
            &state.active_set,
            needed,
        )?;
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn step_ready<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        decl: TargetDecl,
        rule: RuleValue,
        bzl_module: Option<FrozenModule>,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        dep_checks: Vec<(String, LabelRef, ConfigId, NodeRecord)>,
        mut edges: Vec<Edge>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<()> {
        let mut dep_cache: ResolvedDepMap = BTreeMap::new();
        let mut dep_incompatible = false;
        let mut dep_has_validations = false;
        for (raw, label_ref, dep_cfg, dep_decl_rec) in dep_checks {
            let (dep_analysis, dep_rec) = self.read_ready_analysis(&ConfiguredLabel {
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
            let rec = self.store_incompatible(&encoded, edges)?;
            state.finish(&encoded, rec.clone());
            state.last_result = Some(rec);
            return Ok(());
        }
        let host = SessionEvalHost::new(self);
        self.counters
            .targets_analyzed
            .fetch_add(1, Ordering::Relaxed);
        let eval_out = eval_rule_impl(
            &rule,
            &configured,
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
        let mut tset_nodes = eval_out.tset_nodes;
        analysis.has_transitive_validations = dep_has_validations
            || analysis
                .providers
                .contains(&CanonicalProviderId::validation_info());
        normalize_declared_action_indices(&mut analysis, &mut tset_nodes, &configured);
        analysis.actions.sort_by_key(|action| action.idx);
        for (node_id, node) in tset_nodes {
            self.store
                .put_tset_node(node_id, Arc::unwrap_or_clone(node))?;
        }
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let alias_reads = host.take_alias_reads();
        self.record_alias_edges(&alias_reads, &step_stack, &mut edges)?;
        for host_path in eval_out.host_files {
            let rec = self.demand_node(&Key::HostFile { path: host_path }, &step_stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
        for (repo, section, key) in eval_out.config_reads {
            let rec = self.demand_node(&Key::ConfigValue { repo, section, key }, &step_stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
        let rec = self.store_analysis_node(&encoded, analysis, edges)?;
        state.finish(&encoded, rec.clone());
        state.last_result = Some(rec);
        Ok(())
    }

    fn start_or_finish_virtual<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<()> {
        if let Some(rec) = self.try_finish_virtual(&configured, &encoded)? {
            state.finish(&encoded, rec.clone());
            state.last_result = Some(rec);
            return Ok(());
        }
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let (phase, needed) = self.begin_recompute(&configured, &step_stack)?;
        state.work.push(AnalysisFrame {
            configured,
            encoded,
            phase,
        });
        push_missing_targets(
            self,
            &mut state.work,
            &state.active_order,
            &state.active_set,
            needed,
        )
    }

    fn config_for(&self, config_id: &ConfigId) -> ConfigContext {
        if *config_id == self.exec_config_id() {
            return self.config.for_exec();
        }
        self.config.clone()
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
        let mut ignored = BTreeSet::new();
        self.resolve_dep_label_tracked(owner, raw, &mut ignored)
    }

    pub(super) fn resolve_dep_label_tracked(
        &self,
        owner: &CanonicalLabel,
        raw: &str,
        alias_reads: &mut BTreeSet<(RepoId, String)>,
    ) -> Result<LabelRef> {
        let parsed = LabelRef::parse(raw, &owner.repo, &owner.package)?;
        if parsed.target.repo == owner.repo || parsed.target.repo.as_str() == VIRTUAL_REPO {
            return Ok(parsed);
        }
        let raw_alias = parsed.target.repo.as_str();
        let resolved_repo = match self.repo_graph.resolve_alias(&owner.repo, raw_alias) {
            Ok(resolved) => {
                alias_reads.insert((owner.repo.clone(), raw_alias.to_string()));
                resolved
            }
            Err(err) => {
                if self.repo_graph.get(&parsed.target.repo).is_some() {
                    alias_reads.insert((owner.repo.clone(), raw_alias.to_string()));
                    parsed.target.repo
                } else {
                    return Err(err);
                }
            }
        };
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
        let mut alias_reads = BTreeSet::new();
        let select_conds = gather_config_prereqs(self, &decl, &rule, &mut alias_reads)?;
        self.record_alias_edges(&alias_reads, step_stack, &mut edges)?;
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
        encoded: &[u8],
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
            if let Some(ProviderValue::Label { label, .. }) = fields.get("label")
                && !active_constraints.contains(label)
            {
                compatible = false;
            }
        }
        Ok(compatible)
    }

    fn store_incompatible(&self, encoded: &[u8], edges: Vec<Edge>) -> Result<NodeRecord> {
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

    fn record_clean_skip(&self, encoded: &[u8]) {
        if self.counted_clean_targets.insert(encoded.to_vec()) {
            self.counters
                .targets_skipped_clean
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn needs_target_work(&self, encoded: &[u8]) -> Result<bool> {
        Ok(self.store.get_node_state(encoded)? != Some(NodeState::Valid))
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
        let Some(Value::TargetAnalysis(analysis)) = rec.value.as_deref() else {
            bail!(
                "invalid TargetAnalysis value for '{}'",
                configured.target.canonical()
            );
        };
        Ok((analysis.clone(), rec))
    }

    fn store_analysis_node(
        &self,
        encoded: &[u8],
        analysis: AnalysisResult,
        edges: Vec<Edge>,
    ) -> Result<NodeRecord> {
        let new_val = Value::TargetAnalysis(analysis);
        let prev = self.store.get_node(encoded)?;
        let value_rev = match prev
            .as_ref()
            .and_then(|rec| rec.value.as_deref().map(|val| (rec.value_rev, val)))
        {
            Some((old_rev, old_val)) if old_val.semantic_eq(&new_val) => {
                self.counters
                    .targets_early_cutoff
                    .fetch_add(1, Ordering::Relaxed);
                old_rev
            }
            _ => self.store.alloc_rev(),
        };
        let dropped_seeds = match prev.as_ref().and_then(|rec| rec.value.as_deref()) {
            Some(old_val) => {
                let key = Key::decode(encoded)?;
                collect_dropped_prune_seeds(&key, old_val, &new_val)
            }
            None => Vec::new(),
        };
        let rec = NodeRecord {
            key: encoded.to_vec(),
            kind: KeyKind::TargetAnalysis,
            state: NodeState::Valid,
            value_rev,
            value: Some(Arc::new(new_val)),
            error: None,
            updated_run_id: self.store.run_id(),
        };
        self.store.put_node(rec.clone(), Some(edges.into()))?;
        if !dropped_seeds.is_empty() {
            self.store.mark_prune_seeds(&dropped_seeds);
        }
        Ok(rec)
    }
}

struct AnalysisLoopState<'a, 'b> {
    root_key: &'b [u8],
    active_order: Vec<Vec<u8>>,
    active_set: BTreeSet<Vec<u8>>,
    owned_slots: &'b mut BTreeMap<Vec<u8>, InFlightGuard<'a>>,
    work: Vec<AnalysisFrame>,
    last_result: Option<NodeRecord>,
}

impl<'a> AnalysisLoopState<'a, '_> {
    fn finish(&mut self, encoded: &[u8], record: NodeRecord) {
        self.active_set.remove(encoded);
        if self
            .active_order
            .last()
            .is_some_and(|top| top.as_slice() == encoded)
        {
            self.active_order.pop();
        }
        if let Some(guard) = self.owned_slots.remove(encoded) {
            guard.complete(Ok(record));
        }
    }
}

struct AnalysisFrame {
    configured: ConfiguredLabel,
    encoded: Vec<u8>,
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
        edges: Arc<[Edge]>,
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

fn make_stack(active_order: &[Vec<u8>], active_set: &BTreeSet<Vec<u8>>) -> CallStack {
    CallStack {
        stack: active_order.to_vec(),
        active: active_set.iter().cloned().collect(),
    }
}

fn push_missing_targets(
    session: &CommandSession<'_>,
    work: &mut Vec<AnalysisFrame>,
    active_order: &[Vec<u8>],
    active_set: &BTreeSet<Vec<u8>>,
    needed: Vec<ConfiguredLabel>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    for label in needed {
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
                format_encoded_cycle(active_order, &encoded)
            );
        }
        missing.push(label);
    }
    if missing.len() > 1 && session.scheduler.has_idle_workers() {
        let step_stack = make_stack(active_order, active_set);
        let outcomes = session.scheduler.map_parallel(missing, |label| {
            session.demand_target_analysis_iterative(&label, &step_stack)
        });
        for outcome in outcomes {
            outcome?;
        }
        return Ok(());
    }
    for label in missing.into_iter().rev() {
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
