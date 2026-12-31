use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::bail;
use dashmap::mapref::entry::Entry;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::cache::CasStore;
use crate::engine::CommandSession;
use crate::engine::EvictionDigestChanged;
use crate::engine::RecoverySlot;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::SlotError;
use crate::exec::staging::check_no_redirected_ancestors;
use crate::exec::staging::materialize_outputs;
use crate::exec::staging::prune_stale_outputs;
use crate::model::ActionResultValue;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::BuiltOutput;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::Digest;
use crate::model::Key;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::Value;
use crate::model::canonical_output_prefix;
use crate::model::label::normalize_rel_path;
use crate::repo::FileStamp;

type GroupedActionOutputs = BTreeMap<(ConfiguredLabel, u32), BTreeMap<String, ArtifactValue>>;

impl CommandSession<'_> {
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
        self.enforce_validations_transitive(configured, stack)?;
        let providers =
            self.select_subtarget_providers(&configured.target, subtarget, &analysis)?;
        let mut requested = Vec::new();
        collect_default_artifacts(&providers, &mut requested);
        let (expected_files_by_dir, expected_dirs_by_dir) =
            collect_expected_outputs(&analysis.providers, configured);
        let (materialized, action_groups) =
            self.resolve_and_group_artifacts(&configured.target, &requested, stack)?;
        let all_dirs: BTreeSet<String> = expected_files_by_dir
            .keys()
            .chain(expected_dirs_by_dir.keys())
            .cloned()
            .collect();
        let mut locked_dirs: BTreeSet<PathBuf> = all_dirs
            .iter()
            .map(|rel_dir| self.runtime.root_repo_dir.join(rel_dir))
            .collect();
        for (owner, _) in action_groups.keys() {
            locked_dirs.insert(
                self.runtime
                    .root_repo_dir
                    .join(canonical_output_prefix(owner)),
            );
        }
        let lock_arcs = self.lock_output_dirs(&locked_dirs);
        let _guards: Vec<_> = lock_arcs.iter().map(|lock| lock.lock()).collect();
        let mut pruned_hashes = Vec::with_capacity(all_dirs.len());
        for rel_dir in &all_dirs {
            let target_dir = self.runtime.root_repo_dir.join(rel_dir);
            check_no_redirected_ancestors(&target_dir, &self.runtime.root_repo_dir)?;
            let empty = BTreeSet::new();
            let files = expected_files_by_dir.get(rel_dir).unwrap_or(&empty);
            let dirs = expected_dirs_by_dir.get(rel_dir).unwrap_or(&empty);
            let expected_hash = hash_expected_outputs(files, dirs);
            let current_stamp = FileStamp::from_path(&target_dir);
            let has_nested_outputs = files
                .iter()
                .chain(dirs.iter())
                .any(|path| path.contains('/'));
            let is_clean = !has_nested_outputs
                && current_stamp.as_ref().is_some_and(|stamp| {
                    self.runtime
                        .pruned_dirs
                        .get(&target_dir)
                        .is_some_and(|entry| entry.0 == expected_hash && entry.1 == *stamp)
                });
            if !is_clean {
                prune_stale_outputs(&target_dir, files, dirs)?;
            }
            if !has_nested_outputs {
                pruned_hashes.push((target_dir, expected_hash));
            } else {
                self.runtime.pruned_dirs.remove(&target_dir);
            }
        }
        let mut out = materialized;
        let mut stats_delta = Stats::default();
        for ((owner, action_idx), outputs) in action_groups {
            let mut built = materialize_outputs(
                &self.runtime.root_repo_dir,
                &owner,
                action_idx,
                &outputs,
                &self.cache,
                &mut stats_delta,
            )?;
            out.append(&mut built);
        }
        for (target_dir, expected_hash) in pruned_hashes {
            if let Some(stamp) = FileStamp::from_path(&target_dir) {
                self.runtime
                    .pruned_dirs
                    .insert(target_dir, (expected_hash, stamp));
            } else {
                self.runtime.pruned_dirs.remove(&target_dir);
            }
        }
        self.counters
            .artifacts_materialized
            .fetch_add(stats_delta.artifacts_materialized, Ordering::Relaxed);
        Ok((out, false))
    }

    /// Resolves and materializes an arbitrary list of artifacts (including transitive `with_inputs`).
    pub(super) fn materialize_artifact_list(
        &self,
        display_label: &CanonicalLabel,
        ids: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<Vec<BuiltOutput>> {
        let mut expanded = Vec::new();
        let mut visited_written = BTreeSet::new();
        let mut resolved_written = BTreeMap::new();
        let mut sink = Vec::new();
        for id in ids {
            expanded.push(id.clone());
            self.collect_transitive_written_inputs(
                id,
                stack,
                &mut visited_written,
                &mut sink,
                &mut resolved_written,
            )?;
        }
        for id in resolved_written.into_keys() {
            expanded.push(id);
        }
        let (mut out, action_groups) =
            self.resolve_and_group_artifacts(display_label, &expanded, stack)?;
        let locked_dirs: BTreeSet<PathBuf> = action_groups
            .keys()
            .map(|(owner, _)| {
                self.runtime
                    .root_repo_dir
                    .join(canonical_output_prefix(owner))
            })
            .collect();
        let lock_arcs = self.lock_output_dirs(&locked_dirs);
        let _guards: Vec<_> = lock_arcs.iter().map(|lock| lock.lock()).collect();
        let mut stats_delta = Stats::default();
        for ((owner, action_idx), outputs) in action_groups {
            let mut built = materialize_outputs(
                &self.runtime.root_repo_dir,
                &owner,
                action_idx,
                &outputs,
                &self.cache,
                &mut stats_delta,
            )?;
            out.append(&mut built);
        }
        self.counters
            .artifacts_materialized
            .fetch_add(stats_delta.artifacts_materialized, Ordering::Relaxed);
        Ok(out)
    }

    fn lock_output_dirs(&self, dirs: &BTreeSet<PathBuf>) -> Vec<Arc<Mutex<()>>> {
        dirs.iter()
            .map(|dir| {
                self.runtime
                    .materialize_locks
                    .entry(dir.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone()
            })
            .collect()
    }

    /// Ensures every `ValidationInfo` artifact on `root` and all reachable `TargetAnalysis` deps succeeds.
    pub(super) fn enforce_validations_transitive(
        &self,
        root: &ConfiguredLabel,
        stack: &CallStack,
    ) -> Result<()> {
        let mut artifacts = Vec::new();
        self.collect_transitive_validation_artifacts(root, &mut artifacts)?;
        for id in artifacts {
            let mut sink = Vec::new();
            let _ = self.resolve_artifact_value(&id, stack, &mut sink)?;
        }
        Ok(())
    }

    /// Collects all `ValidationInfo` result artifacts reachable from `root`'s analyzed dependencies.
    pub(super) fn collect_transitive_validation_artifacts(
        &self,
        root: &ConfiguredLabel,
        out: &mut Vec<ArtifactId>,
    ) -> Result<()> {
        let root_encoded = Key::TargetAnalysis {
            label: root.clone(),
        }
        .encode();
        let Some(root_node) = self.store.get_node(&root_encoded)? else {
            return Ok(());
        };
        let Some(Value::TargetAnalysis(root_analysis)) = root_node.value.as_deref() else {
            return Ok(());
        };
        if !root_analysis.has_transitive_validations {
            return Ok(());
        }
        let mut queue = VecDeque::from([root_encoded]);
        let mut visited = BTreeSet::new();
        while let Some(encoded) = queue.pop_front() {
            if !visited.insert(encoded.clone()) {
                continue;
            }
            let Some(node) = self.store.get_node(&encoded)? else {
                continue;
            };
            let Some(Value::TargetAnalysis(analysis)) = node.value.as_deref() else {
                continue;
            };
            if !analysis.has_transitive_validations {
                continue;
            }
            collect_single_validation_artifacts(analysis, out);
            for edge in self.store.get_forward_edges(&encoded)?.iter() {
                if matches!(Key::decode(&edge.dep_key), Ok(Key::TargetAnalysis { .. })) {
                    queue.push_back(edge.dep_key.clone());
                }
            }
        }
        Ok(())
    }

    pub(super) fn ensure_artifact_present_or_recover(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        short_path: &str,
        sub_path: &str,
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
        let rebuilt_val = self.recover_producer_single_flight(&producer_key, &encoded, stack)?;
        let Value::ActionExec(ActionResultValue { outputs, .. }) = rebuilt_val.as_ref() else {
            bail!(
                "recovery rebuild missing ActionExec value for '{}'",
                Key::display_encoded(&encoded)
            );
        };
        if let Some(new_val) = outputs.get(short_path) {
            let compared = if sub_path.is_empty() {
                new_val.clone()
            } else {
                project_tree_subpath(new_val, sub_path)?
            };
            if !compared.semantic_eq(value) {
                return Err(EvictionDigestChanged {
                    producer_key: encoded.to_vec(),
                    rel_path: if sub_path.is_empty() {
                        short_path.to_string()
                    } else {
                        format!("{short_path}/{sub_path}")
                    },
                }
                .into());
            }
        }
        if !self.artifact_blobs_exist(value)? {
            bail!("CAS blob for '{short_path}' remained missing after recovery");
        }
        Ok(())
    }

    fn recover_producer_single_flight(
        &self,
        producer_key: &Key,
        encoded: &[u8],
        stack: &CallStack,
    ) -> Result<Arc<Value>> {
        let (slot, is_owner) = match self.recovery_slots.entry(encoded.to_vec()) {
            Entry::Occupied(existing) => (existing.get().clone(), false),
            Entry::Vacant(vacant) => {
                let created = Arc::new((Mutex::new(None), Condvar::new()));
                vacant.insert(created.clone());
                (created, true)
            }
        };
        if !is_owner {
            let mut guard = slot.0.lock();
            while guard.is_none() {
                slot.1.wait(&mut guard);
            }
            return match guard.as_ref().expect("recovery slot populated") {
                Ok(val) => Ok(Arc::clone(val)),
                Err(err) => Err(err.clone().into_anyhow(encoded)),
            };
        }
        let guard = RecoveryGuard {
            session: self,
            encoded: encoded.to_vec(),
            slot,
            completed: false,
        };
        self.counters
            .cas_evictions_recovered
            .fetch_add(1, Ordering::Relaxed);
        let recomputed = match producer_key {
            Key::ActionExec { owner, action_idx } => {
                self.recompute_action_bypassing_cache(owner, *action_idx, stack)
            }
            _ => self.recompute_node(producer_key, stack),
        };
        match recomputed {
            Ok(rebuilt) => match rebuilt.value {
                Some(val) if matches!(val.as_ref(), Value::ActionExec(_)) => {
                    guard.complete(Ok(Arc::clone(&val)), false);
                    Ok(val)
                }
                _ => {
                    let message = format!(
                        "recovery rebuild missing ActionExec value for '{}'",
                        Key::display_encoded(encoded)
                    );
                    guard.complete(Err(SlotError::Other(message.clone())), true);
                    bail!("{message}")
                }
            },
            Err(err) => {
                guard.complete(Err(SlotError::from_anyhow(&err)), true);
                Err(err)
            }
        }
    }

    fn resolve_and_group_artifacts(
        &self,
        display_label: &CanonicalLabel,
        requested: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<(Vec<BuiltOutput>, GroupedActionOutputs)> {
        let mut resolved = Vec::with_capacity(requested.len());
        for artifact_id in requested {
            let mut sink = Vec::new();
            let val = self.resolve_artifact_value_deferred(artifact_id, stack, &mut sink)?;
            resolved.push((artifact_id, val));
        }
        self.ensure_batch_present_or_recover(&resolved, stack)?;
        let mut materialized = Vec::new();
        let mut action_groups: GroupedActionOutputs = BTreeMap::new();
        for (artifact_id, val) in resolved {
            match artifact_id {
                ArtifactId::Declared {
                    owner,
                    action_idx,
                    short_path,
                    ..
                } => {
                    action_groups
                        .entry((owner.clone(), *action_idx))
                        .or_default()
                        .insert(short_path.clone(), val);
                }
                ArtifactId::Source { repo, path, .. } => {
                    let full = self.repo_root_of(repo)?.join(path);
                    let (digest, executable) = match val {
                        ArtifactValue::File { digest, executable } => (digest, executable),
                        ArtifactValue::Directory { manifest } => (manifest.tree_digest, false),
                    };
                    materialized.push(BuiltOutput {
                        label: display_label.canonical(),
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
                    } = base.as_ref()
                    {
                        action_groups
                            .entry((owner.clone(), *action_idx))
                            .or_default()
                            .insert(format!("{short_path}/{sub_path}"), val);
                    }
                }
            }
        }
        Ok((materialized, action_groups))
    }

    pub(super) fn ensure_batch_present_or_recover(
        &self,
        resolved: &[(&ArtifactId, ArtifactValue)],
        stack: &CallStack,
    ) -> Result<()> {
        let mut missing_local = Vec::new();
        let mut seen = BTreeSet::new();
        for (artifact_id, value) in resolved {
            if matches!(artifact_id, ArtifactId::Source { .. }) {
                continue;
            }
            for digest in value_file_digests(value) {
                if seen.insert(digest.sha256.clone()) && !self.cache.contains_local(&digest)? {
                    missing_local.push(digest);
                }
            }
        }
        if missing_local.is_empty() {
            return Ok(());
        }
        let missing_remote: BTreeSet<String> = self
            .cache
            .find_missing(&missing_local)?
            .into_iter()
            .map(|digest| digest.sha256)
            .collect();
        if missing_remote.is_empty() {
            return Ok(());
        }
        for (artifact_id, value) in resolved {
            let has_missing = value_file_digests(value)
                .iter()
                .any(|digest| missing_remote.contains(&digest.sha256));
            if !has_missing {
                continue;
            }
            match artifact_id {
                ArtifactId::Declared {
                    owner,
                    action_idx,
                    short_path,
                    ..
                } => {
                    self.ensure_artifact_present_or_recover(
                        owner,
                        *action_idx,
                        short_path,
                        "",
                        value,
                        stack,
                    )?;
                }
                ArtifactId::Projected { base, sub_path } => {
                    if let ArtifactId::Declared {
                        owner,
                        action_idx,
                        short_path,
                        ..
                    } = base.as_ref()
                    {
                        self.ensure_artifact_present_or_recover(
                            owner,
                            *action_idx,
                            short_path,
                            sub_path,
                            value,
                            stack,
                        )?;
                    }
                }
                ArtifactId::Source { .. } => {}
            }
        }
        Ok(())
    }

    fn artifact_blobs_exist(&self, value: &ArtifactValue) -> Result<bool> {
        match value {
            ArtifactValue::File { digest, .. } => self.cache.contains(digest),
            ArtifactValue::Directory { manifest } => {
                let digests: Vec<Digest> = manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.symlink_target.is_none())
                    .map(|entry| entry.digest.clone())
                    .collect();
                if digests.is_empty() {
                    return Ok(true);
                }
                Ok(self.cache.find_missing(&digests)?.is_empty())
            }
        }
    }
}

/// Projects a single file or subdirectory manifest out of a directory `ArtifactValue`.
pub(super) fn project_tree_subpath(value: &ArtifactValue, sub_path: &str) -> Result<ArtifactValue> {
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
    for entry in manifest.entries.iter() {
        if let Some(tail) = entry.rel_path.strip_prefix(&prefix) {
            entries.push(TreeEntry {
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

fn value_file_digests(value: &ArtifactValue) -> Vec<Digest> {
    match value {
        ArtifactValue::File { digest, .. } => vec![digest.clone()],
        ArtifactValue::Directory { manifest } => manifest
            .entries
            .iter()
            .filter(|entry| entry.symlink_target.is_none())
            .map(|entry| entry.digest.clone())
            .collect(),
    }
}

fn hash_expected_outputs(files: &BTreeSet<String>, dirs: &BTreeSet<String>) -> u64 {
    let mut hasher = DefaultHasher::new();
    files.hash(&mut hasher);
    dirs.hash(&mut hasher);
    hasher.finish()
}

fn collect_expected_outputs(
    providers: &ProviderMap,
    configured: &ConfiguredLabel,
) -> (
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, BTreeSet<String>>,
) {
    let mut files_by_dir: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut dirs_by_dir: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Some(default_info) = providers.get(&CanonicalProviderId::default_info()) else {
        return (files_by_dir, dirs_by_dir);
    };
    let mut all_outputs = Vec::new();
    collect_default_outputs_from_fields(default_info, &mut all_outputs);
    if let Some(ProviderValue::List(items)) = default_info.get("other_outputs") {
        for item in items {
            if let ProviderValue::Artifact(id) = item {
                all_outputs.push(id.clone());
            }
        }
    }
    if let Some(ProviderValue::Dict(sub_targets)) = default_info.get("sub_targets") {
        for entry in sub_targets.values() {
            if let ProviderValue::List(prov_list) = entry {
                for prov in prov_list {
                    if let ProviderValue::Provider { id, fields } = prov
                        && *id == CanonicalProviderId::default_info()
                    {
                        collect_default_outputs_from_fields(fields, &mut all_outputs);
                    }
                }
            }
        }
    }
    for id in all_outputs {
        if let Some((owner, short_path, is_dir)) = id.base_declared()
            && owner == configured
        {
            let dir_key = canonical_output_prefix(owner);
            if is_dir {
                dirs_by_dir
                    .entry(dir_key)
                    .or_default()
                    .insert(short_path.to_string());
            } else {
                files_by_dir
                    .entry(dir_key)
                    .or_default()
                    .insert(short_path.to_string());
            }
        }
    }
    (files_by_dir, dirs_by_dir)
}

struct RecoveryGuard<'a, 'rt> {
    session: &'a CommandSession<'rt>,
    encoded: Vec<u8>,
    slot: RecoverySlot,
    completed: bool,
}

impl RecoveryGuard<'_, '_> {
    fn complete(mut self, outcome: Result<Arc<Value>, SlotError>, remove_slot: bool) {
        self.completed = true;
        {
            let mut guard = self.slot.0.lock();
            *guard = Some(outcome);
            self.slot.1.notify_all();
        }
        if remove_slot {
            self.session.recovery_slots.remove(&self.encoded);
        }
    }
}

impl Drop for RecoveryGuard<'_, '_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let message = format!(
            "recovery panicked or aborted for '{}'",
            Key::display_encoded(&self.encoded)
        );
        {
            let mut guard = self.slot.0.lock();
            *guard = Some(Err(SlotError::Other(message)));
            self.slot.1.notify_all();
        }
        self.session.recovery_slots.remove(&self.encoded);
    }
}

pub(super) fn collect_default_artifacts(providers: &ProviderMap, out: &mut Vec<ArtifactId>) {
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

fn collect_single_validation_artifacts(analysis: &AnalysisResult, out: &mut Vec<ArtifactId>) {
    let Some(validation_info) = analysis
        .providers
        .get(&CanonicalProviderId::validation_info())
    else {
        return;
    };
    let Some(ProviderValue::List(specs)) = validation_info.get("validations") else {
        return;
    };
    for spec in specs {
        if let ProviderValue::Struct(fields) = spec
            && let Some(ProviderValue::Artifact(id)) = fields.get("validation_result")
        {
            out.push(id.clone());
        }
    }
}
