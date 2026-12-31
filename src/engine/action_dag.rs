use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::cli::progress::BuildPhase;
use crate::cli::progress::ProgressReporter;
use crate::engine::CommandSession;
use crate::engine::exec_action::dynamic_action_matches;
use crate::engine::exec_action::dynamic_next_action_idx;
use crate::engine::materialize::collect_default_artifacts;
use crate::engine::scheduler::CallStack;
use crate::engine::testing::extract_env_specs;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::DynamicSpec;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::TSetNode;
use crate::model::Value;
use crate::model::WriteContent;
use crate::starlark::conv_cmd_json::collect_cmd_inputs_with_tsets;

type ActionNode = (ConfiguredLabel, u32);

const MAX_DYNAMIC_WAVES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrioritizedAction {
    pub(super) priority_ms: u64,
    pub(super) fanout: usize,
    pub(super) discovery_order: usize,
    pub(super) node: ActionNode,
}

impl Ord for PrioritizedAction {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority_ms
            .cmp(&other.priority_ms)
            .then_with(|| self.fanout.cmp(&other.fanout))
            .then_with(|| other.discovery_order.cmp(&self.discovery_order))
            .then_with(|| other.node.cmp(&self.node))
    }
}

impl PartialOrd for PrioritizedAction {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct ActionDagPlan {
    dependents: HashMap<ActionNode, Vec<ActionNode>>,
    in_degree: HashMap<ActionNode, usize>,
    priorities: HashMap<ActionNode, (u64, usize)>,
    discovery_order: HashMap<ActionNode, usize>,
    labels: HashMap<ActionNode, (String, String)>,
    has_dynamic_wave: bool,
}

struct DagRuntime {
    ready: BinaryHeap<PrioritizedAction>,
    in_degree: HashMap<ActionNode, usize>,
    active: usize,
    first_error: Option<Error>,
}

struct ActiveNodeGuard<'a> {
    state: &'a Mutex<DagRuntime>,
    condvar: &'a Condvar,
    node: &'a ActionNode,
    disarmed: bool,
}

impl ActiveNodeGuard<'_> {
    fn finish(
        mut self,
        outcome: Result<NodeRecord>,
        dependents: &HashMap<ActionNode, Vec<ActionNode>>,
        priorities: &HashMap<ActionNode, (u64, usize)>,
        discovery_order: &HashMap<ActionNode, usize>,
        progress: &ProgressReporter,
    ) {
        self.disarmed = true;
        let mut guard = self.state.lock();
        guard.active = guard.active.saturating_sub(1);
        match outcome {
            Ok(_) => {
                if let Some(downstream) = dependents.get(self.node) {
                    for dep in downstream {
                        if let Some(rem) = guard.in_degree.get_mut(dep) {
                            *rem = rem.saturating_sub(1);
                            if *rem == 0 {
                                let (priority_ms, fanout) =
                                    priorities.get(dep).copied().unwrap_or((1, 0));
                                let order = discovery_order.get(dep).copied().unwrap_or(usize::MAX);
                                guard.ready.push(PrioritizedAction {
                                    priority_ms,
                                    fanout,
                                    discovery_order: order,
                                    node: dep.clone(),
                                });
                            }
                        }
                    }
                }
            }
            Err(err) => {
                if guard.first_error.is_none() {
                    progress.report_error(&err);
                    guard.first_error = Some(err);
                }
            }
        }
        self.condvar.notify_all();
    }
}

impl Drop for ActiveNodeGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let mut guard = self.state.lock();
        guard.active = guard.active.saturating_sub(1);
        if guard.first_error.is_none() {
            guard.first_error = Some(anyhow!(
                "action worker panicked for '{}' action #{}",
                self.node.0.target.canonical(),
                self.node.1
            ));
        }
        self.condvar.notify_all();
    }
}

