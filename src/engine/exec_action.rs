use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::json;

use crate::cache::CacheHitSource;
use crate::cache::CasStore;
use crate::engine::CommandSession;
use crate::engine::action_dag::artifact_action_node;
use crate::engine::action_dag::collect_kind_inputs;
use crate::engine::analysis::normalize::normalize_dynamic_tset_nodes;
use crate::engine::loading::SessionEvalHost;
use crate::engine::materialize::project_tree_subpath;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::exec::ActionCachePolicy;
use crate::exec::ActionContext;
use crate::exec::LocalExecutor;
use crate::exec::compute_action_digest_with_tsets;
use crate::exec::lookup_cached_action;
use crate::exec::staging::ExecSandbox;
use crate::exec::store_cached_action;
use crate::fs_util::FileStamp;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CacheUploadScope;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::DynamicSpec;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::TSetNode;
use crate::model::Value;
use crate::model::WriteContent;
use crate::starlark::conv_cmd_json::collect_cmd_host_paths_with_tsets;
use crate::starlark::conv_cmd_json::collect_cmd_inputs_with_tsets;
use crate::starlark::conv_cmd_json::is_host_env_tracked;
use crate::starlark::eval_dynamic_callback;
use crate::starlark::lookup_bzl_callable;

// Partition intermediate dynamic action indices above static/declared indices so multiple
// dynamic_output callbacks on the same target never collide.
const DYNAMIC_INTERMEDIATE_FLAG: u32 = 1 << 31;
const DYNAMIC_IDX_SHIFT: u32 = 16;
const DYNAMIC_LOCAL_MASK: u32 = (1 << DYNAMIC_IDX_SHIFT) - 1;
const MAX_DYNAMIC_IDX: u32 = (1 << (31 - DYNAMIC_IDX_SHIFT)) - 1;

