use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::thread;

use anyhow::Error;
use anyhow::Result;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::engine::Session;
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
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::Value;
use crate::model::WriteContent;
use crate::starlark::conv_cmd_json::collect_cmd_inputs;

type ActionNode = (ConfiguredLabel, u32);

const MAX_DYNAMIC_WAVES: usize = 16;

struct ActionDagPlan {
    dependents: HashMap<ActionNode, Vec<ActionNode>>,
    in_degree: HashMap<ActionNode, usize>,
    has_dynamic_wave: bool,
}

struct DagRuntime {
    ready: VecDeque<ActionNode>,
    in_degree: HashMap<ActionNode, usize>,
    active: usize,
    first_error: Option<Error>,
}

impl Session {
    /// Pre-executes the dirty action DAG for `targets` in topological parallel waves.
    pub(super) fn prefetch_actions_for_targets(
        &self,
        targets: &[(ConfiguredLabel, Option<String>)],
        stack: &CallStack,
    ) -> Result<()> {
        let mut roots = Vec::new();
        for (configured, subtarget) in targets {
            let (analysis, _) = self.demand_target_analysis(configured, stack)?;
            if analysis.incompatible {
                continue;
            }
            self.collect_transitive_validation_artifacts(configured, &mut roots)?;
            let providers = self.select_subtarget_providers(
                &configured.target,
                subtarget.as_deref(),
                &analysis,
            )?;
            collect_default_artifacts(&providers, &mut roots);
        }
        self.prefetch_actions_for_artifacts(&roots, stack)
    }