impl CommandSession<'_> {
    /// Pre-executes the dirty action DAG for `targets` in topological parallel waves.
    pub(super) fn prefetch_actions_for_targets(
        &self,
        targets: &[(ConfiguredLabel, Option<String>)],
        stack: &CallStack,
    ) -> Result<()> {
        self.progress.set_phase(BuildPhase::Analyzing);
        let analyzed = self
            .scheduler
            .map_parallel(targets.to_vec(), |(configured, subtarget)| {
                let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
                if analysis.incompatible {
                    return Ok(Vec::new());
                }
                let mut local_roots = Vec::new();
                self.collect_transitive_validation_artifacts(&configured, &mut local_roots)?;
                let providers = self.select_subtarget_providers(
                    &configured.target,
                    subtarget.as_deref(),
                    &analysis,
                )?;
                collect_default_artifacts(&providers, &mut local_roots);
                Ok(local_roots)
            });
        let mut roots = Vec::new();
        for item in analyzed {
            roots.extend(item?);
        }
        self.prefetch_actions_for_artifacts(&roots, stack)
    }

    /// Pre-executes the dirty build action DAG required before running `labels`.
    pub(super) fn prefetch_actions_for_tests(
        &self,
        labels: &[CanonicalLabel],
        stack: &CallStack,
    ) -> Result<()> {
        self.progress.set_phase(BuildPhase::Analyzing);
        let config_id = self.target_config_id();
        let mut roots = Vec::new();
        for label in labels {
            let configured = ConfiguredLabel {
                target: label.clone(),
                config: config_id.clone(),
            };
            let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
            if analysis.incompatible {
                continue;
            }
            self.collect_transitive_validation_artifacts(&configured, &mut roots)?;
            let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info()) else {
                continue;
            };
            let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
            if let Some(map_spec) = analysis.maps.iter().find(|spec| spec.is_test) {
                collect_cmd_inputs_with_tsets(&map_spec.discover_cmd, &resolve_tset, &mut roots);
                collect_cmd_inputs_with_tsets(&map_spec.run_cmd, &resolve_tset, &mut roots);
                roots.extend(map_spec.inputs.iter().cloned());
                for spec in map_spec.env.values() {
                    collect_cmd_inputs_with_tsets(spec, &resolve_tset, &mut roots);
                }
                continue;
            }
            if let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") {
                collect_cmd_inputs_with_tsets(cmd_spec, &resolve_tset, &mut roots);
            }
            for spec in extract_env_specs(test_info).values() {
                collect_cmd_inputs_with_tsets(spec, &resolve_tset, &mut roots);
            }
        }
        self.prefetch_actions_for_artifacts(&roots, stack)
    }

    /// Executes all non-`Valid` actions reachable from `roots` using up to `scheduler.jobs()` workers.
    pub(super) fn prefetch_actions_for_artifacts(
        &self,
        roots: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<()> {
        if roots.is_empty() {
            return Ok(());
        }
        let jobs = self.scheduler.jobs().max(1);
        for _ in 0..MAX_DYNAMIC_WAVES {
            let plan = self.discover_dirty_action_dag(roots, stack)?;
            if plan.in_degree.is_empty() {
                break;
            }
            let has_dynamic_wave = plan.has_dynamic_wave;
            let progressed = self.execute_action_dag(plan, jobs, stack)?;
            if !progressed || !has_dynamic_wave {
                break;
            }
        }
        Ok(())
    }

    fn discover_dirty_action_dag(
        &self,
        roots: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<ActionDagPlan> {
        let mut dependents: HashMap<ActionNode, Vec<ActionNode>> = HashMap::new();
        let mut in_degree: HashMap<ActionNode, usize> = HashMap::new();
        let mut weights: HashMap<ActionNode, u64> = HashMap::new();
        let mut labels: HashMap<ActionNode, (String, String)> = HashMap::new();
        let mut discovery_order: HashMap<ActionNode, usize> = HashMap::new();
        let mut next_order = 0usize;
        let mut visited: HashSet<ActionNode> = HashSet::new();
        let mut queue: VecDeque<ActionNode> = VecDeque::new();
        let mut has_dynamic_wave = false;
        let mut analysis_cache: HashMap<ConfiguredLabel, Arc<Value>> = HashMap::new();
        for artifact in roots {
            if let Some(node) = artifact_action_node(artifact)
                && self.is_action_dirty(&node)?
                && visited.insert(node.clone())
            {
                discovery_order.insert(node.clone(), next_order);
                next_order += 1;
                in_degree.entry(node.clone()).or_insert(0);
                queue.push_back(node);
            }
        }
        while let Some(node) = queue.pop_front() {
            let analysis_val = self.cached_analysis(&node.0, stack, &mut analysis_cache)?;
            let Value::TargetAnalysis(analysis) = analysis_val.as_ref() else {
                continue;
            };
            let action_opt = self.lookup_planned_action(analysis, &node.0, node.1, stack)?;
            let Some(action) = action_opt else {
                if let Some(dyn_spec) = find_dynamic_spec(analysis, node.1) {
                    has_dynamic_wave = true;
                    in_degree.remove(&node);
                    for input_id in &dyn_spec.inputs {
                        if let Some(dep_node) = artifact_action_node(input_id)
                            && self.is_action_dirty(&dep_node)?
                            && visited.insert(dep_node.clone())
                        {
                            discovery_order.insert(dep_node.clone(), next_order);
                            next_order += 1;
                            in_degree.entry(dep_node.clone()).or_insert(0);
                            queue.push_back(dep_node);
                        }
                    }
                }
                continue;
            };
            weights.insert(node.clone(), self.estimate_action_weight(&node, &action)?);
            let identifier = if action.identifier.is_empty() {
                node.0.target.canonical()
            } else {
                action.identifier.clone()
            };
            labels.insert(node.clone(), (action.category.clone(), identifier));
            let mut dep_nodes = HashSet::new();
            let mut visited_written = HashSet::new();
            self.collect_action_dep_nodes(
                &action.kind,
                stack,
                &mut analysis_cache,
                &mut visited_written,
                &mut dep_nodes,
            )?;
            for dep_node in dep_nodes {
                if dep_node == node || !self.is_action_dirty(&dep_node)? {
                    continue;
                }
                if visited.insert(dep_node.clone()) {
                    discovery_order.insert(dep_node.clone(), next_order);
                    next_order += 1;
                    in_degree.entry(dep_node.clone()).or_insert(0);
                    queue.push_back(dep_node.clone());
                }
                dependents.entry(dep_node).or_default().push(node.clone());
                *in_degree.entry(node.clone()).or_insert(0) += 1;
            }
        }
        let priorities = compute_critical_path_priorities(&in_degree, &dependents, &weights);
        Ok(ActionDagPlan {
            dependents,
            in_degree,
            priorities,
            discovery_order,
            labels,
            has_dynamic_wave,
        })
    }

    fn execute_action_dag(
        &self,
        plan: ActionDagPlan,
        jobs: usize,
        stack: &CallStack,
    ) -> Result<bool> {
        let ready: BinaryHeap<PrioritizedAction> = plan
            .in_degree
            .iter()
            .filter_map(|(node, degree)| {
                if *degree != 0 {
                    return None;
                }
                let (priority_ms, fanout) = plan.priorities.get(node).copied().unwrap_or((1, 0));
                let order = plan
                    .discovery_order
                    .get(node)
                    .copied()
                    .unwrap_or(usize::MAX);
                Some(PrioritizedAction {
                    priority_ms,
                    fanout,
                    discovery_order: order,
                    node: node.clone(),
                })
            })
            .collect();
        if ready.is_empty() {
            return Ok(false);
        }
        let worker_count = jobs.min(plan.in_degree.len()).max(1);
        self.progress.set_phase(BuildPhase::Building);
        self.progress.add_work(plan.in_degree.len());
        let state = Mutex::new(DagRuntime {
            ready,
            in_degree: plan.in_degree,
            active: 0,
            first_error: None,
        });
        let condvar = Condvar::new();
        let dependents = &plan.dependents;
        let priorities = &plan.priorities;
        let discovery_order = &plan.discovery_order;
        let labels = &plan.labels;
        let progress = &self.progress;
        self.scheduler.scope_workers(worker_count, || {
            loop {
                let next_node = {
                    let mut guard = state.lock();
                    loop {
                        if guard.first_error.is_some() {
                            return;
                        }
                        if let Some(item) = guard.ready.pop() {
                            guard.active += 1;
                            break item.node;
                        }
                        if guard.active == 0 {
                            return;
                        }
                        condvar.wait(&mut guard);
                    }
                };
                let active_guard = ActiveNodeGuard {
                    state: &state,
                    condvar: &condvar,
                    node: &next_node,
                    disarmed: false,
                };
                let owner_str = next_node.0.target.canonical();
                let (category, identifier) = labels
                    .get(&next_node)
                    .map(|(cat, id)| (cat.as_str(), id.as_str()))
                    .unwrap_or(("action", owner_str.as_str()));
                progress.work_item_started(&owner_str, next_node.1, category, identifier);
                let outcome = self.demand_node(
                    &Key::ActionExec {
                        owner: next_node.0.clone(),
                        action_idx: next_node.1,
                    },
                    stack,
                );
                let failed = outcome.is_err();
                active_guard.finish(outcome, dependents, priorities, discovery_order, progress);
                progress.work_item_finished(&owner_str, next_node.1, category, identifier, failed);
            }
        });
        if let Some(err) = state.into_inner().first_error {
            return Err(err);
        }
        Ok(true)
    }

    fn estimate_action_weight(&self, node: &ActionNode, action: &ActionSpec) -> Result<u64> {
        let encoded = Key::ActionExec {
            owner: node.0.clone(),
            action_idx: node.1,
        }
        .encode();
        if let Some(rec) = self.store.get_node(&encoded)?
            && let Some(Value::ActionExec(prev)) = rec.value.as_deref()
            && prev.duration_ms > 0
        {
            return Ok(prev.duration_ms);
        }
        Ok(action_kind_weight(&action.kind))
    }

    fn collect_action_dep_nodes(
        &self,
        kind: &ActionKind,
        stack: &CallStack,
        analysis_cache: &mut HashMap<ConfiguredLabel, Arc<Value>>,
        visited_written: &mut HashSet<ActionNode>,
        out: &mut HashSet<ActionNode>,
    ) -> Result<()> {
        let mut inputs = Vec::new();
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        collect_kind_inputs(kind, &resolve_tset, &mut inputs);
        let mut stack_ids = inputs;
        while let Some(id) = stack_ids.pop() {
            let Some(dep_node) = artifact_action_node(&id) else {
                continue;
            };
            out.insert(dep_node.clone());
            if !visited_written.insert(dep_node.clone()) {
                continue;
            }
            let analysis_val = self.cached_analysis(&dep_node.0, stack, analysis_cache)?;
            let Value::TargetAnalysis(analysis) = analysis_val.as_ref() else {
                continue;
            };
            let Some(action) =
                self.lookup_planned_action(analysis, &dep_node.0, dep_node.1, stack)?
            else {
                continue;
            };
            match &action.kind {
                ActionKind::Write {
                    with_inputs: true,
                    content: WriteContent::CmdArgs(spec),
                    ..
                } => collect_cmd_inputs_with_tsets(spec, &resolve_tset, &mut stack_ids),
                ActionKind::WriteJson { inputs, .. } if !inputs.is_empty() => {
                    stack_ids.extend(inputs.iter().cloned());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn lookup_planned_action<'a>(
        &self,
        analysis: &'a AnalysisResult,
        owner: &ConfiguredLabel,
        action_idx: u32,
        stack: &CallStack,
    ) -> Result<Option<Cow<'a, ActionSpec>>> {
        if let Ok(pos) = analysis
            .actions
            .binary_search_by_key(&action_idx, |item| item.idx)
        {
            return Ok(Some(Cow::Borrowed(&analysis.actions[pos])));
        }
        if let Some(dyn_spec) = find_dynamic_spec(analysis, action_idx) {
            if !self.dyn_inputs_ready(dyn_spec)? {
                return Ok(None);
            }
            let plan_rec = self.demand_node(
                &Key::DynamicPlan {
                    owner: owner.clone(),
                    dynamic_idx: dyn_spec.dynamic_idx,
                },
                stack,
            )?;
            let Some(Value::DynamicPlan { actions }) = plan_rec.value.as_deref() else {
                return Ok(None);
            };
            return Ok(actions
                .iter()
                .find(|item| dynamic_action_matches(item, dyn_spec, action_idx))
                .cloned()
                .map(Cow::Owned));
        }
        if action_idx < dynamic_next_action_idx(analysis) {
            return Ok(None);
        }
        for dyn_spec in &analysis.dynamics {
            if !self.dyn_inputs_ready(dyn_spec)? {
                continue;
            }
            let plan_rec = self.demand_node(
                &Key::DynamicPlan {
                    owner: owner.clone(),
                    dynamic_idx: dyn_spec.dynamic_idx,
                },
                stack,
            )?;
            if let Some(Value::DynamicPlan { actions }) = plan_rec.value.as_deref()
                && let Some(found) = actions
                    .iter()
                    .find(|item| dynamic_action_matches(item, dyn_spec, action_idx))
            {
                return Ok(Some(Cow::Owned(found.clone())));
            }
        }
        Ok(None)
    }

    fn dyn_inputs_ready(&self, dyn_spec: &DynamicSpec) -> Result<bool> {
        for input_id in &dyn_spec.inputs {
            if let Some(dep) = artifact_action_node(input_id)
                && self.is_action_dirty(&dep)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn cached_analysis(
        &self,
        label: &ConfiguredLabel,
        stack: &CallStack,
        cache: &mut HashMap<ConfiguredLabel, Arc<Value>>,
    ) -> Result<Arc<Value>> {
        if let Some(existing) = cache.get(label) {
            return Ok(Arc::clone(existing));
        }
        let rec = self.demand_target_analysis_iterative(label, stack)?;
        let value = rec
            .value
            .ok_or_else(|| anyhow!("missing TargetAnalysis for '{}'", label.target.canonical()))?;
        cache.insert(label.clone(), Arc::clone(&value));
        Ok(value)
    }

    fn is_action_dirty(&self, node: &ActionNode) -> Result<bool> {
        let key = Key::ActionExec {
            owner: node.0.clone(),
            action_idx: node.1,
        }
        .encode();
        Ok(self.store.get_node_state(&key)? != Some(NodeState::Valid))
    }
}

pub(super) fn artifact_action_node(id: &ArtifactId) -> Option<ActionNode> {
    match id {
        ArtifactId::Declared {
            owner, action_idx, ..
        } => Some((owner.clone(), *action_idx)),
        ArtifactId::Projected { base, .. } => artifact_action_node(base),
        ArtifactId::Source { .. } => None,
    }
}

fn find_dynamic_spec(analysis: &AnalysisResult, action_idx: u32) -> Option<&DynamicSpec> {
    analysis.dynamics.iter().find(|spec| {
        spec.output_action_indices
            .values()
            .any(|idx| *idx == action_idx)
    })
}

pub(super) fn collect_kind_inputs(
    kind: &ActionKind,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => {
            collect_cmd_inputs_with_tsets(cmd, resolve_tset, out);
            for spec in env.values() {
                collect_cmd_inputs_with_tsets(spec, resolve_tset, out);
            }
            if let Some(dir) = cwd {
                out.push(dir.clone());
            }
        }
        ActionKind::CopyFile { src, .. } => out.push(src.clone()),
        ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
            out.extend(entries.values().cloned());
        }
        ActionKind::FilteredDir { src_dir, .. } => out.push(src_dir.clone()),
        ActionKind::MergedDir { dirs, .. } => out.extend(dirs.iter().cloned()),
        ActionKind::ExtractArchive { archive, .. } => out.push(archive.clone()),
        ActionKind::Write { .. }
        | ActionKind::WriteJson { .. }
        | ActionKind::DownloadFile { .. } => {}
    }
}

fn action_kind_weight(kind: &ActionKind) -> u64 {
    match kind {
        ActionKind::Run { .. } => 100,
        ActionKind::ExtractArchive { .. } => 50,
        ActionKind::DownloadFile { .. } => 20,
        _ => 1,
    }
}

pub(super) fn compute_critical_path_priorities(
    in_degree: &HashMap<ActionNode, usize>,
    dependents: &HashMap<ActionNode, Vec<ActionNode>>,
    weights: &HashMap<ActionNode, u64>,
) -> HashMap<ActionNode, (u64, usize)> {
    let mut out_degree: HashMap<ActionNode, usize> = in_degree
        .keys()
        .map(|node| {
            let count = dependents.get(node).map_or(0, Vec::len);
            (node.clone(), count)
        })
        .collect();
    let mut reverse_deps: HashMap<ActionNode, Vec<ActionNode>> = HashMap::new();
    for (upstream, downstreams) in dependents {
        for downstream in downstreams {
            reverse_deps
                .entry(downstream.clone())
                .or_default()
                .push(upstream.clone());
        }
    }
    let mut queue: VecDeque<ActionNode> = out_degree
        .iter()
        .filter_map(|(node, degree)| (*degree == 0).then(|| node.clone()))
        .collect();
    let mut priorities: HashMap<ActionNode, (u64, usize)> = HashMap::new();
    while let Some(node) = queue.pop_front() {
        let self_weight = weights.get(&node).copied().unwrap_or(1).max(1);
        let downstreams = dependents.get(&node);
        let fanout = downstreams.map_or(0, Vec::len);
        let max_downstream = downstreams
            .into_iter()
            .flatten()
            .filter_map(|downstream| priorities.get(downstream).map(|(ms, _)| *ms))
            .max()
            .unwrap_or(0);
        priorities.insert(
            node.clone(),
            (self_weight.saturating_add(max_downstream), fanout),
        );
        if let Some(upstreams) = reverse_deps.get(&node) {
            for upstream in upstreams {
                if let Some(rem) = out_degree.get_mut(upstream) {
                    *rem = rem.saturating_sub(1);
                    if *rem == 0 {
                        queue.push_back(upstream.clone());
                    }
                }
            }
        }
    }
    priorities
}