impl CommandSession<'_> {
    /// Computes `Key::ActionExec` for `(owner, action_idx)`, resolving static or dynamic actions.
    pub(super) fn compute_action_exec(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        bypass_action_cache: bool,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let (analysis, analysis_rec) = self.demand_target_analysis(owner, stack)?;
        let mut edges = vec![make_edge(0, &analysis_rec)];
        let action = self
            .lookup_action_spec(&analysis, owner, action_idx, false, stack, Some(&mut edges))?
            .ok_or_else(|| {
                anyhow!(
                    "action #{action_idx} not found on '{}'",
                    owner.target.canonical()
                )
            })?;
        let (inputs, host_paths) = self.collect_action_inputs(&action.kind, stack, &mut edges)?;
        let host_obs = self.collect_host_observations(host_paths, stack, &mut edges)?;
        let resolve_tset = |id: &str| self.resolve_tset(id);
        let base_digest = compute_action_digest_with_tsets(
            &action,
            &inputs,
            &self.config.exec_platform,
            &resolve_tset,
        )?;
        let digest = fold_host_digest(base_digest, &host_obs)?;
        let policy = ActionCachePolicy::for_kind(&action.kind);
        let digest_obj = policy.uses_local.then(|| Digest {
            sha256: digest.clone(),
            size_bytes: 0,
        });
        if let Some(digest_ref) = digest_obj.as_ref()
            && !bypass_action_cache
            && let Some(hit) =
                self.lookup_cached_action(digest_ref, owner, &action.outputs, policy.uses_remote)?
        {
            return Ok(ComputedNode {
                value: Value::ActionExec(hit),
                edges,
            });
        }
        let executed = self.execute_action_uncached(
            owner,
            &action,
            &inputs,
            digest,
            bypass_action_cache,
            stack,
            &resolve_tset,
        )?;
        if let Some(digest_ref) = digest_obj.as_ref() {
            let upload_remote = policy.uses_remote
                && policy.allow_remote_upload
                && self.should_upload_to_remote(owner, action_idx);
            store_cached_action(&self.cache, digest_ref, owner, &executed, upload_remote)?;
        }
        self.counters
            .actions_executed
            .fetch_add(1, Ordering::Relaxed);
        Ok(ComputedNode {
            value: Value::ActionExec(executed),
            edges,
        })
    }

    /// Computes `Key::DynamicPlan` by materializing declared inputs and executing the `.bzl` callback.
    pub(super) fn compute_dynamic_plan(
        &self,
        owner: &ConfiguredLabel,
        dynamic_idx: u32,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let (analysis, analysis_rec) = self.demand_target_analysis(owner, stack)?;
        let spec = analysis
            .dynamics
            .iter()
            .find(|item| item.dynamic_idx == dynamic_idx)
            .ok_or_else(|| {
                anyhow!(
                    "dynamic_output #{dynamic_idx} not found on '{}'",
                    owner.target.canonical()
                )
            })?
            .clone();
        if dynamic_indices_exhausted(&analysis) {
            bail!(
                "declared action indices exhausted dynamic namespace on '{}'",
                owner.target.canonical()
            );
        }
        let base_idx = encode_dynamic_intermediate_base(dynamic_idx, owner)?;
        let mut edges = vec![make_edge(0, &analysis_rec)];
        let export_rec = self.demand_node(
            &Key::BzlExport {
                repo: spec.repo.clone(),
                path: spec.bzl_path.clone(),
                symbol: spec.callback_id.clone(),
            },
            stack,
        )?;
        edges.push(make_edge(edges.len(), &export_rec));
        let frozen = self.load_bzl_for_module(&spec.repo, &spec.bzl_path)?;
        let callback = lookup_bzl_callable(&frozen, &spec.callback_id).ok_or_else(|| {
            anyhow!(
                "dynamic_output callback '{}' not found in '{}'",
                spec.callback_id,
                spec.bzl_path
            )
        })?;
        let input_handles = self.materialize_dynamic_inputs(owner, &spec, stack, &mut edges)?;
        let outputs: Vec<ArtifactId> = spec
            .outputs
            .iter()
            .map(|declared| {
                let idx = spec
                    .output_action_indices
                    .get(&declared.short_path)
                    .ok_or_else(|| {
                        anyhow!(
                            "dynamic_output #{} missing output index for '{}' on '{}'",
                            dynamic_idx,
                            declared.short_path,
                            owner.target.canonical()
                        )
                    })?;
                Ok(ArtifactId::Declared {
                    owner: owner.clone(),
                    action_idx: *idx,
                    short_path: declared.short_path.clone(),
                    is_dir: declared.is_dir,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rule_id = RuleId {
            repo: spec.repo.clone(),
            bzl_path: spec.bzl_path.clone(),
            name: spec.callback_id.clone(),
        };
        let host = SessionEvalHost::new(self);
        let eval_out = eval_dynamic_callback(
            owner,
            rule_id,
            frozen,
            callback,
            &input_handles,
            &outputs,
            &spec.captured_args,
            base_idx,
            &host,
        )?;
        let mut actions = eval_out.actions;
        let mut tset_nodes = eval_out.tset_nodes;
        remap_dynamic_action_indices(
            &mut actions,
            &spec.output_action_indices,
            dynamic_idx,
            base_idx,
            owner,
        )?;
        normalize_dynamic_tset_nodes(&mut actions, &mut tset_nodes, owner);
        let alias_reads = host.take_alias_reads();
        self.record_eval_observations(
            tset_nodes,
            &alias_reads,
            eval_out.host_files,
            eval_out.config_reads,
            || stack.clone(),
            &mut edges,
        )?;
        Ok(ComputedNode {
            value: Value::DynamicPlan { actions },
            edges,
        })
    }

    /// Computes `Key::ArtifactProjection` for a single declared output or directory subpath.
    pub(super) fn compute_artifact_projection(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        output_short_path: &str,
        sub_path: &str,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let exec_key = Key::ActionExec {
            owner: owner.clone(),
            action_idx,
        };
        let exec_rec = self.demand_node(&exec_key, stack)?;
        let Some(Value::ActionExec(action_result)) = exec_rec.value.as_deref() else {
            bail!(
                "missing ActionExec result for '{}'",
                exec_key.display_short()
            );
        };
        let Some(output_val) = action_result.outputs.get(output_short_path) else {
            bail!(
                "action #{action_idx} on '{}' produced no output '{output_short_path}'",
                owner.target.canonical()
            );
        };
        let projected = if sub_path.is_empty() {
            output_val.clone()
        } else {
            project_tree_subpath(output_val, sub_path)?
        };
        Ok(ComputedNode {
            value: Value::ArtifactProjection(projected),
            edges: vec![make_edge(0, &exec_rec)],
        })
    }

    /// Looks up a static or dynamic `ActionSpec` by `(owner, action_idx)` without cloning static specs.
    pub(super) fn lookup_action_spec<'a>(
        &self,
        analysis: &'a AnalysisResult,
        owner: &ConfiguredLabel,
        action_idx: u32,
        require_ready_inputs: bool,
        stack: &CallStack,
        edges: Option<&mut Vec<Edge>>,
    ) -> Result<Option<Cow<'a, ActionSpec>>> {
        if let Ok(pos) = analysis
            .actions
            .binary_search_by_key(&action_idx, |item| item.idx)
        {
            return Ok(Some(Cow::Borrowed(&analysis.actions[pos])));
        }
        Ok(self
            .find_dynamic_action(
                analysis,
                owner,
                action_idx,
                require_ready_inputs,
                stack,
                edges,
            )?
            .map(Cow::Owned))
    }

    /// Looks up a dynamic action by declared output or encoded intermediate `action_idx`.
    pub(super) fn find_dynamic_action(
        &self,
        analysis: &AnalysisResult,
        owner: &ConfiguredLabel,
        action_idx: u32,
        require_ready_inputs: bool,
        stack: &CallStack,
        edges: Option<&mut Vec<Edge>>,
    ) -> Result<Option<ActionSpec>> {
        let Some(dyn_spec) = find_dynamic_spec_for_action(analysis, action_idx) else {
            return Ok(None);
        };
        if require_ready_inputs && !self.dynamic_inputs_ready(dyn_spec)? {
            return Ok(None);
        }
        let plan_rec = self.demand_node(
            &Key::DynamicPlan {
                owner: owner.clone(),
                dynamic_idx: dyn_spec.dynamic_idx,
            },
            stack,
        )?;
        if let Some(edge_list) = edges {
            edge_list.push(make_edge(edge_list.len(), &plan_rec));
        }
        let Some(Value::DynamicPlan { actions }) = plan_rec.value.as_deref() else {
            if require_ready_inputs {
                return Ok(None);
            }
            bail!(
                "missing DynamicPlan #{} on '{}'",
                dyn_spec.dynamic_idx,
                owner.target.canonical()
            );
        };
        Ok(actions
            .iter()
            .find(|item| dynamic_action_matches(item, dyn_spec, action_idx))
            .cloned())
    }

    /// Resolves an `ArtifactId` metadata value without probing remote blob presence.
    pub(super) fn resolve_artifact_value_deferred(
        &self,
        id: &ArtifactId,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<ArtifactValue> {
        if let Some((owner, action_idx, short_path, combined_sub_path)) =
            id.base_declared_with_subpath()
        {
            let proj_rec = self.demand_node(
                &Key::ArtifactProjection {
                    owner: owner.clone(),
                    action_idx,
                    output_short_path: short_path.to_string(),
                    sub_path: combined_sub_path.clone(),
                },
                stack,
            )?;
            edges.push(make_edge(edges.len(), &proj_rec));
            let Some(Value::ArtifactProjection(value)) = proj_rec.value.as_deref() else {
                if combined_sub_path.is_empty() {
                    bail!("missing ArtifactProjection for '{short_path}'");
                }
                bail!("missing projected artifact '{short_path}/{combined_sub_path}'");
            };
            return Ok(value.clone());
        }
        match id {
            ArtifactId::Source { repo, path, .. } => {
                let rec = self.demand_node(
                    &Key::SourceFile {
                        repo: repo.clone(),
                        path: path.clone(),
                    },
                    stack,
                )?;
                edges.push(make_edge(edges.len(), &rec));
                let Some(Value::SourceFile(FileObservation::File { sha256, executable })) =
                    rec.value.as_deref()
                else {
                    bail!("missing source file '{repo}//{path}'");
                };
                if self.rechecked_ignore_repos.contains(repo) {
                    self.ensure_source_not_gitignored(repo, path)?;
                }
                let full_path = self.repo_root_of(repo)?.join(path);
                let digest = self.ensure_source_blob(&full_path, sha256)?;
                if digest.sha256 != *sha256 {
                    bail!(
                        "source file '{repo}//{path}' changed during build (expected {sha256}, got {})",
                        digest.sha256
                    );
                }
                Ok(ArtifactValue::File {
                    digest,
                    executable: *executable,
                })
            }
            ArtifactId::Projected { base, sub_path } => {
                let base_val = self.resolve_artifact_value_deferred(base, stack, edges)?;
                project_tree_subpath(&base_val, sub_path)
            }
            ArtifactId::Declared { .. } => unreachable!("handled by base_declared_with_subpath"),
        }
    }

    /// Deduplicates `needed`, resolves artifacts in parallel, and expands transitive `with_inputs`.
    pub(super) fn resolve_inputs_deferred(
        &self,
        needed: Vec<ArtifactId>,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<BTreeMap<ArtifactId, ArtifactValue>> {
        let unique_needed: Vec<ArtifactId> = BTreeSet::from_iter(needed).into_iter().collect();
        let mut visited_written = BTreeSet::new();
        let mut initial_wave = Vec::new();
        for id in &unique_needed {
            if let Some(node) = artifact_action_node(id)
                && visited_written.insert(node.clone())
            {
                initial_wave.push(node);
            }
        }
        let mut resolved = BTreeMap::new();
        self.resolve_artifact_batch_deferred(unique_needed, stack, edges, &mut resolved)?;
        self.collect_transitive_written_inputs_deferred(
            initial_wave,
            stack,
            &mut visited_written,
            edges,
            &mut resolved,
        )?;
        Ok(resolved)
    }

    fn resolve_artifact_batch_deferred(
        &self,
        batch: Vec<ArtifactId>,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
        resolved: &mut BTreeMap<ArtifactId, ArtifactValue>,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let parallel_results = self.scheduler.map_parallel(batch, |id| {
            let mut local_edges = Vec::new();
            let val = self.resolve_artifact_value_deferred(&id, stack, &mut local_edges)?;
            Ok((id, val, local_edges))
        });
        for item in parallel_results {
            let (id, val, local_edges) = item?;
            append_reindexed_edges(edges, local_edges);
            resolved.insert(id, val);
        }
        Ok(())
    }

    /// Resolves transitive inputs referenced by `write(with_inputs=True)` or `write_json(with_inputs=True)`
    /// in parallel BFS waves without probing remote blob presence.
    fn collect_transitive_written_inputs_deferred(
        &self,
        mut wave: Vec<(ConfiguredLabel, u32)>,
        stack: &CallStack,
        visited: &mut BTreeSet<(ConfiguredLabel, u32)>,
        edges: &mut Vec<Edge>,
        resolved: &mut BTreeMap<ArtifactId, ArtifactValue>,
    ) -> Result<()> {
        while !wave.is_empty() {
            let discovered = self.scheduler.map_parallel(wave, |(owner, action_idx)| {
                let mut local_edges = Vec::new();
                let (analysis, analysis_rec) = self.demand_target_analysis(&owner, stack)?;
                local_edges.push(make_edge(0, &analysis_rec));
                let Some(action) = self.lookup_action_spec(
                    &analysis,
                    &owner,
                    action_idx,
                    false,
                    stack,
                    Some(&mut local_edges),
                )?
                else {
                    return Ok((Vec::new(), local_edges));
                };
                let mut extra_inputs = Vec::new();
                let resolve_tset = |id: &str| self.resolve_tset(id);
                if !collect_with_inputs_artifacts(&action.kind, &resolve_tset, &mut extra_inputs) {
                    return Ok((Vec::new(), local_edges));
                }
                Ok((extra_inputs, local_edges))
            });
            let mut unresolved = Vec::new();
            let mut seen_unresolved = BTreeSet::new();
            let mut next_wave = Vec::new();
            for item in discovered {
                let (extra_inputs, local_edges) = item?;
                append_reindexed_edges(edges, local_edges);
                for dep_id in extra_inputs {
                    if let Some(node) = artifact_action_node(&dep_id)
                        && visited.insert(node.clone())
                    {
                        next_wave.push(node);
                    }
                    if !resolved.contains_key(&dep_id) && seen_unresolved.insert(dep_id.clone()) {
                        unresolved.push(dep_id);
                    }
                }
            }
            self.resolve_artifact_batch_deferred(unresolved, stack, edges, resolved)?;
            wave = next_wave;
        }
        Ok(())
    }

    /// Demands deduplicated `Key::HostFile` observations and records their edges.
    pub(super) fn collect_host_observations(
        &self,
        host_paths: Vec<String>,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<BTreeMap<String, FileObservation>> {
        let mut host_obs = BTreeMap::new();
        for host_path in BTreeSet::from_iter(host_paths) {
            let rec = self.demand_node(
                &Key::HostFile {
                    path: host_path.clone(),
                },
                stack,
            )?;
            if let Some(Value::HostFile(obs)) = rec.value.as_deref() {
                host_obs.insert(host_path, obs.clone());
            }
            edges.push(make_edge(edges.len(), &rec));
        }
        Ok(host_obs)
    }

    /// Persists emitted `TSetNode`s and records alias, host-file, and config dependency edges.
    pub(super) fn record_eval_observations(
        &self,
        tset_nodes: Vec<(String, Arc<TSetNode>)>,
        alias_reads: &BTreeSet<(RepoId, String)>,
        host_files: Vec<String>,
        config_reads: Vec<(Option<RepoId>, String, String)>,
        build_stack: impl FnOnce() -> CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<()> {
        for (node_id, node) in tset_nodes {
            self.store
                .put_tset_node(node_id, Arc::unwrap_or_clone(node))?;
        }
        if alias_reads.is_empty() && host_files.is_empty() && config_reads.is_empty() {
            return Ok(());
        }
        let step_stack = build_stack();
        if !alias_reads.is_empty() {
            self.record_alias_edges(alias_reads, &step_stack, edges)?;
        }
        for host_path in host_files {
            let rec = self.demand_node(&Key::HostFile { path: host_path }, &step_stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
        self.record_config_edges(&config_reads, &step_stack, edges)?;
        Ok(())
    }

    fn should_upload_to_remote(&self, owner: &ConfiguredLabel, action_idx: u32) -> bool {
        match self.upload_scope {
            CacheUploadScope::All => true,
            CacheUploadScope::Frontier => {
                !self.repo_graph.is_immutable(&owner.target.repo)
                    || self.frontier_actions.contains(&(owner.clone(), action_idx))
            }
        }
    }

    fn lookup_cached_action(
        &self,
        digest_obj: &Digest,
        owner: &ConfiguredLabel,
        outputs: &[DeclaredOutput],
        use_remote: bool,
    ) -> Result<Option<ActionResultValue>> {
        self.counters
            .action_cache_lookups
            .fetch_add(1, Ordering::Relaxed);
        let Some((hit, source)) =
            lookup_cached_action(&self.cache, digest_obj, owner, outputs, use_remote)?
        else {
            return Ok(None);
        };
        self.counters
            .action_cache_hits
            .fetch_add(1, Ordering::Relaxed);
        match source {
            CacheHitSource::Local => {
                self.counters
                    .action_cache_local_hits
                    .fetch_add(1, Ordering::Relaxed);
            }
            CacheHitSource::Remote => {
                self.counters
                    .action_cache_remote_hits
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(Some(hit))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_action_uncached(
        &self,
        owner: &ConfiguredLabel,
        action: &ActionSpec,
        inputs: &BTreeMap<ArtifactId, ArtifactValue>,
        digest: String,
        bypass_action_cache: bool,
        stack: &CallStack,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<ActionResultValue> {
        if action.kind.needs_input_bytes()
            || (bypass_action_cache && action.kind.forwards_input_blobs())
        {
            let mark_frontier = !self.repo_graph.is_immutable(&owner.target.repo);
            self.ensure_inputs_local_or_recover(inputs, mark_frontier, stack)?;
        }
        let sandbox = if action.kind.needs_sandbox() {
            Some(ExecSandbox::new_in(&self.runtime.exec_tmp_root)?)
        } else {
            None
        };
        let exec_root = sandbox
            .as_ref()
            .map_or(self.runtime.exec_tmp_root.as_path(), ExecSandbox::root);
        let tmp_dir = sandbox
            .as_ref()
            .map_or(self.runtime.exec_tmp_root.as_path(), ExecSandbox::tmp_dir);
        LocalExecutor.execute_uncached_with_tsets(
            &ActionContext {
                owner,
                action,
                inputs,
                exec_root,
                tmp_dir,
                cache: &self.cache,
                platform: &self.config.exec_platform,
                offline: self.offline,
                sandbox_mode: self.sandbox_mode,
                workspace_roots: &self.workspace_roots,
            },
            digest,
            resolve_tset,
        )
    }

    fn materialize_dynamic_inputs(
        &self,
        owner: &ConfiguredLabel,
        spec: &DynamicSpec,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<Vec<(ArtifactId, String)>> {
        let resolved = self.resolve_inputs_deferred(spec.inputs.clone(), stack, edges)?;
        let mut seen = BTreeSet::new();
        let mut unique_inputs = Vec::with_capacity(spec.inputs.len());
        for id in &spec.inputs {
            if !seen.insert(id) {
                continue;
            }
            let ArtifactValue::File { digest, .. } =
                resolved.get(id).expect("resolved dynamic_output input")
            else {
                bail!(
                    "dynamic_output input '{}' must be a file artifact",
                    id.canonical_rel_path()
                );
            };
            unique_inputs.push((id, digest));
        }
        let mark_frontier = !self.repo_graph.is_immutable(&owner.target.repo);
        self.ensure_inputs_local_or_recover(&resolved, mark_frontier, stack)?;
        let mut input_handles = Vec::with_capacity(unique_inputs.len());
        for (id, digest) in unique_inputs {
            let bytes = self.cache.get_bytes(digest)?.ok_or_else(|| {
                anyhow!(
                    "missing CAS blob '{}' for dynamic_output input",
                    digest.sha256
                )
            })?;
            let content = String::from_utf8(bytes).map_err(|err| {
                anyhow!(
                    "dynamic_output input '{}' is not valid UTF-8: {err}",
                    id.canonical_rel_path()
                )
            })?;
            input_handles.push((id.clone(), content));
        }
        Ok(input_handles)
    }

    fn collect_action_inputs(
        &self,
        kind: &ActionKind,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<(BTreeMap<ArtifactId, ArtifactValue>, Vec<String>)> {
        let mut needed = Vec::new();
        let mut host_paths = Vec::new();
        let resolve_tset = |id: &str| self.resolve_tset(id);
        if let ActionKind::Run { cmd, env, cwd, .. } = kind {
            collect_cmd_env_inputs(cmd, env, &resolve_tset, &mut needed, &mut host_paths);
            if let Some(dir) = cwd {
                needed.push(dir.clone());
            }
        } else {
            collect_kind_inputs(kind, &resolve_tset, &mut needed);
        }
        let resolved = self.resolve_inputs_deferred(needed, stack, edges)?;
        Ok((resolved, host_paths))
    }

    fn dynamic_inputs_ready(&self, dyn_spec: &DynamicSpec) -> Result<bool> {
        for input_id in &dyn_spec.inputs {
            if let Some(dep) = artifact_action_node(input_id)
                && self.is_action_dirty(&dep)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn ensure_source_blob(&self, full_path: &Path, expected_sha256: &str) -> Result<Digest> {
        let src_meta = fs::metadata(full_path).ok();
        let current_stamp = src_meta.as_ref().map(FileStamp::from_meta);
        if let Some(cached) = self.verified_source_blobs.get(full_path)
            && cached.0 == expected_sha256
            && cached.1 == current_stamp
        {
            return Ok(cached.2.clone());
        }
        if let Some((_, meta)) = self
            .cache
            .local()
            .verified_blob_with_meta(expected_sha256)?
            && let Some(src_meta) = src_meta.as_ref()
            && src_meta.is_file()
            && src_meta.len() == meta.len()
        {
            let (actual_sha256, actual_size) = sha256_file(full_path)
                .with_context(|| format!("hash {} for known-digest check", full_path.display()))?;
            self.counters.files_hashed.fetch_add(1, Ordering::Relaxed);
            let digest = Digest {
                sha256: actual_sha256,
                size_bytes: actual_size,
            };
            if digest.sha256 == expected_sha256 && digest.size_bytes == meta.len() {
                self.verified_source_blobs.insert(
                    full_path.to_path_buf(),
                    (expected_sha256.to_string(), current_stamp, digest.clone()),
                );
            }
            return Ok(digest);
        }
        let digest = self.cache.put_file(full_path)?;
        if current_stamp.is_some() && digest.sha256 == expected_sha256 {
            self.verified_source_blobs.insert(
                full_path.to_path_buf(),
                (expected_sha256.to_string(), current_stamp, digest.clone()),
            );
        }
        Ok(digest)
    }
}

fn append_reindexed_edges(edges: &mut Vec<Edge>, local_edges: Vec<Edge>) {
    for mut edge in local_edges {
        edge.ordinal = edges.len();
        edges.push(edge);
    }
}

/// Collects artifact inputs and tracked host paths from a command and its environment map.
pub(super) fn collect_cmd_env_inputs(
    cmd: &CmdArgsSpec,
    env: &BTreeMap<String, CmdArgsSpec>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    needed: &mut Vec<ArtifactId>,
    host_paths: &mut Vec<String>,
) {
    collect_cmd_inputs_with_tsets(cmd, resolve_tset, needed);
    collect_cmd_host_paths_with_tsets(cmd, resolve_tset, host_paths);
    for (env_key, spec) in env {
        collect_cmd_inputs_with_tsets(spec, resolve_tset, needed);
        if is_host_env_tracked(env_key) {
            collect_cmd_host_paths_with_tsets(spec, resolve_tset, host_paths);
        }
    }
}

/// Folds observed host-file metadata into `base_digest` when any host paths were tracked.
pub(super) fn fold_host_digest(
    base_digest: String,
    host_obs: &BTreeMap<String, FileObservation>,
) -> Result<String> {
    if host_obs.is_empty() {
        return Ok(base_digest);
    }
    Ok(sha256_bytes(&serde_json::to_vec(&json!({
        "base": base_digest,
        "host": host_obs,
    }))?))
}

/// Finds the `DynamicSpec` owning either a declared output index or an encoded intermediate index.
pub(super) fn find_dynamic_spec_for_action(
    analysis: &AnalysisResult,
    action_idx: u32,
) -> Option<&DynamicSpec> {
    if let Some(spec) = analysis.dynamics.iter().find(|spec| {
        spec.output_action_indices
            .values()
            .any(|idx| *idx == action_idx)
    }) {
        return Some(spec);
    }
    let owner_dynamic_idx = decode_dynamic_intermediate_owner(action_idx)?;
    analysis
        .dynamics
        .iter()
        .find(|spec| spec.dynamic_idx == owner_dynamic_idx)
}

/// Appends transitive inputs referenced by `write(with_inputs=True)` or `write_json(inputs=...)`.
pub(super) fn collect_with_inputs_artifacts(
    kind: &ActionKind,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    out: &mut Vec<ArtifactId>,
) -> bool {
    match kind {
        ActionKind::Write {
            with_inputs: true,
            content: WriteContent::CmdArgs(spec),
            ..
        } => {
            collect_cmd_inputs_with_tsets(spec, resolve_tset, out);
            true
        }
        ActionKind::WriteJson { inputs, .. } if !inputs.is_empty() => {
            out.extend(inputs.iter().cloned());
            true
        }
        _ => false,
    }
}

fn encode_dynamic_intermediate_base(dynamic_idx: u32, owner: &ConfiguredLabel) -> Result<u32> {
    if dynamic_idx > MAX_DYNAMIC_IDX {
        bail!(
            "target '{}' exceeded maximum dynamic_output count ({MAX_DYNAMIC_IDX})",
            owner.target.canonical()
        );
    }
    Ok(DYNAMIC_INTERMEDIATE_FLAG | (dynamic_idx << DYNAMIC_IDX_SHIFT))
}

fn decode_dynamic_intermediate_owner(action_idx: u32) -> Option<u32> {
    (action_idx & DYNAMIC_INTERMEDIATE_FLAG != 0)
        .then_some((action_idx & !DYNAMIC_INTERMEDIATE_FLAG) >> DYNAMIC_IDX_SHIFT)
}

fn dynamic_indices_exhausted(analysis: &AnalysisResult) -> bool {
    analysis
        .actions
        .iter()
        .map(|action| action.idx)
        .chain(
            analysis
                .dynamics
                .iter()
                .flat_map(|spec| spec.output_action_indices.values().copied()),
        )
        .any(|idx| idx >= DYNAMIC_INTERMEDIATE_FLAG)
}

fn dynamic_action_matches(item: &ActionSpec, dyn_spec: &DynamicSpec, action_idx: u32) -> bool {
    item.idx == action_idx
        || item
            .outputs
            .iter()
            .any(|out| dyn_spec.output_action_indices.get(&out.short_path) == Some(&action_idx))
}

fn remap_dynamic_action_indices(
    actions: &mut [ActionSpec],
    expected_indices: &BTreeMap<String, u32>,
    dynamic_idx: u32,
    base_idx: u32,
    owner: &ConfiguredLabel,
) -> Result<()> {
    for action in actions {
        let Some(first_out) = action.outputs.first() else {
            continue;
        };
        if !action
            .outputs
            .iter()
            .any(|out| expected_indices.contains_key(&out.short_path))
        {
            if decode_dynamic_intermediate_owner(action.idx) == Some(dynamic_idx) {
                continue;
            }
            if action.idx >= base_idx {
                bail!(
                    "dynamic_output #{dynamic_idx} exceeded maximum action count ({DYNAMIC_LOCAL_MASK}) on '{}'",
                    owner.target.canonical()
                );
            }
        }
        let expected_idx = expected_indices.get(&first_out.short_path).copied();
        for out in &action.outputs {
            if !expected_indices.contains_key(&out.short_path) {
                bail!(
                    "dynamic_output callback bound undeclared output '{}' on '{}'",
                    out.short_path,
                    owner.target.canonical()
                );
            }
        }
        action.idx = expected_idx.expect("validated declared output above");
    }
    Ok(())
}
