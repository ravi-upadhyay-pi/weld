use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::TempDir;

use crate::cache::ActionCache;
use crate::cache::CasStore;
use crate::engine::EvictionDigestChanged;
use crate::engine::Session;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::exec::ActionContext;
use crate::exec::ActionExecutor;
use crate::exec::LocalExecutor;
use crate::exec::local::is_abs_host_path;
use crate::exec::staging::check_no_redirected_ancestors;
use crate::exec::staging::materialize_outputs;
use crate::exec::staging::prune_stale_outputs;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::BuiltOutput;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::ProviderValue;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;
use crate::starlark::value_conv::collect_cmd_inputs;

impl Session {
    /// Computes `Key::ActionExec` for `(owner, action_idx)`.
    pub(super) fn compute_action_exec(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let (analysis, analysis_rec) = self.demand_target_analysis(owner, stack)?;
        let action = analysis
            .actions
            .iter()
            .find(|item| item.idx == action_idx)
            .ok_or_else(|| {
                anyhow!(
                    "action #{action_idx} not found on '{}'",
                    owner.target.canonical()
                )
            })?
            .clone();
        let mut edges = vec![make_edge(0, &analysis_rec)];
        let (inputs, host_paths) = self.collect_action_inputs(&action.kind, stack, &mut edges)?;
        let mut host_obs = BTreeMap::new();
        for host_path in host_paths {
            let rec = self.demand_node(
                &Key::HostFile {
                    path: host_path.clone(),
                },
                stack,
            )?;
            if let Some(Value::HostFile(obs)) = rec.value.as_ref() {
                host_obs.insert(host_path, obs.clone());
            }
            edges.push(make_edge(edges.len(), &rec));
        }
        let exec_root = TempDir::new_in(&self.exec_tmp_root)?;
        self.counters
            .action_cache_lookups
            .fetch_add(1, Ordering::Relaxed);
        let base_digest =
            crate::exec::compute_action_digest(&action, &inputs, &self.config.exec_platform)?;
        let digest = if host_obs.is_empty() {
            base_digest
        } else {
            let payload = serde_json::json!({
                "base": base_digest,
                "host": host_obs,
            });
            crate::fs_util::sha256_bytes(&serde_json::to_vec(&payload)?)
        };
        let local_only = matches!(
            action.kind,
            ActionKind::Run {
                local_only: true,
                ..
            }
        );
        let cached = if local_only {
            None
        } else {
            self.cache.get_action_result(&crate::model::Digest {
                sha256: digest.clone(),
                size_bytes: 0,
            })?
        };
        let action_result = if let Some(hit) = cached {
            self.counters
                .action_cache_hits
                .fetch_add(1, Ordering::Relaxed);
            hit
        } else {
            // Bypass LocalExecutor's host-blind AC when host tool files are part of the digest.
            let mut exec_action = action.clone();
            let allow_upload = match &mut exec_action.kind {
                ActionKind::Run {
                    local_only: run_local,
                    allow_cache_upload,
                    ..
                } if !host_obs.is_empty() => {
                    let prev_upload = *allow_cache_upload;
                    *run_local = true;
                    prev_upload
                }
                ActionKind::Run {
                    allow_cache_upload, ..
                } => *allow_cache_upload,
                _ => true,
            };
            let mut executed = LocalExecutor.execute(&ActionContext {
                owner,
                action: &exec_action,
                inputs: &inputs,
                exec_root: exec_root.path(),
                cache: &self.cache,
                platform: &self.config.exec_platform,
            })?;
            if !host_obs.is_empty() {
                executed.action_digest = digest.clone();
                if !local_only && allow_upload {
                    self.cache.put_action_result(
                        &crate::model::Digest {
                            sha256: digest,
                            size_bytes: 0,
                        },
                        &executed,
                    )?;
                }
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
        let Some(Value::ActionExec(action_result)) = exec_rec.value.as_ref() else {
            bail!("missing ActionExec result for '{}'", exec_key.encode());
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
        match id {
            ArtifactId::Source { repo, path } => {
                let rec = self.demand_node(
                    &Key::SourceFile {
                        repo: repo.clone(),
                        path: path.clone(),
                    },
                    stack,
                )?;
                edges.push(make_edge(edges.len(), &rec));
                let Some(Value::SourceFile(FileObservation::File { sha256, executable })) =
                    rec.value.as_ref()
                else {
                    bail!("missing source file '{repo}//{path}'");
                };
                let full_path = self.repo_root_of(repo)?.join(path);
                let digest = self.cache.put_file(&full_path)?;
                debug_assert_eq!(digest.sha256, *sha256);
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
                let Some(Value::ArtifactProjection(value)) = proj_rec.value else {
                    bail!("missing ArtifactProjection for '{short_path}'");
                };
                self.ensure_artifact_present_or_recover(
                    owner,
                    *action_idx,
                    short_path,
                    &value,
                    stack,
                )?;
                Ok(value)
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
                    let Some(Value::ArtifactProjection(value)) = proj_rec.value else {
                        bail!("missing projected artifact '{short_path}/{sub_path}'");
                    };
                    self.ensure_artifact_present_or_recover(
                        owner,
                        *action_idx,
                        short_path,
                        &value,
                        stack,
                    )?;
                    Ok(value)
                }
                _ => {
                    let base_val = self.resolve_artifact_value(base, stack, edges)?;
                    project_tree_subpath(&base_val, sub_path)
                }
            },
        }
    }

    /// Ensures all transitive `ValidationInfo` actions succeed and materializes selected outputs.
    pub fn build_and_materialize_target(
        &self,
        configured: &ConfiguredLabel,
        subtarget: Option<&str>,
        stack: &CallStack,
    ) -> Result<(Vec<BuiltOutput>, bool)> {
        let (analysis, _) = self.demand_target_analysis(configured, stack)?;
        if analysis.incompatible {
            return Ok((Vec::new(), true));
        }
        self.enforce_validations(&analysis, stack)?;
        let providers =
            self.select_subtarget_providers(&configured.target, subtarget, &analysis)?;
        let mut requested = Vec::new();
        collect_default_artifacts(&providers, &mut requested);
        let mut action_groups: BTreeMap<(ConfiguredLabel, u32), BTreeMap<String, ArtifactValue>> =
            BTreeMap::new();
        let mut all_expected_by_dir: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if let Some(default_info) = analysis.providers.get(&CanonicalProviderId::default_info()) {
            let mut all_target_outputs = Vec::new();
            collect_default_outputs_from_fields(default_info, &mut all_target_outputs);
            for id in all_target_outputs {
                if let ArtifactId::Declared {
                    owner, short_path, ..
                } = id
                {
                    let dir_key = format!(
                        "weld-out/gen/{}/{}",
                        crate::fs_util::short_hash(owner.config.as_str()),
                        owner.target.out_rel_dir()
                    );
                    all_expected_by_dir
                        .entry(dir_key)
                        .or_default()
                        .insert(short_path);
                }
            }
        }
        let mut materialized = Vec::new();
        for artifact_id in requested {
            let mut sink = Vec::new();
            let val = self.resolve_artifact_value(&artifact_id, stack, &mut sink)?;
            match artifact_id {
                ArtifactId::Declared {
                    owner,
                    action_idx,
                    short_path,
                    ..
                } => {
                    action_groups
                        .entry((owner, action_idx))
                        .or_default()
                        .insert(short_path, val);
                }
                ArtifactId::Source { repo, path } => {
                    let full = self.repo_root_of(&repo)?.join(&path);
                    let (digest, executable) = match val {
                        ArtifactValue::File { digest, executable } => (digest, executable),
                        ArtifactValue::Directory { manifest } => (manifest.tree_digest, false),
                    };
                    materialized.push(BuiltOutput {
                        label: configured.target.canonical(),
                        path: full.to_string_lossy().to_string(),
                        sha256: digest.sha256,
                        size_bytes: digest.size_bytes,
                        executable,
                        is_dir: false,
                    });
                }
                ArtifactId::Projected { base, sub_path } => {
                    if let ArtifactId::Declared {
                        owner,
                        action_idx,
                        short_path,
                        ..
                    } = *base
                    {
                        let combined = format!("{short_path}/{sub_path}");
                        action_groups
                            .entry((owner, action_idx))
                            .or_default()
                            .insert(combined, val);
                    }
                }
            }
        }
        let mut stats_delta = crate::model::Stats::default();
        for (rel_dir, expected) in all_expected_by_dir {
            let target_dir = self.root_repo_dir.join(rel_dir);
            check_no_redirected_ancestors(&target_dir, &self.root_repo_dir)?;
            prune_stale_outputs(&target_dir, &expected)?;
        }
        for ((owner, action_idx), outputs) in action_groups {
            let mut built = materialize_outputs(
                &self.root_repo_dir,
                &owner,
                action_idx,
                &outputs,
                &self.cache,
                &mut stats_delta,
            )?;
            materialized.append(&mut built);
        }
        self.counters
            .artifacts_materialized
            .fetch_add(stats_delta.artifacts_materialized, Ordering::Relaxed);
        Ok((materialized, false))
    }

    /// Ensures every declared `ValidationInfo` artifact builds cleanly.
    pub(super) fn enforce_validations(
        &self,
        analysis: &crate::model::AnalysisResult,
        stack: &CallStack,
    ) -> Result<()> {
        let Some(validation_info) = analysis
            .providers
            .get(&CanonicalProviderId::validation_info())
        else {
            return Ok(());
        };
        let Some(ProviderValue::List(specs)) = validation_info.get("validations") else {
            return Ok(());
        };
        for spec in specs {
            if let ProviderValue::Struct(fields) = spec
                && let Some(ProviderValue::Artifact(id)) = fields.get("validation_result")
            {
                let mut sink = Vec::new();
                let _ = self.resolve_artifact_value(id, stack, &mut sink)?;
            }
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
        match kind {
            ActionKind::Run { cmd, env, cwd, .. } => {
                collect_cmd_inputs(cmd, &mut needed);
                collect_cmd_host_paths(cmd, &mut host_paths);
                for spec in env.values() {
                    collect_cmd_inputs(spec, &mut needed);
                    collect_cmd_host_paths(spec, &mut host_paths);
                }
                if let Some(dir) = cwd {
                    needed.push(dir.clone());
                }
            }
            ActionKind::Write {
                content: WriteContent::CmdArgs(spec),
                with_inputs: true,
                ..
            } => {
                collect_cmd_inputs(spec, &mut needed);
            }
            ActionKind::WriteJson { inputs, .. } => {
                needed.extend(inputs.iter().cloned());
            }
            ActionKind::CopyFile { src, .. } => needed.push(src.clone()),
            ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
                needed.extend(entries.values().cloned());
            }
            ActionKind::FilteredDir { src_dir, .. } => needed.push(src_dir.clone()),
            ActionKind::MergedDir { dirs, .. } => needed.extend(dirs.iter().cloned()),
            ActionKind::ExtractArchive { archive, .. } => needed.push(archive.clone()),
            ActionKind::Write { .. } | ActionKind::DownloadFile { .. } => {}
        }
        let mut resolved = BTreeMap::new();
        for id in needed {
            if resolved.contains_key(&id) {
                continue;
            }
            let val = self.resolve_artifact_value(&id, stack, edges)?;
            resolved.insert(id, val);
        }
        Ok((resolved, host_paths))
    }

    fn ensure_artifact_present_or_recover(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        short_path: &str,
        value: &ArtifactValue,
        stack: &CallStack,
    ) -> Result<()> {
        if self.artifact_blobs_exist(value)? {
            return Ok(());
        }
        let producer_key = Key::ActionExec {
            owner: owner.clone(),
            action_idx,
        };
        let encoded = producer_key.encode();
        if !self.recovered_producers.insert(encoded.clone()) {
            bail!("CAS blob for '{short_path}' remained missing after recovery");
        }
        self.counters
            .cas_evictions_recovered
            .fetch_add(1, Ordering::Relaxed);
        let rebuilt = self.recompute_node(&producer_key, stack)?;
        let Some(Value::ActionExec(ActionResultValue { outputs, .. })) = rebuilt.value else {
            bail!("recovery rebuild missing ActionExec value for '{encoded}'");
        };
        if let Some(new_val) = outputs.get(short_path)
            && !new_val.semantic_eq(value)
        {
            return Err(EvictionDigestChanged {
                producer_key: encoded,
                rel_path: short_path.to_string(),
            }
            .into());
        }
        if !self.artifact_blobs_exist(value)? {
            bail!("recovery rebuild did not restore CAS blob for '{short_path}'");
        }
        Ok(())
    }

    fn artifact_blobs_exist(&self, value: &ArtifactValue) -> Result<bool> {
        match value {
            ArtifactValue::File { digest, .. } => self.cache.contains(digest),
            ArtifactValue::Directory { manifest } => {
                for entry in &manifest.entries {
                    if entry.symlink_target.is_none() && !self.cache.contains(&entry.digest)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }
}

fn collect_cmd_host_paths(spec: &CmdArgsSpec, out: &mut Vec<String>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) if is_abs_host_path(text) => {
                if !out.iter().any(|existing| existing == text) {
                    out.push(text.clone());
                }
            }
            CmdArgPart::Nested(inner) => collect_cmd_host_paths(inner, out),
            _ => {}
        }
    }
}

fn project_tree_subpath(value: &ArtifactValue, sub_path: &str) -> Result<ArtifactValue> {
    let ArtifactValue::Directory { manifest } = value else {
        bail!("cannot project subpath '{sub_path}' from a non-directory artifact");
    };
    let norm = normalize_rel_path(sub_path)?;
    if let Some(exact) = manifest.entries.iter().find(|entry| entry.rel_path == norm) {
        return Ok(ArtifactValue::File {
            digest: exact.digest.clone(),
            executable: exact.executable,
        });
    }
    let prefix = format!("{norm}/");
    let mut entries = Vec::new();
    for entry in &manifest.entries {
        if let Some(tail) = entry.rel_path.strip_prefix(&prefix) {
            entries.push(crate::model::TreeEntry {
                rel_path: tail.to_string(),
                digest: entry.digest.clone(),
                executable: entry.executable,
                symlink_target: entry.symlink_target.clone(),
            });
        }
    }
    if entries.is_empty() {
        bail!("subpath '{norm}' not found in directory artifact");
    }
    Ok(ArtifactValue::Directory {
        manifest: TreeManifest::from_entries(entries)?,
    })
}

fn collect_default_artifacts(providers: &crate::model::ProviderMap, out: &mut Vec<ArtifactId>) {
    let Some(default_info) = providers.get(&CanonicalProviderId::default_info()) else {
        return;
    };
    collect_default_outputs_from_fields(default_info, out);
}

fn collect_default_outputs_from_fields(
    fields: &BTreeMap<String, ProviderValue>,
    out: &mut Vec<ArtifactId>,
) {
    if let Some(ProviderValue::List(items)) = fields.get("default_outputs")
        && !items.is_empty()
    {
        for item in items {
            if let ProviderValue::Artifact(id) = item {
                out.push(id.clone());
            }
        }
        return;
    }
    if let Some(ProviderValue::Artifact(id)) = fields.get("default_output") {
        out.push(id.clone());
    }
}
