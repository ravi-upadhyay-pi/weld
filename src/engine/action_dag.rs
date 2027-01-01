use std::cmp::Ordering;
use std::collections::BTreeMap;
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
use crate::engine::EvictionDigestChanged;
use crate::engine::exec_action::collect_with_inputs_artifacts;
use crate::engine::exec_action::find_dynamic_spec_for_action;
use crate::engine::materialize::collect_default_artifacts;
use crate::engine::scheduler::CallStack;
use crate::engine::testing::extract_env_specs;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CacheUploadScope;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::TSetNode;
use crate::model::Value;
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

impl PrioritizedAction {
    fn from_plan(
        node: ActionNode,
        priorities: &HashMap<ActionNode, (u64, usize)>,
        discovery_order: &HashMap<ActionNode, usize>,
    ) -> Self {
        let (priority_ms, fanout) = priorities.get(&node).copied().unwrap_or((1, 0));
        let order = discovery_order.get(&node).copied().unwrap_or(usize::MAX);
        Self {
            priority_ms,
            fanout,
            discovery_order: order,
            node,
        }
    }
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

impl CommandSession<'_> {
    /// Pre-executes the dirty action DAG for `targets` in topological parallel waves.
    pub(super) fn prefetch_actions_for_targets(
        &self,
        targets: &[(ConfiguredLabel, Option<String>)],
        stack: &CallStack,
    ) -> Result<()> {
        self.prefetch_analyzed_targets(
            targets.to_vec(),
            stack,
            |(configured, subtarget)| {
                let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
                Ok((configured, analysis, subtarget))
            },
            |configured, analysis, subtarget, local_roots| {
                let providers = self.select_subtarget_providers(
                    &configured.target,
                    subtarget.as_deref(),
                    analysis,
                )?;
                collect_default_artifacts(&providers, local_roots);
                Ok(())
            },
        )
    }