    /// Pre-executes the dirty build action DAG required before running `labels`.
    pub(super) fn prefetch_actions_for_tests(
        &self,
        labels: &[CanonicalLabel],
        stack: &CallStack,
    ) -> Result<()> {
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
            if let Some(map_spec) = analysis.maps.iter().find(|spec| spec.is_test) {
                collect_cmd_inputs(&map_spec.discover_cmd, &mut roots);
                collect_cmd_inputs(&map_spec.run_cmd, &mut roots);
                roots.extend(map_spec.inputs.iter().cloned());
                for spec in map_spec.env.values() {
                    collect_cmd_inputs(spec, &mut roots);
                }
                continue;
            }
            if let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info()) {
                if let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") {
                    collect_cmd_inputs(cmd_spec, &mut roots);
                }
                for spec in extract_env_specs(test_info).values() {
                    collect_cmd_inputs(spec, &mut roots);
                }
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
        let jobs = self.scheduler.jobs();
        if jobs <= 1 || roots.is_empty() {
            return Ok(());
        }
        for _ in 0..MAX_DYNAMIC_WAVES {
            let plan = self.discover_dirty_action_dag(roots, stack)?;
            if plan.in_degree.is_empty() {
                break;
            }
            let has_dynamic_wave = plan.has_dynamic_wave;
            self.execute_action_dag(plan, jobs, stack)?;
            if !has_dynamic_wave {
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
        let mut visited: HashSet<ActionNode> = HashSet::new();
        let mut queue: VecDeque<ActionNode> = VecDeque::new();
        let mut has_dynamic_wave = false;
        let mut analysis_cache: HashMap<ConfiguredLabel, AnalysisResult> = HashMap::new();
        for artifact in roots {
            if let Some(node) = artifact_action_node(artifact)
                && self.is_action_dirty(&node)?
                && visited.insert(node.clone())
            {
                in_degree.entry(node.clone()).or_insert(0);
                queue.push_back(node);
            }
        }
        while let Some(node) = queue.pop_front() {
            let analysis = self.cached_analysis(&node.0, stack, &mut analysis_cache)?;
            let action_opt = self.lookup_planned_action(&analysis, &node.0, node.1, stack)?;
            let Some(action) = action_opt else {
                if let Some(dyn_spec) = find_dynamic_spec(&analysis, node.1) {
                    has_dynamic_wave = true;
                    in_degree.remove(&node);
                    for input_id in &dyn_spec.inputs {
                        if let Some(dep_node) = artifact_action_node(input_id)
                            && self.is_action_dirty(&dep_node)?
                            && visited.insert(dep_node.clone())
                        {
                            in_degree.entry(dep_node.clone()).or_insert(0);
                            queue.push_back(dep_node);
                        }
                    }
                }
                continue;
            };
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
                    in_degree.entry(dep_node.clone()).or_insert(0);
                    queue.push_back(dep_node.clone());
                }
                dependents.entry(dep_node).or_default().push(node.clone());
                *in_degree.entry(node.clone()).or_insert(0) += 1;
            }
        }
        Ok(ActionDagPlan {
            dependents,
            in_degree,
            has_dynamic_wave,
        })
    }

    fn execute_action_dag(
        &self,
        plan: ActionDagPlan,
        jobs: usize,
        stack: &CallStack,
    ) -> Result<()> {
        let ready: VecDeque<ActionNode> = plan
            .in_degree
            .iter()
            .filter_map(|(node, degree)| (*degree == 0).then(|| node.clone()))
            .collect();
        if ready.is_empty() {
            return Ok(());
        }
        let worker_count = jobs.min(plan.in_degree.len()).max(1);
        let state = Mutex::new(DagRuntime {
            ready,
            in_degree: plan.in_degree,
            active: 0,
            first_error: None,
        });
        let condvar = Condvar::new();
        let dependents = &plan.dependents;
        thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let next_node = {
                            let mut guard = state.lock();
                            loop {
                                if guard.first_error.is_some() {
                                    return;
                                }
                                if let Some(node) = guard.ready.pop_front() {
                                    guard.active += 1;
                                    break node;
                                }
                                if guard.active == 0 {
                                    return;
                                }
                                condvar.wait(&mut guard);
                            }
                        };
                        let outcome = self.demand_node(
                            &Key::ActionExec {
                                owner: next_node.0.clone(),
                                action_idx: next_node.1,
                            },
                            stack,
                        );
                        let mut guard = state.lock();
                        guard.active -= 1;
                        match outcome {
                            Ok(_) => {
                                if let Some(downstream) = dependents.get(&next_node) {
                                    for dep in downstream {
                                        if let Some(rem) = guard.in_degree.get_mut(dep) {
                                            *rem = rem.saturating_sub(1);
                                            if *rem == 0 {
                                                guard.ready.push_back(dep.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                if guard.first_error.is_none() {
                                    guard.first_error = Some(err);
                                }
                            }
                        }
                        condvar.notify_all();
                    }
                });
            }
        });
        if let Some(err) = state.into_inner().first_error {
            return Err(err);
        }
        Ok(())
    }

    fn collect_action_dep_nodes(
        &self,
        kind: &ActionKind,
        stack: &CallStack,
        analysis_cache: &mut HashMap<ConfiguredLabel, AnalysisResult>,
        visited_written: &mut HashSet<ActionNode>,
        out: &mut HashSet<ActionNode>,
    ) -> Result<()> {
        let mut inputs = Vec::new();
        collect_kind_inputs(kind, &mut inputs);
        let mut stack_ids = inputs;
        while let Some(id) = stack_ids.pop() {
            let Some(dep_node) = artifact_action_node(&id) else {
                continue;
            };
            out.insert(dep_node.clone());
            if !visited_written.insert(dep_node.clone()) {
                continue;
            }
            let analysis = self.cached_analysis(&dep_node.0, stack, analysis_cache)?;
            let Some(action) =
                self.lookup_planned_action(&analysis, &dep_node.0, dep_node.1, stack)?
            else {
                continue;
            };
            match &action.kind {
                ActionKind::Write {
                    with_inputs: true,
                    content: WriteContent::CmdArgs(spec),
                    ..
                } => collect_cmd_inputs(spec, &mut stack_ids),
                ActionKind::WriteJson { inputs, .. } if !inputs.is_empty() => {
                    stack_ids.extend(inputs.iter().cloned());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn lookup_planned_action(
        &self,
        analysis: &AnalysisResult,
        owner: &ConfiguredLabel,
        action_idx: u32,
        stack: &CallStack,
    ) -> Result<Option<ActionSpec>> {
        if let Some(found) = analysis.actions.iter().find(|item| item.idx == action_idx) {
            return Ok(Some(found.clone()));
        }
        let Some(dyn_spec) = find_dynamic_spec(analysis, action_idx) else {
            return Ok(None);
        };
        let all_inputs_ready = dyn_spec.inputs.iter().all(|input_id| {
            artifact_action_node(input_id)
                .map(|dep| !self.is_action_dirty(&dep).unwrap_or(true))
                .unwrap_or(true)
        });
        if !all_inputs_ready {
            return Ok(None);
        }
        let plan_rec = self.demand_node(
            &Key::DynamicPlan {
                owner: owner.clone(),
                dynamic_idx: dyn_spec.dynamic_idx,
            },
            stack,
        )?;
        let Some(Value::DynamicPlan { actions }) = plan_rec.value.as_ref() else {
            return Ok(None);
        };
        Ok(actions
            .iter()
            .find(|item| {
                item.idx == action_idx
                    || item.outputs.iter().any(|out| {
                        dyn_spec.output_action_indices.get(&out.short_path) == Some(&action_idx)
                    })
            })
            .cloned())
    }

    fn cached_analysis(
        &self,
        label: &ConfiguredLabel,
        stack: &CallStack,
        cache: &mut HashMap<ConfiguredLabel, AnalysisResult>,
    ) -> Result<AnalysisResult> {
        if let Some(existing) = cache.get(label) {
            return Ok(existing.clone());
        }
        let (analysis, _) = self.demand_target_analysis(label, stack)?;
        cache.insert(label.clone(), analysis.clone());
        Ok(analysis)
    }

    fn is_action_dirty(&self, node: &ActionNode) -> Result<bool> {
        let key = Key::ActionExec {
            owner: node.0.clone(),
            action_idx: node.1,
        }
        .encode();
        Ok(!matches!(
            self.store.get_node(&key)?,
            Some(rec) if rec.state == NodeState::Valid && rec.value.is_some()
        ))
    }

    fn collect_transitive_validation_artifacts(
        &self,
        root: &ConfiguredLabel,
        out: &mut Vec<ArtifactId>,
    ) -> Result<()> {
        let root_key = Key::TargetAnalysis {
            label: root.clone(),
        }
        .encode();
        let Some(root_rec) = self.store.get_node(&root_key)? else {
            return Ok(());
        };
        let Some(Value::TargetAnalysis(root_analysis)) = root_rec.value.as_ref() else {
            return Ok(());
        };
        if !root_analysis.has_transitive_validations {
            return Ok(());
        }
        let mut queue = VecDeque::from([root_key]);
        let mut visited = BTreeSet::new();
        while let Some(encoded) = queue.pop_front() {
            if !visited.insert(encoded.clone()) {
                continue;
            }
            let Some(rec) = self.store.get_node(&encoded)? else {
                continue;
            };
            let Some(Value::TargetAnalysis(analysis)) = rec.value.as_ref() else {
                continue;
            };
            if !analysis.has_transitive_validations {
                continue;
            }
            if let Some(val_info) = analysis
                .providers
                .get(&CanonicalProviderId::validation_info())
                && let Some(ProviderValue::List(specs)) = val_info.get("validations")
            {
                for spec in specs {
                    if let ProviderValue::Dict(fields) = spec
                        && let Some(ProviderValue::Artifact(art)) = fields.get("artifact")
                    {
                        out.push(art.clone());
                    }
                }
            }
            for edge in self.store.get_forward_edges(&encoded)? {
                if matches!(Key::decode(&edge.dep_key), Ok(Key::TargetAnalysis { .. })) {
                    queue.push_back(edge.dep_key);
                }
            }
        }
        Ok(())
    }
}

fn artifact_action_node(id: &ArtifactId) -> Option<ActionNode> {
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

fn collect_kind_inputs(kind: &ActionKind, out: &mut Vec<ArtifactId>) {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => {
            collect_cmd_inputs(cmd, out);
            for spec in env.values() {
                collect_cmd_inputs(spec, out);
            }
            if let Some(dir) = cwd {
                out.push(dir.clone());
            }
        }
        ActionKind::Write {
            content: WriteContent::CmdArgs(spec),
            with_inputs: true,
            ..
        } => collect_cmd_inputs(spec, out),
        ActionKind::WriteJson { inputs, .. } => out.extend(inputs.iter().cloned()),
        ActionKind::CopyFile { src, .. } => out.push(src.clone()),
        ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
            out.extend(entries.values().cloned());
        }
        ActionKind::FilteredDir { src_dir, .. } => out.push(src_dir.clone()),
        ActionKind::MergedDir { dirs, .. } => out.extend(dirs.iter().cloned()),
        ActionKind::ExtractArchive { archive, .. } => out.push(archive.clone()),
        ActionKind::Write { .. } | ActionKind::DownloadFile { .. } => {}
    }
}
