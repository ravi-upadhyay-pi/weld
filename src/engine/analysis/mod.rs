pub mod config_eval;
pub mod hydrate;
pub mod normalize;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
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
use crate::engine::analysis::config_eval::collect_compat_labels;
use crate::engine::analysis::config_eval::config_setting_from_analysis;
use crate::engine::analysis::config_eval::constraint_value_label;
use crate::engine::analysis::config_eval::gather_config_prereqs;
use crate::engine::analysis::config_eval::resolve_missing_toolchain_deps;
use crate::engine::analysis::config_eval::virtual_weld_target;
use crate::engine::analysis::hydrate::ResolvedDepMap;
use crate::engine::analysis::hydrate::build_attrs_struct;
use crate::engine::analysis::hydrate::collect_dep_refs_for_attr;
use crate::engine::analysis::normalize::normalize_declared_action_indices;
use crate::engine::loading::SessionEvalHost;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::DemandStatus;
use crate::engine::scheduler::InFlightGuard;
use crate::engine::scheduler::SlotAcquire;
use crate::engine::scheduler::SlotError;
use crate::engine::scheduler::commit_computed_node;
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

pub use crate::engine::analysis::config_eval::WELD_VIRTUAL_REPO;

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
        if parsed.target.repo == owner.repo || parsed.target.repo.as_str() == WELD_VIRTUAL_REPO {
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
            active_set: outer_stack.active.clone(),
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
                FramePhase::AfterSelects { ctx, select_conds } => self.step_after_selects(
                    frame.configured,
                    frame.encoded,
                    ctx,
                    select_conds,
                    &mut state,
                )?,
                FramePhase::CheckCompat {
                    ctx,
                    resolved_attrs,
                    compat,
                } => self.step_check_compat(
                    frame.configured,
                    frame.encoded,
                    ctx,
                    resolved_attrs,
                    compat,
                    &mut state,
                )?,
                FramePhase::Ready {
                    ctx,
                    resolved_attrs,
                    dep_checks,
                } => {
                    self.step_ready(
                        frame.configured,
                        frame.encoded,
                        ctx,
                        resolved_attrs,
                        dep_checks,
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
            if existing.updated_run_id < self.store.run_id() {
                self.record_clean_skip(&encoded);
            }
            return Ok(state.yield_node(&encoded, existing));
        }
        check_cycle(&state.active_order, &state.active_set, &encoded)?;
        match self.scheduler.acquire_slot(&encoded, &state.active_order)? {
            SlotAcquire::Wait(wait) => {
                let rec = self.scheduler.wait_for_slot(wait, &encoded)?;
                return Ok(state.yield_node(&encoded, rec));
            }
            SlotAcquire::Own(guard) => {
                state.owned_slots.insert(encoded.clone(), guard);
            }
        }
        if let Some(existing) = self.store.get_node(&encoded)? {
            if existing.state == NodeState::Valid && existing.value.is_some() {
                if existing.updated_run_id < self.store.run_id() {
                    self.record_clean_skip(&encoded);
                }
                state.finish(&encoded, existing.clone());
                return Ok(state.yield_node(&encoded, existing));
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
            state.finish(&encoded, promoted);
            return Ok(None);
        }
        let dep_edge = edges[edge_idx].clone();
        let dep_key = Key::decode(&dep_edge.dep_key)?;
        if let Key::TargetAnalysis { label } = &dep_key
            && self.needs_target_work(&dep_edge.dep_key)?
        {
            check_cycle(&state.active_order, &state.active_set, &dep_edge.dep_key)?;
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
        let dep_rec = match dep_key {
            Key::TargetAnalysis { .. } => self.store.get_node(&dep_edge.dep_key)?,
            other => {
                let step_stack = make_stack(&state.active_order, &state.active_set);
                Some(self.demand_node(&other, &step_stack)?)
            }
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

    fn step_after_selects<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        mut ctx: TargetFrameContext,
        select_conds: Vec<(String, CanonicalLabel)>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        let mut settings = BTreeMap::new();
        for (raw_cond, cond_label) in select_conds {
            let rec = self.read_ready_analysis(&ConfiguredLabel {
                target: cond_label.clone(),
                config: configured.config.clone(),
            })?;
            let analysis = analysis_ref(&rec, &cond_label)?;
            ctx.edges.push(make_edge(ctx.edges.len(), &rec));
            let spec = config_setting_from_analysis(&raw_cond, &cond_label, analysis)?;
            settings.insert(raw_cond, spec);
        }
        let effective_config = self.config_for(&configured.config);
        let mut lazy_stack = None;
        let mut seen_config_keys = BTreeSet::new();
        for spec in settings.values() {
            for (section, entries) in &spec.config_values {
                for key in entries.keys() {
                    if seen_config_keys.insert((section.clone(), key.clone())) {
                        let step_stack =
                            ensure_stack(&mut lazy_stack, &state.active_order, &state.active_set);
                        let rec = self.demand_node(
                            &Key::ConfigValue {
                                repo: None,
                                section: section.clone(),
                                key: key.clone(),
                            },
                            step_stack,
                        )?;
                        ctx.edges.push(make_edge(ctx.edges.len(), &rec));
                    }
                }
            }
        }
        let target_compat_raw = ctx
            .decl
            .target_compatible_with
            .as_ref()
            .map(|raw| resolve_attr_value(raw, &settings, &effective_config))
            .transpose()?;
        let exec_compat_raw = ctx
            .decl
            .exec_compatible_with
            .as_ref()
            .map(|raw| resolve_attr_value(raw, &settings, &effective_config))
            .transpose()?;
        let mut alias_reads = BTreeSet::new();
        let target_compat_labels = collect_compat_labels(
            self,
            &ctx.decl.label,
            target_compat_raw.as_ref(),
            &mut alias_reads,
        )?;
        let mut exec_compat_labels = collect_compat_labels(
            self,
            &ctx.decl.label,
            exec_compat_raw.as_ref(),
            &mut alias_reads,
        )?;
        for raw_rule_exec in &ctx.rule.exec_compatible_with {
            exec_compat_labels.push(
                self.resolve_dep_label_tracked(&ctx.decl.label, raw_rule_exec, &mut alias_reads)?
                    .target,
            );
        }
        if !alias_reads.is_empty() {
            let step_stack = ensure_stack(&mut lazy_stack, &state.active_order, &state.active_set);
            self.record_alias_edges(&alias_reads, step_stack, &mut ctx.edges)?;
        }
        let needed: Vec<ConfiguredLabel> = target_compat_labels
            .iter()
            .chain(exec_compat_labels.iter())
            .map(|label| ConfiguredLabel {
                target: label.clone(),
                config: configured.config.clone(),
            })
            .collect();
        let mut resolved_attrs = BTreeMap::new();
        for (attr_name, raw_val) in &ctx.decl.attrs {
            resolved_attrs.insert(
                attr_name.clone(),
                resolve_attr_value(raw_val, &settings, &effective_config)?,
            );
        }
        state.work.push(AnalysisFrame {
            configured,
            encoded,
            phase: FramePhase::CheckCompat {
                ctx,
                resolved_attrs,
                compat: CompatLabels {
                    target: target_compat_labels,
                    exec: exec_compat_labels,
                },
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

    fn step_check_compat<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        mut ctx: TargetFrameContext,
        mut resolved_attrs: BTreeMap<String, RawAttrValue>,
        compat: CompatLabels,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<Option<NodeRecord>> {
        let effective_config = self.config_for(&configured.config);
        let target_ok = self.check_constraints(
            &compat.target,
            &configured.config,
            &effective_config.target_platform.constraints,
            "target_compatible_with",
            &mut ctx.edges,
        )?;
        let exec_ok = self.check_constraints(
            &compat.exec,
            &configured.config,
            &effective_config.exec_platform.constraints,
            "exec_compatible_with",
            &mut ctx.edges,
        )?;
        if !target_ok || !exec_ok {
            let rec = self.store_incompatible(&encoded, ctx.edges)?;
            state.finish(&encoded, rec);
            return Ok(None);
        }
        let step_stack = make_stack(&state.active_order, &state.active_set);
        let mut alias_reads = BTreeSet::new();
        resolve_missing_toolchain_deps(
            self,
            &ctx.decl,
            &ctx.rule,
            &mut resolved_attrs,
            &mut ctx.edges,
            &mut alias_reads,
            &step_stack,
        )?;
        let mut dep_refs: BTreeMap<String, (LabelRef, bool)> = BTreeMap::new();
        for (attr_name, val) in &resolved_attrs {
            let attr_kind = ctx.rule.attrs.get(attr_name).map(|spec| &spec.kind);
            collect_dep_refs_for_attr(
                self,
                &ctx.decl.label,
                attr_name,
                val,
                attr_kind,
                &mut alias_reads,
                &mut dep_refs,
            )?;
        }
        if !alias_reads.is_empty() {
            self.record_alias_edges(&alias_reads, &step_stack, &mut ctx.edges)?;
        }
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
                .is_visible_to(&ctx.decl.label, &label_ref.target)
            {
                bail!(
                    "visibility error: '{}' cannot depend on '{}'",
                    ctx.decl.label.canonical(),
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
                ctx,
                resolved_attrs,
                dep_checks,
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

    fn step_ready<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        mut ctx: TargetFrameContext,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        dep_checks: Vec<(String, LabelRef, ConfigId, NodeRecord)>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<()> {
        let mut dep_cache: ResolvedDepMap = BTreeMap::new();
        let mut dep_incompatible = false;
        let mut dep_has_validations = false;
        for (raw, label_ref, dep_cfg, dep_decl_rec) in dep_checks {
            let dep_rec = self.read_ready_analysis(&ConfiguredLabel {
                target: label_ref.target.clone(),
                config: dep_cfg,
            })?;
            let dep_analysis = analysis_ref(&dep_rec, &label_ref.target)?;
            ctx.edges.push(make_edge(ctx.edges.len(), &dep_decl_rec));
            ctx.edges.push(make_edge(ctx.edges.len(), &dep_rec));
            if dep_analysis.incompatible {
                dep_incompatible = true;
                continue;
            }
            dep_has_validations |= dep_analysis.has_transitive_validations;
            let providers = self.select_subtarget_providers(
                &label_ref.target,
                label_ref.subtarget.as_deref(),
                dep_analysis,
            )?;
            dep_cache.insert(raw, (label_ref.target, label_ref.subtarget, providers));
        }
        if dep_incompatible {
            let rec = self.store_incompatible(&encoded, ctx.edges)?;
            state.finish(&encoded, rec);
            return Ok(());
        }
        let host = SessionEvalHost::new(self);
        self.counters
            .targets_analyzed
            .fetch_add(1, Ordering::Relaxed);
        let eval_out = eval_rule_impl(
            &ctx.rule,
            &configured,
            ctx.bzl_module,
            |heap| {
                build_attrs_struct(
                    &ctx.decl,
                    &ctx.rule,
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
        let alias_reads = host.take_alias_reads();
        self.record_eval_observations(
            tset_nodes,
            &alias_reads,
            eval_out.host_files,
            eval_out.config_reads,
            || make_stack(&state.active_order, &state.active_set),
            &mut ctx.edges,
        )?;
        let rec = self.store_analysis_node(&encoded, analysis, ctx.edges)?;
        state.finish(&encoded, rec);
        Ok(())
    }

    fn start_or_finish_virtual<'a>(
        &'a self,
        configured: ConfiguredLabel,
        encoded: Vec<u8>,
        state: &mut AnalysisLoopState<'a, '_>,
    ) -> Result<()> {
        if let Some(rec) = self.try_finish_virtual(&configured, &encoded)? {
            state.finish(&encoded, rec);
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
        let select_conds = gather_config_prereqs(self, &decl, &mut alias_reads)?;
        if !alias_reads.is_empty() {
            self.record_alias_edges(&alias_reads, step_stack, &mut edges)?;
        }
        let needed: Vec<ConfiguredLabel> = select_conds
            .iter()
            .map(|(_, cond_label)| ConfiguredLabel {
                target: cond_label.clone(),
                config: configured.config.clone(),
            })
            .collect();
        Ok((
            FramePhase::AfterSelects {
                ctx: TargetFrameContext {
                    decl,
                    rule,
                    bzl_module,
                    edges,
                },
                select_conds,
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
            let rec = self.read_ready_analysis(&ConfiguredLabel {
                target: compat_label.clone(),
                config: config_id.clone(),
            })?;
            let analysis = analysis_ref(&rec, compat_label)?;
            edges.push(make_edge(edges.len(), &rec));
            if let Some(label) = constraint_value_label(analysis, compat_label, attr_name)?
                && !active_constraints.contains(&label)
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

    fn read_ready_analysis(&self, configured: &ConfiguredLabel) -> Result<NodeRecord> {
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
        let _ = analysis_ref(&rec, &configured.target)?;
        Ok(rec)
    }

    fn store_analysis_node(
        &self,
        encoded: &[u8],
        analysis: AnalysisResult,
        edges: Vec<Edge>,
    ) -> Result<NodeRecord> {
        let prev = self.store.get_node(encoded)?;
        let (rec, status) = commit_computed_node(
            self.store.as_ref(),
            KeyKind::TargetAnalysis,
            encoded,
            prev.as_ref(),
            Value::TargetAnalysis(analysis),
            edges,
            || Key::decode(encoded),
        )?;
        if status == DemandStatus::RecomputedCutoff {
            self.counters
                .targets_early_cutoff
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(rec)
    }
}

struct CompatLabels {
    target: Vec<CanonicalLabel>,
    exec: Vec<CanonicalLabel>,
}

struct TargetFrameContext {
    decl: TargetDecl,
    rule: RuleValue,
    bzl_module: Option<FrozenModule>,
    edges: Vec<Edge>,
}

struct AnalysisLoopState<'a, 'b> {
    root_key: &'b [u8],
    active_order: Vec<Vec<u8>>,
    active_set: HashSet<Vec<u8>>,
    owned_slots: &'b mut BTreeMap<Vec<u8>, InFlightGuard<'a>>,
    work: Vec<AnalysisFrame>,
    last_result: Option<NodeRecord>,
}

impl<'a> AnalysisLoopState<'a, '_> {
    fn yield_node(&mut self, encoded: &[u8], record: NodeRecord) -> Option<NodeRecord> {
        if encoded == self.root_key {
            return Some(record);
        }
        self.last_result = Some(record);
        None
    }

    fn finish(&mut self, encoded: &[u8], record: NodeRecord) {
        self.active_set.remove(encoded);
        if self
            .active_order
            .last()
            .is_some_and(|top| top.as_slice() == encoded)
        {
            self.active_order.pop();
        }
        self.last_result = Some(record.clone());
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
        ctx: TargetFrameContext,
        select_conds: Vec<(String, CanonicalLabel)>,
    },
    CheckCompat {
        ctx: TargetFrameContext,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        compat: CompatLabels,
    },
    Ready {
        ctx: TargetFrameContext,
        resolved_attrs: BTreeMap<String, RawAttrValue>,
        dep_checks: Vec<(String, LabelRef, ConfigId, NodeRecord)>,
    },
}

fn analysis_ref<'a>(rec: &'a NodeRecord, target: &CanonicalLabel) -> Result<&'a AnalysisResult> {
    match rec.value.as_deref() {
        Some(Value::TargetAnalysis(analysis)) => Ok(analysis),
        _ => bail!("invalid TargetAnalysis value for '{}'", target.canonical()),
    }
}

fn check_cycle(
    active_order: &[Vec<u8>],
    active_set: &HashSet<Vec<u8>>,
    encoded: &[u8],
) -> Result<()> {
    if active_set.contains(encoded) {
        bail!(
            "dependency cycle detected: {}",
            format_encoded_cycle(active_order, encoded)
        );
    }
    Ok(())
}

fn ensure_stack<'a>(
    slot: &'a mut Option<CallStack>,
    active_order: &[Vec<u8>],
    active_set: &HashSet<Vec<u8>>,
) -> &'a CallStack {
    slot.get_or_insert_with(|| make_stack(active_order, active_set))
}

fn make_stack(active_order: &[Vec<u8>], active_set: &HashSet<Vec<u8>>) -> CallStack {
    CallStack {
        stack: active_order.to_vec(),
        active: active_set.clone(),
    }
}

fn push_missing_targets(
    session: &CommandSession<'_>,
    work: &mut Vec<AnalysisFrame>,
    active_order: &[Vec<u8>],
    active_set: &HashSet<Vec<u8>>,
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
        check_cycle(active_order, active_set, &encoded)?;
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