    /// Pre-executes the dirty build action DAG required before running `labels`.
    pub(super) fn prefetch_actions_for_tests(
        &self,
        labels: &[CanonicalLabel],
        stack: &CallStack,
    ) -> Result<()> {
        let config_id = self.target_config_id();
        self.prefetch_analyzed_targets(
            labels.to_vec(),
            stack,
            |label| {
                let configured = ConfiguredLabel {
                    target: label,
                    config: config_id.clone(),
                };
                let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
                Ok((configured, analysis, ()))
            },
            |_configured, analysis, (), local_roots| {
                let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info())
                else {
                    return Ok(());
                };
                let resolve_tset = |id: &str| self.resolve_tset(id);
                if let Some(map_spec) = analysis.maps.iter().find(|spec| spec.is_test) {
                    collect_cmd_inputs_with_tsets(
                        &map_spec.discover_cmd,
                        &resolve_tset,
                        local_roots,
                    );
                    collect_cmd_inputs_with_tsets(&map_spec.run_cmd, &resolve_tset, local_roots);
                    local_roots.extend(map_spec.inputs.iter().cloned());
                    collect_env_cmd_inputs(&map_spec.env, &resolve_tset, local_roots);
                    return Ok(());
                }
                if let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") {
                    collect_cmd_inputs_with_tsets(cmd_spec, &resolve_tset, local_roots);
                }
                collect_env_cmd_inputs(&extract_env_specs(test_info)?, &resolve_tset, local_roots);
                Ok(())
            },
        )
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

    pub(super) fn is_action_dirty(&self, node: &ActionNode) -> Result<bool> {
        let key = Key::ActionExec {
            owner: node.0.clone(),
            action_idx: node.1,
        }
        .encode();
        Ok(self.store.get_node_state(&key)? != Some(NodeState::Valid))
    }

    fn prefetch_analyzed_targets<T, E>(
        &self,
        items: Vec<T>,
        stack: &CallStack,
        resolve: impl Fn(T) -> Result<(ConfiguredLabel, AnalysisResult, E)> + Sync + Send,
        collect_roots: impl Fn(&ConfiguredLabel, &AnalysisResult, E, &mut Vec<ArtifactId>) -> Result<()>
        + Sync
        + Send,
    ) -> Result<()>
    where
        T: Send,
    {
        self.progress.set_phase(BuildPhase::Analyzing);
        let analyzed = self.scheduler.map_parallel(items, |item| {
            let (configured, analysis, extra) = resolve(item)?;
            if analysis.incompatible {
                return Ok(Vec::new());
            }
            let mut local_roots = Vec::new();
            self.collect_transitive_validation_artifacts(&configured, &mut local_roots)?;
            collect_roots(&configured, &analysis, extra, &mut local_roots)?;
            Ok(local_roots)
        });
        let mut roots = Vec::new();
        for item in analyzed {
            roots.extend(item?);
        }
        self.prefetch_actions_for_artifacts(&roots, stack)
    }

    fn discover_dirty_action_dag(
        &self,
        roots: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<ActionDagPlan> {
        let mut discovery = DagDiscovery::new(self, stack);
        discovery.enqueue_dirty_from_artifacts(roots)?;
        if discovery.track_frontier {
            discovery.record_boundary_seeds(roots)?;
        }
        while let Some(node) = discovery.queue.pop_front() {
            let analysis_val = discovery.cached_analysis(&node.0)?;
            let Value::TargetAnalysis(analysis) = analysis_val.as_ref() else {
                continue;
            };
            let action_opt =
                self.lookup_action_spec(analysis, &node.0, node.1, true, stack, None)?;
            let Some(action) = action_opt else {
                if let Some(dyn_spec) = find_dynamic_spec_for_action(analysis, node.1) {
                    discovery.has_dynamic_wave = true;
                    discovery.deferred_dynamics.insert(node.clone());
                    discovery.in_degree.remove(&node);
                    if discovery
                        .deferred_dynamic_specs
                        .insert((node.0.clone(), dyn_spec.dynamic_idx))
                    {
                        discovery.enqueue_dirty_from_artifacts(&dyn_spec.inputs)?;
                        if discovery.track_frontier
                            && !self.repo_graph.is_immutable(&node.0.target.repo)
                        {
                            discovery.record_boundary_seeds(&dyn_spec.inputs)?;
                        }
                    }
                }
                continue;
            };
            discovery
                .weights
                .insert(node.clone(), self.estimate_action_weight(&node, &action)?);
            let identifier = if action.identifier.is_empty() {
                node.0.target.canonical()
            } else {
                action.identifier.clone()
            };
            discovery
                .labels
                .insert(node.clone(), (action.category.clone(), identifier));
            let dep_nodes = discovery.collect_action_dep_nodes(&action.kind)?;
            discovery.record_frontier_node(&node, &action.kind, &dep_nodes);
            let mut added_deps = 0usize;
            for dep_node in dep_nodes {
                if dep_node == node || !discovery.caches.is_dirty(self, &dep_node)? {
                    continue;
                }
                discovery.register_dirty(&dep_node);
                discovery
                    .dependents
                    .entry(dep_node)
                    .or_default()
                    .push(node.clone());
                added_deps += 1;
            }
            if added_deps > 0 {
                *discovery.in_degree.entry(node).or_insert(0) += added_deps;
            }
        }
        discovery.populate_frontier_actions();
        Ok(discovery.into_plan())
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
                (*degree == 0).then(|| {
                    PrioritizedAction::from_plan(
                        node.clone(),
                        &plan.priorities,
                        &plan.discovery_order,
                    )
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
                        self.scheduler.while_parked(|| condvar.wait(&mut guard));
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
                progress.work_item_finished(&owner_str, next_node.1, failed);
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

pub(super) fn collect_kind_inputs(
    kind: &ActionKind,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => {
            collect_cmd_inputs_with_tsets(cmd, resolve_tset, out);
            collect_env_cmd_inputs(env, resolve_tset, out);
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
                                guard.ready.push(PrioritizedAction::from_plan(
                                    dep.clone(),
                                    priorities,
                                    discovery_order,
                                ));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                if guard.first_error.is_none() {
                    if !err.is::<EvictionDigestChanged>() {
                        progress.report_error(&err);
                    }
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

#[derive(Default)]
struct DiscoveryCaches {
    analyses: HashMap<ConfiguredLabel, Arc<Value>>,
    dirty: HashMap<ActionNode, bool>,
    written_inputs: HashMap<ActionNode, Vec<ArtifactId>>,
}

impl DiscoveryCaches {
    fn is_dirty(&mut self, session: &CommandSession<'_>, node: &ActionNode) -> Result<bool> {
        if let Some(&cached) = self.dirty.get(node) {
            return Ok(cached);
        }
        let dirty = session.is_action_dirty(node)?;
        self.dirty.insert(node.clone(), dirty);
        Ok(dirty)
    }
}

struct DagDiscovery<'a, 'rt> {
    session: &'a CommandSession<'rt>,
    stack: &'a CallStack,
    caches: DiscoveryCaches,
    dependents: HashMap<ActionNode, Vec<ActionNode>>,
    in_degree: HashMap<ActionNode, usize>,
    weights: HashMap<ActionNode, u64>,
    labels: HashMap<ActionNode, (String, String)>,
    discovery_order: HashMap<ActionNode, usize>,
    next_order: usize,
    visited: HashSet<ActionNode>,
    deferred_dynamics: HashSet<ActionNode>,
    deferred_dynamic_specs: HashSet<(ConfiguredLabel, u32)>,
    queue: VecDeque<ActionNode>,
    has_dynamic_wave: bool,
    track_frontier: bool,
    boundary_seeds: HashSet<ActionNode>,
    remote_cacheable: HashSet<ActionNode>,
    forwarding_deps: HashMap<ActionNode, Vec<ActionNode>>,
}

impl<'a, 'rt> DagDiscovery<'a, 'rt> {
    fn new(session: &'a CommandSession<'rt>, stack: &'a CallStack) -> Self {
        Self {
            session,
            stack,
            caches: DiscoveryCaches::default(),
            dependents: HashMap::new(),
            in_degree: HashMap::new(),
            weights: HashMap::new(),
            labels: HashMap::new(),
            discovery_order: HashMap::new(),
            next_order: 0,
            visited: HashSet::new(),
            deferred_dynamics: HashSet::new(),
            deferred_dynamic_specs: HashSet::new(),
            queue: VecDeque::new(),
            has_dynamic_wave: false,
            track_frontier: session.upload_scope == CacheUploadScope::Frontier,
            boundary_seeds: HashSet::new(),
            remote_cacheable: HashSet::new(),
            forwarding_deps: HashMap::new(),
        }
    }

    fn record_boundary_seeds(&mut self, artifacts: &[ArtifactId]) -> Result<()> {
        let mut nodes = Vec::new();
        self.visit_written_input_nodes(artifacts.iter().cloned(), &mut nodes)?;
        for node in nodes {
            if self.session.repo_graph.is_immutable(&node.0.target.repo) {
                self.boundary_seeds.insert(node);
            }
        }
        Ok(())
    }

    fn record_frontier_node(
        &mut self,
        node: &ActionNode,
        kind: &ActionKind,
        dep_nodes: &HashSet<ActionNode>,
    ) {
        if !self.track_frontier {
            return;
        }
        if !self.session.repo_graph.is_immutable(&node.0.target.repo) {
            for dep in dep_nodes {
                if self.session.repo_graph.is_immutable(&dep.0.target.repo) {
                    self.boundary_seeds.insert(dep.clone());
                }
            }
            return;
        }
        if kind.uses_remote_action_cache() {
            self.remote_cacheable.insert(node.clone());
            return;
        }
        if kind.forwards_input_blobs() {
            let upstream = dep_nodes
                .iter()
                .filter(|dep| self.session.repo_graph.is_immutable(&dep.0.target.repo))
                .cloned()
                .collect();
            self.forwarding_deps.insert(node.clone(), upstream);
        }
    }

    fn populate_frontier_actions(&self) {
        if !self.track_frontier || self.boundary_seeds.is_empty() {
            return;
        }
        let mut queue: VecDeque<ActionNode> = self.boundary_seeds.iter().cloned().collect();
        let mut seen: HashSet<ActionNode> = self.boundary_seeds.clone();
        while let Some(node) = queue.pop_front() {
            if self.remote_cacheable.contains(&node) {
                self.session.frontier_actions.insert(node);
                continue;
            }
            let Some(upstream) = self.forwarding_deps.get(&node) else {
                continue;
            };
            for dep in upstream {
                if seen.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
    }

    fn into_plan(mut self) -> ActionDagPlan {
        prune_blocked_downstream(
            &self.deferred_dynamics,
            &mut self.dependents,
            &mut self.in_degree,
        );
        let priorities =
            compute_critical_path_priorities(&self.in_degree, &self.dependents, &self.weights);
        ActionDagPlan {
            dependents: self.dependents,
            in_degree: self.in_degree,
            priorities,
            discovery_order: self.discovery_order,
            labels: self.labels,
            has_dynamic_wave: self.has_dynamic_wave,
        }
    }

    fn register_dirty(&mut self, node: &ActionNode) {
        if !self.visited.insert(node.clone()) {
            return;
        }
        self.discovery_order.insert(node.clone(), self.next_order);
        self.next_order += 1;
        self.in_degree.entry(node.clone()).or_insert(0);
        self.queue.push_back(node.clone());
    }

    fn enqueue_dirty_from_artifacts(&mut self, artifacts: &[ArtifactId]) -> Result<()> {
        let mut nodes = Vec::new();
        self.visit_written_input_nodes(artifacts.iter().cloned(), &mut nodes)?;
        for node in nodes {
            if self.caches.is_dirty(self.session, &node)? {
                self.register_dirty(&node);
            }
        }
        Ok(())
    }

    fn collect_action_dep_nodes(&mut self, kind: &ActionKind) -> Result<HashSet<ActionNode>> {
        let mut initial = Vec::new();
        let resolve_tset = |id: &str| self.session.resolve_tset(id);
        collect_kind_inputs(kind, &resolve_tset, &mut initial);
        let mut visited_nodes = Vec::new();
        self.visit_written_input_nodes(initial, &mut visited_nodes)?;
        Ok(visited_nodes.into_iter().collect())
    }

    fn visit_written_input_nodes(
        &mut self,
        initial: impl IntoIterator<Item = ArtifactId>,
        out: &mut Vec<ActionNode>,
    ) -> Result<()> {
        let mut stack_ids: VecDeque<ArtifactId> = initial.into_iter().collect();
        let mut walked = HashSet::new();
        while let Some(id) = stack_ids.pop_front() {
            let Some(node) = artifact_action_node(&id) else {
                continue;
            };
            // Walk Write(with_inputs=True)/WriteJson even when the write node itself is Valid.
            if !walked.insert(node.clone()) {
                continue;
            }
            out.push(node.clone());
            stack_ids.extend(self.cached_written_inputs(&node)?);
        }
        Ok(())
    }

    fn cached_written_inputs(&mut self, node: &ActionNode) -> Result<Vec<ArtifactId>> {
        if let Some(existing) = self.caches.written_inputs.get(node) {
            return Ok(existing.clone());
        }
        let analysis_val = self.cached_analysis(&node.0)?;
        let mut extra = Vec::new();
        if let Value::TargetAnalysis(analysis) = analysis_val.as_ref()
            && let Some(action) = self
                .session
                .lookup_action_spec(analysis, &node.0, node.1, true, self.stack, None)?
        {
            let resolve_tset = |id: &str| self.session.resolve_tset(id);
            collect_with_inputs_artifacts(&action.kind, &resolve_tset, &mut extra);
        }
        self.caches
            .written_inputs
            .insert(node.clone(), extra.clone());
        Ok(extra)
    }

    fn cached_analysis(&mut self, label: &ConfiguredLabel) -> Result<Arc<Value>> {
        self.session
            .cached_analysis(label, self.stack, &mut self.caches.analyses)
    }
}

fn collect_env_cmd_inputs(
    env: &BTreeMap<String, CmdArgsSpec>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) {
    for spec in env.values() {
        collect_cmd_inputs_with_tsets(spec, resolve_tset, out);
    }
}

fn prune_blocked_downstream(
    deferred_dynamics: &HashSet<ActionNode>,
    dependents: &mut HashMap<ActionNode, Vec<ActionNode>>,
    in_degree: &mut HashMap<ActionNode, usize>,
) {
    if deferred_dynamics.is_empty() {
        return;
    }
    // Remove actions transitively waiting on deferred dynamic plans so wave progress totals stay exact.
    let mut blocked = HashSet::new();
    let mut queue: VecDeque<ActionNode> = deferred_dynamics.iter().cloned().collect();
    while let Some(node) = queue.pop_front() {
        if let Some(downstreams) = dependents.remove(&node) {
            for dep in downstreams {
                in_degree.remove(&dep);
                if blocked.insert(dep.clone()) {
                    queue.push_back(dep);
                }
            }
        }
    }
    for downstreams in dependents.values_mut() {
        downstreams.retain(|node| !blocked.contains(node) && !deferred_dynamics.contains(node));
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
