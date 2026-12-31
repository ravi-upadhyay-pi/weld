use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::json;

use crate::cache::CacheHitSource;
use crate::cache::CasStore;
use crate::engine::CommandSession;
use crate::engine::action_dag::artifact_action_node;
use crate::engine::analysis::normalize::normalize_dynamic_tset_nodes;
use crate::engine::loading::SessionEvalHost;
use crate::engine::materialize::project_tree_subpath;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::exec::ActionContext;
use crate::exec::LocalExecutor;
use crate::exec::compute_action_digest_with_tsets;
use crate::exec::staging::ExecSandbox;
use crate::fs_util::sha256_bytes;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::ConfiguredLabel;
use crate::model::Digest;
use crate::model::DynamicSpec;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::RuleId;
use crate::model::TSetNode;
use crate::model::Value;
use crate::model::WriteContent;
use crate::model::canonical_output_prefix;
use crate::starlark::conv_cmd_json::collect_cmd_host_paths_with_tsets;
use crate::starlark::conv_cmd_json::collect_cmd_inputs_with_tsets;
use crate::starlark::conv_cmd_json::is_host_env_tracked;
use crate::starlark::eval_dynamic_callback;
use crate::starlark::lookup_bzl_callable;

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
        let action = if let Ok(pos) = analysis
            .actions
            .binary_search_by_key(&action_idx, |item| item.idx)
        {
            analysis.actions[pos].clone()
        } else {
            self.find_dynamic_action(&analysis, owner, action_idx, false, stack, Some(&mut edges))?
                .ok_or_else(|| {
                    anyhow!(
                        "action #{action_idx} not found on '{}'",
                        owner.target.canonical()
                    )
                })?
        };
        let (inputs, host_paths) = self.collect_action_inputs(&action.kind, stack, &mut edges)?;
        let mut host_obs = BTreeMap::new();
        for host_path in host_paths {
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
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let base_digest = compute_action_digest_with_tsets(
            &action,
            &inputs,
            &self.config.exec_platform,
            &resolve_tset,
        )?;
        let digest = if host_obs.is_empty() {
            base_digest
        } else {
            sha256_bytes(&serde_json::to_vec(&json!({
                "base": base_digest,
                "host": host_obs,
            }))?)
        };
        let (local_only, allow_cache_upload) = match &action.kind {
            ActionKind::Run {
                local_only,
                allow_cache_upload,
                ..
            } => (*local_only, *allow_cache_upload),
            _ => (false, true),
        };
        let uses_cache = action.kind.uses_action_cache() && !local_only;
        let owner_prefix = canonical_output_prefix(owner);
        let expected_short_paths: Vec<String> = action
            .outputs
            .iter()
            .map(|out| out.short_path.clone())
            .collect();
        let digest_obj = Digest {
            sha256: digest.clone(),
            size_bytes: 0,
        };
        let cached = if uses_cache && !bypass_action_cache {
            self.counters
                .action_cache_lookups
                .fetch_add(1, Ordering::Relaxed);
            self.cache.get_action_result_canonical(
                &digest_obj,
                &owner_prefix,
                &expected_short_paths,
            )?
        } else {
            None
        };
        let action_result = if let Some((hit, source)) = cached {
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
            hit
        } else {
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
            let executed = LocalExecutor.execute_uncached_with_tsets(
                &ActionContext {
                    owner,
                    action: &action,
                    inputs: &inputs,
                    exec_root,
                    tmp_dir,
                    cache: &self.cache,
                    platform: &self.config.exec_platform,
                    offline: self.offline,
                },
                digest,
                &resolve_tset,
            )?;
            if uses_cache && allow_cache_upload {
                self.cache
                    .put_action_result_canonical(&digest_obj, &owner_prefix, &executed)?;
            }
            self.counters
                .actions_executed
                .fetch_add(1, Ordering::Relaxed);
            executed
        };
        Ok(ComputedNode {
            value: Value::ActionExec(action_result),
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
        let mut input_handles = Vec::with_capacity(spec.inputs.len());
        let mut visited = BTreeSet::new();
        for id in &spec.inputs {
            let val = self.resolve_artifact_value(id, stack, &mut edges)?;
            self.collect_transitive_written_inputs(
                id,
                stack,
                &mut visited,
                &mut edges,
                &mut BTreeMap::new(),
            )?;
            let ArtifactValue::File { digest, .. } = val else {
                bail!(
                    "dynamic_output input '{}' must be a file artifact",
                    id.canonical_rel_path()
                );
            };
            let bytes = self.cache.get_bytes(&digest)?.ok_or_else(|| {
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
        let outputs: Vec<ArtifactId> = spec
            .outputs
            .iter()
            .filter_map(|declared| {
                let idx = *spec.output_action_indices.get(&declared.short_path)?;
                Some(ArtifactId::Declared {
                    owner: owner.clone(),
                    action_idx: idx,
                    short_path: declared.short_path.clone(),
                    is_dir: declared.is_dir,
                })
            })
            .collect();
        let next_idx = dynamic_next_action_idx(&analysis);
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
            next_idx,
            &host,
        )?;
        let alias_reads = host.take_alias_reads();
        self.record_alias_edges(&alias_reads, stack, &mut edges)?;
        let mut actions = eval_out.actions;
        let mut tset_nodes = eval_out.tset_nodes;
        remap_dynamic_action_indices(&mut actions, &spec.output_action_indices, next_idx, owner)?;
        normalize_dynamic_tset_nodes(&mut actions, &mut tset_nodes, owner);
        for (node_id, node) in tset_nodes {
            self.store
                .put_tset_node(node_id, Arc::unwrap_or_clone(node))?;
        }
        for host_path in eval_out.host_files {
            let rec = self.demand_node(&Key::HostFile { path: host_path }, stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
        for (repo, section, key) in eval_out.config_reads {
            let rec = self.demand_node(&Key::ConfigValue { repo, section, key }, stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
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

    /// Resolves an `ArtifactId` to its `ArtifactValue`, recording graph edges as needed.
    pub(super) fn resolve_artifact_value(
        &self,
        id: &ArtifactId,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<ArtifactValue> {
        self.resolve_artifact_value_inner(id, stack, edges, true)
    }

    /// Resolves an `ArtifactId` without per-artifact remote blob existence probes (for batched checks).
    pub(super) fn resolve_artifact_value_deferred(
        &self,
        id: &ArtifactId,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<ArtifactValue> {
        self.resolve_artifact_value_inner(id, stack, edges, false)
    }

    fn resolve_artifact_value_inner(
        &self,
        id: &ArtifactId,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
        check_presence: bool,
    ) -> Result<ArtifactValue> {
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
            ArtifactId::Declared {
                owner,
                action_idx,
                short_path,
                ..
            } => {
                let proj_rec = self.demand_node(
                    &Key::ArtifactProjection {
                        owner: owner.clone(),
                        action_idx: *action_idx,
                        output_short_path: short_path.clone(),
                        sub_path: String::new(),
                    },
                    stack,
                )?;
                edges.push(make_edge(edges.len(), &proj_rec));
                let Some(Value::ArtifactProjection(value)) = proj_rec.value.as_deref() else {
                    bail!("missing ArtifactProjection for '{short_path}'");
                };
                if check_presence {
                    self.ensure_artifact_present_or_recover(
                        owner,
                        *action_idx,
                        short_path,
                        "",
                        value,
                        stack,
                    )?;
                }
                Ok(value.clone())
            }
            ArtifactId::Projected { base, sub_path } => match base.as_ref() {
                ArtifactId::Declared {
                    owner,
                    action_idx,
                    short_path,
                    ..
                } => {
                    let proj_rec = self.demand_node(
                        &Key::ArtifactProjection {
                            owner: owner.clone(),
                            action_idx: *action_idx,
                            output_short_path: short_path.clone(),
                            sub_path: sub_path.clone(),
                        },
                        stack,
                    )?;
                    edges.push(make_edge(edges.len(), &proj_rec));
                    let Some(Value::ArtifactProjection(value)) = proj_rec.value.as_deref() else {
                        bail!("missing projected artifact '{short_path}/{sub_path}'");
                    };
                    if check_presence {
                        self.ensure_artifact_present_or_recover(
                            owner,
                            *action_idx,
                            short_path,
                            sub_path,
                            value,
                            stack,
                        )?;
                    }
                    Ok(value.clone())
                }
                _ => {
                    let base_val =
                        self.resolve_artifact_value_inner(base, stack, edges, check_presence)?;
                    project_tree_subpath(&base_val, sub_path)
                }
            },
        }
    }

    /// Recursively collects transitive inputs referenced by `write(with_inputs=True)` or `write_json(with_inputs=True)`.
    pub(super) fn collect_transitive_written_inputs(
        &self,
        id: &ArtifactId,
        stack: &CallStack,
        visited: &mut BTreeSet<ArtifactId>,
        edges: &mut Vec<Edge>,
        resolved: &mut BTreeMap<ArtifactId, ArtifactValue>,
    ) -> Result<()> {
        let declared = match id {
            ArtifactId::Declared { .. } => id,
            ArtifactId::Projected { base, .. } => base.as_ref(),
            ArtifactId::Source { .. } => return Ok(()),
        };
        let ArtifactId::Declared {
            owner, action_idx, ..
        } = declared
        else {
            return Ok(());
        };
        if !visited.insert(declared.clone()) {
            return Ok(());
        }
        let (analysis, analysis_rec) = self.demand_target_analysis(owner, stack)?;
        let action = match analysis
            .actions
            .binary_search_by_key(action_idx, |item| item.idx)
        {
            Ok(pos) => analysis.actions[pos].clone(),
            Err(_) => {
                let Some(found) = self.find_dynamic_action(
                    &analysis,
                    owner,
                    *action_idx,
                    false,
                    stack,
                    Some(edges),
                )?
                else {
                    return Ok(());
                };
                found
            }
        };
        let mut extra_inputs = Vec::new();
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        if !collect_with_inputs_artifacts(&action.kind, &resolve_tset, &mut extra_inputs) {
            return Ok(());
        }
        edges.push(make_edge(edges.len(), &analysis_rec));
        for dep_id in extra_inputs {
            if !resolved.contains_key(&dep_id) {
                let val = self.resolve_artifact_value(&dep_id, stack, edges)?;
                resolved.insert(dep_id.clone(), val);
            }
            self.collect_transitive_written_inputs(&dep_id, stack, visited, edges, resolved)?;
        }
        Ok(())
    }

    fn collect_action_inputs(
        &self,
        kind: &ActionKind,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<(BTreeMap<ArtifactId, ArtifactValue>, Vec<String>)> {
        let mut needed = Vec::new();
        let mut host_paths = Vec::new();
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        match kind {
            ActionKind::Run { cmd, env, cwd, .. } => {
                collect_cmd_inputs_with_tsets(cmd, &resolve_tset, &mut needed);
                collect_cmd_host_paths_with_tsets(cmd, &resolve_tset, &mut host_paths);
                for (env_key, spec) in env {
                    collect_cmd_inputs_with_tsets(spec, &resolve_tset, &mut needed);
                    if is_host_env_tracked(env_key) {
                        collect_cmd_host_paths_with_tsets(spec, &resolve_tset, &mut host_paths);
                    }
                }
                if let Some(dir) = cwd {
                    needed.push(dir.clone());
                }
            }
            ActionKind::CopyFile { src, .. } => needed.push(src.clone()),
            ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
                needed.extend(entries.values().cloned());
            }
            ActionKind::FilteredDir { src_dir, .. } => needed.push(src_dir.clone()),
            ActionKind::MergedDir { dirs, .. } => needed.extend(dirs.iter().cloned()),
            ActionKind::ExtractArchive { archive, .. } => needed.push(archive.clone()),
            ActionKind::Write { .. }
            | ActionKind::WriteJson { .. }
            | ActionKind::DownloadFile { .. } => {}
        }
        let mut unique_needed = Vec::new();
        let mut seen = BTreeSet::new();
        for id in needed {
            if seen.insert(id.clone()) {
                unique_needed.push(id);
            }
        }
        let parallel_results = self.scheduler.map_parallel(unique_needed, |id| {
            let mut local_edges = Vec::new();
            let val = self.resolve_artifact_value_deferred(&id, stack, &mut local_edges)?;
            Ok((id, val, local_edges))
        });
        let mut resolved = BTreeMap::new();
        let mut direct_ids = Vec::new();
        let mut batch_check = Vec::new();
        for item in parallel_results {
            let (id, val, local_edges) = item?;
            for mut edge in local_edges {
                edge.ordinal = edges.len();
                edges.push(edge);
            }
            direct_ids.push(id.clone());
            batch_check.push((id.clone(), val.clone()));
            resolved.insert(id, val);
        }
        let batch_refs: Vec<(&ArtifactId, ArtifactValue)> = batch_check
            .iter()
            .map(|(id, val)| (id, val.clone()))
            .collect();
        self.ensure_batch_present_or_recover(&batch_refs, stack)?;
        let mut visited_written = BTreeSet::new();
        for id in direct_ids {
            self.collect_transitive_written_inputs(
                &id,
                stack,
                &mut visited_written,
                edges,
                &mut resolved,
            )?;
        }
        Ok((resolved, host_paths))
    }

    /// Looks up a dynamic action by index or declared output; optionally skips specs with dirty inputs.
    pub(super) fn find_dynamic_action(
        &self,
        analysis: &AnalysisResult,
        owner: &ConfiguredLabel,
        action_idx: u32,
        require_ready_inputs: bool,
        stack: &CallStack,
        mut edges: Option<&mut Vec<Edge>>,
    ) -> Result<Option<ActionSpec>> {
        if let Some(dyn_spec) = find_dynamic_spec(analysis, action_idx) {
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
            if let Some(edge_list) = edges.as_deref_mut() {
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
            return Ok(actions
                .iter()
                .find(|item| dynamic_action_matches(item, dyn_spec, action_idx))
                .cloned());
        }
        if action_idx < dynamic_next_action_idx(analysis) {
            return Ok(None);
        }
        for dyn_spec in &analysis.dynamics {
            if require_ready_inputs && !self.dynamic_inputs_ready(dyn_spec)? {
                continue;
            }
            let plan_rec = self.demand_node(
                &Key::DynamicPlan {
                    owner: owner.clone(),
                    dynamic_idx: dyn_spec.dynamic_idx,
                },
                stack,
            )?;
            if let Some(edge_list) = edges.as_deref_mut() {
                edge_list.push(make_edge(edge_list.len(), &plan_rec));
            }
            if let Some(Value::DynamicPlan { actions }) = plan_rec.value.as_deref()
                && let Some(found) = actions
                    .iter()
                    .find(|item| dynamic_action_matches(item, dyn_spec, action_idx))
            {
                return Ok(Some(found.clone()));
            }
        }
        Ok(None)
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
        let Some((_, meta)) = self
            .cache
            .local()
            .verified_blob_with_meta(expected_sha256)?
        else {
            return self.cache.put_file(full_path);
        };
        self.cache
            .put_file_with_known_digest(full_path, expected_sha256, meta.len())
    }
}

pub(super) fn find_dynamic_spec(
    analysis: &AnalysisResult,
    action_idx: u32,
) -> Option<&DynamicSpec> {
    analysis.dynamics.iter().find(|spec| {
        spec.output_action_indices
            .values()
            .any(|idx| *idx == action_idx)
    })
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

pub(super) fn dynamic_next_action_idx(analysis: &AnalysisResult) -> u32 {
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
        .max()
        .map_or(0, |max_idx| max_idx + 1)
}

pub(super) fn dynamic_action_matches(
    item: &ActionSpec,
    dyn_spec: &DynamicSpec,
    action_idx: u32,
) -> bool {
    item.idx == action_idx
        || item
            .outputs
            .iter()
            .any(|out| dyn_spec.output_action_indices.get(&out.short_path) == Some(&action_idx))
}

fn remap_dynamic_action_indices(
    actions: &mut [ActionSpec],
    expected_indices: &BTreeMap<String, u32>,
    next_idx: u32,
    owner: &ConfiguredLabel,
) -> Result<()> {
    for action in actions {
        let Some(first_out) = action.outputs.first() else {
            continue;
        };
        let Some(expected_idx) = expected_indices.get(&first_out.short_path) else {
            let has_declared_out = action
                .outputs
                .iter()
                .any(|out| expected_indices.contains_key(&out.short_path));
            if action.idx >= next_idx && !has_declared_out {
                continue;
            }
            bail!(
                "dynamic_output callback bound undeclared output '{}' on '{}'",
                first_out.short_path,
                owner.target.canonical()
            );
        };
        for out in &action.outputs {
            if !expected_indices.contains_key(&out.short_path) {
                bail!(
                    "dynamic_output callback bound undeclared output '{}' on '{}'",
                    out.short_path,
                    owner.target.canonical()
                );
            }
        }
        action.idx = *expected_idx;
    }
    Ok(())
}
