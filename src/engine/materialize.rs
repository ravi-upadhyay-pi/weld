use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::engine::CommandSession;
use crate::engine::EvictionDigestChanged;
use crate::engine::action_dag::artifact_action_node;
use crate::engine::action_dag::collect_kind_inputs;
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
use crate::model::CacheUploadScope;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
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
    /// Ensures transitive `ValidationInfo` actions succeed, executes requested artifact actions,
    /// and materializes outputs when `materialize` is true.
    pub fn build_target(
        &self,
        configured: &ConfiguredLabel,
        subtarget: Option<&str>,
        materialize: bool,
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
        if !materialize {
            let mut sink = Vec::new();
            for artifact_id in &requested {
                sink.clear();
                self.resolve_artifact_value_deferred(artifact_id, stack, &mut sink)?;
            }
            return Ok((Vec::new(), false));
        }
        let (expected_files, expected_dirs) =
            collect_expected_outputs(&analysis.providers, configured);
        let (mut out, action_groups) =
            self.resolve_and_group_artifacts(&configured.target, &requested, stack)?;
        let target_dir = self
            .runtime
            .root_repo_dir
            .join(canonical_output_prefix(configured));
        let lock_arcs = self.lock_group_dirs(&action_groups, Some(&target_dir));
        let _guards: Vec<_> = lock_arcs.iter().map(|lock| lock.lock()).collect();
        check_no_redirected_ancestors(&target_dir, &self.runtime.root_repo_dir)?;
        let expected_hash = hash_expected_outputs(&expected_files, &expected_dirs);
        let current_stamp = FileStamp::from_path(&target_dir);
        let has_nested_outputs = expected_files
            .iter()
            .chain(expected_dirs.iter())
            .any(|path| path.contains('/'));
        let is_clean = !has_nested_outputs
            && current_stamp.as_ref().is_some_and(|stamp| {
                self.runtime
                    .pruned_dirs
                    .get(&target_dir)
                    .is_some_and(|entry| entry.0 == expected_hash && entry.1 == *stamp)
            });
        if !is_clean {
            prune_stale_outputs(&target_dir, &expected_files, &expected_dirs)?;
        }
        self.materialize_action_groups(action_groups, &mut out)?;
        if !has_nested_outputs && let Some(stamp) = FileStamp::from_path(&target_dir) {
            self.runtime
                .pruned_dirs
                .insert(target_dir, (expected_hash, stamp));
        } else {
            self.runtime.pruned_dirs.remove(&target_dir);
        }
        Ok((out, false))
    }

    /// Resolves and materializes an arbitrary list of artifacts (including transitive `with_inputs`),
    /// skipping direct or transitive artifacts already listed in `skip_materialized`.
    pub(super) fn materialize_artifact_list(
        &self,
        display_label: &CanonicalLabel,
        ids: &[ArtifactId],
        skip_materialized: &BTreeSet<ArtifactId>,
        stack: &CallStack,
    ) -> Result<Vec<BuiltOutput>> {
        let mut sink = Vec::new();
        let mut resolved_map = self.resolve_inputs_deferred(ids.to_vec(), stack, &mut sink)?;
        resolved_map.retain(|id, _| !skip_materialized.contains(id));
        let (mut out, action_groups) =
            self.group_resolved_artifacts(display_label, resolved_map, stack)?;
        let lock_arcs = self.lock_group_dirs(&action_groups, None);
        let _guards: Vec<_> = lock_arcs.iter().map(|lock| lock.lock()).collect();
        self.materialize_action_groups(action_groups, &mut out)?;
        Ok(out)
    }

    /// Ensures every `ValidationInfo` artifact on `root` and all reachable `TargetAnalysis` deps succeeds.
    pub(super) fn enforce_validations_transitive(
        &self,
        root: &ConfiguredLabel,
        stack: &CallStack,
    ) -> Result<()> {
        let mut artifacts = Vec::new();
        self.collect_transitive_validation_artifacts(root, &mut artifacts)?;
        let mut sink = Vec::new();
        for id in artifacts {
            sink.clear();
            let _ = self.resolve_artifact_value_deferred(&id, stack, &mut sink)?;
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
        let mut visited = BTreeSet::from([root_encoded.clone()]);
        let mut queue = VecDeque::from([root_encoded]);
        while let Some(encoded) = queue.pop_front() {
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
            self.enqueue_target_analysis_edges(&encoded, &mut visited, &mut queue)?;
        }
        Ok(())
    }

    /// Ensures all non-`Source` artifact blobs in `inputs` are present in local CAS, rebuilding evicted producers.
    pub(super) fn ensure_inputs_local_or_recover(
        &self,
        inputs: &BTreeMap<ArtifactId, ArtifactValue>,
        mark_frontier: bool,
        stack: &CallStack,
    ) -> Result<()> {
        let batch: Vec<(&ArtifactId, &ArtifactValue)> = inputs.iter().collect();
        self.ensure_batch_local_or_recover(&batch, mark_frontier, stack)
    }

    /// Ensures all non-`Source` artifact blobs in `resolved` are present in local CAS via one batched fetch,
    /// transparently rebuilding any missing producers in parallel.
    pub(super) fn ensure_batch_local_or_recover(
        &self,
        resolved: &[(&ArtifactId, &ArtifactValue)],
        mark_frontier: bool,
        stack: &CallStack,
    ) -> Result<()> {
        let mut missing_local = Vec::new();
        let mut seen = BTreeSet::new();
        for (artifact_id, value) in resolved {
            if matches!(artifact_id, ArtifactId::Source { .. }) {
                continue;
            }
            value.try_for_each_file_digest::<Error>(|digest| {
                if seen.insert(digest.sha256.as_str()) && !self.cache.contains_local(digest)? {
                    missing_local.push(digest.clone());
                }
                Ok(())
            })?;
        }
        if missing_local.is_empty() {
            return Ok(());
        }
        self.cache.prefetch_missing_local(&missing_local)?;
        let mut still_missing = BTreeSet::new();
        for digest in &missing_local {
            if !self.cache.contains_local(digest)? {
                still_missing.insert(digest.sha256.as_str());
            }
        }
        if still_missing.is_empty() {
            return Ok(());
        }
        let epoch = stack
            .recovery_epoch
            .unwrap_or_else(|| self.recovery.current_epoch());
        if let Some(eviction) = self.recovery.aborted_eviction(epoch) {
            return Err(eviction.into());
        }
        let producers = collect_missing_producers(resolved, &still_missing);
        let batch_cancelled = AtomicBool::new(false);
        let results = self.scheduler.map_parallel(producers, |batch| {
            self.recover_missing_producer(batch, mark_frontier, epoch, &batch_cancelled, stack)
        });
        for item in results {
            item?;
        }
        Ok(())
    }

    fn recover_missing_producer(
        &self,
        batch: MissingProducer<'_>,
        mark_frontier: bool,
        epoch: u64,
        batch_cancelled: &AtomicBool,
        stack: &CallStack,
    ) -> Result<()> {
        if let Some(eviction) = self.recovery.aborted_eviction(epoch) {
            return Err(eviction.into());
        }
        if batch_cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        if mark_frontier
            && self.upload_scope == CacheUploadScope::Frontier
            && self.repo_graph.is_immutable(&batch.owner.target.repo)
        {
            self.mark_frontier_boundary(&batch.owner, batch.action_idx, stack)?;
        }
        if self.all_missing_items_local(&batch.items)? {
            return Ok(());
        }
        let encoded = Key::ActionExec {
            owner: batch.owner.clone(),
            action_idx: batch.action_idx,
        }
        .encode();
        let rebuilt = match self.recover_producer_single_flight(
            epoch,
            &batch.owner,
            batch.action_idx,
            &encoded,
            stack,
        ) {
            Ok(rebuilt) => rebuilt,
            Err(err) => {
                batch_cancelled.store(true, Ordering::Release);
                return Err(err);
            }
        };
        for (short_path, sub_path, value) in &batch.items {
            if let Err(err) = self.verify_recovered_artifact(
                epoch,
                &encoded,
                short_path,
                sub_path,
                value,
                rebuilt.as_ref(),
            ) {
                if let Some(changed) = err.downcast_ref::<EvictionDigestChanged>() {
                    self.recovery.record_eviction(epoch, changed.clone());
                }
                batch_cancelled.store(true, Ordering::Release);
                return Err(err);
            }
        }
        Ok(())
    }

    fn all_missing_items_local(&self, items: &[(&str, String, &ArtifactValue)]) -> Result<bool> {
        for (_, _, value) in items {
            if !self.artifact_blobs_local(value)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn action_outputs_local(&self, value: &Value) -> Result<bool> {
        let Value::ActionExec(ActionResultValue { outputs, .. }) = value else {
            return Ok(false);
        };
        for artifact in outputs.values() {
            if !self.artifact_blobs_local(artifact)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn resolve_cached_recovery_outcome(
        &self,
        epoch: u64,
        encoded: &[u8],
        cached: Result<Arc<Value>, SlotError>,
    ) -> Result<Option<Result<Arc<Value>, Error>>> {
        match cached {
            Ok(val) => {
                if self.action_outputs_local(val.as_ref())? {
                    Ok(Some(Ok(val)))
                } else {
                    self.recovery.invalidate_outcome_if_epoch(epoch, encoded);
                    Ok(None)
                }
            }
            Err(err) => Ok(Some(Err(err.into_anyhow(encoded)))),
        }
    }

    fn lock_group_dirs(
        &self,
        action_groups: &GroupedActionOutputs,
        extra: Option<&PathBuf>,
    ) -> Vec<Arc<Mutex<()>>> {
        let mut dirs: BTreeSet<PathBuf> = action_groups
            .keys()
            .map(|(owner, _)| {
                self.runtime
                    .root_repo_dir
                    .join(canonical_output_prefix(owner))
            })
            .collect();
        if let Some(extra_dir) = extra {
            dirs.insert(extra_dir.clone());
        }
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

    fn materialize_action_groups(
        &self,
        action_groups: GroupedActionOutputs,
        out: &mut Vec<BuiltOutput>,
    ) -> Result<()> {
        let mut stats_delta = Stats::default();
        for ((owner, _action_idx), outputs) in action_groups {
            let mut built = materialize_outputs(
                &self.runtime.root_repo_dir,
                &owner,
                &outputs,
                &self.cache,
                &mut stats_delta,
            )?;
            out.append(&mut built);
        }
        self.counters
            .artifacts_materialized
            .fetch_add(stats_delta.artifacts_materialized, Ordering::Relaxed);
        Ok(())
    }

    fn enqueue_target_analysis_edges(
        &self,
        encoded: &[u8],
        visited: &mut BTreeSet<Vec<u8>>,
        queue: &mut VecDeque<Vec<u8>>,
    ) -> Result<()> {
        for edge in self.store.get_forward_edges(encoded)?.iter() {
            if matches!(Key::decode(&edge.dep_key), Ok(Key::TargetAnalysis { .. }))
                && visited.insert(edge.dep_key.clone())
            {
                queue.push_back(edge.dep_key.clone());
            }
        }
        Ok(())
    }

    fn mark_frontier_boundary(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        stack: &CallStack,
    ) -> Result<()> {
        let mut queue = VecDeque::from([(owner.clone(), action_idx)]);
        let mut visited = HashSet::new();
        while let Some((cur_owner, cur_idx)) = queue.pop_front() {
            if !self.repo_graph.is_immutable(&cur_owner.target.repo)
                || !visited.insert((cur_owner.clone(), cur_idx))
            {
                continue;
            }
            let (analysis, _) = self.demand_target_analysis(&cur_owner, stack)?;
            let Some(action) =
                self.lookup_action_spec(&analysis, &cur_owner, cur_idx, true, stack, None)?
            else {
                continue;
            };
            if action.kind.uses_remote_action_cache() {
                self.frontier_actions.insert((cur_owner, cur_idx));
                continue;
            }
            if !action.kind.forwards_input_blobs() {
                continue;
            }
            let mut inputs = Vec::new();
            let resolve_tset = |id: &str| self.resolve_tset(id);
            collect_kind_inputs(&action.kind, &resolve_tset, &mut inputs);
            for input in inputs {
                if let Some(upstream) = artifact_action_node(&input) {
                    queue.push_back(upstream);
                }
            }
        }
        Ok(())
    }

    fn verify_recovered_artifact(
        &self,
        epoch: u64,
        encoded: &[u8],
        short_path: &str,
        sub_path: &str,
        value: &ArtifactValue,
        rebuilt_val: &Value,
    ) -> Result<()> {
        if self.artifact_blobs_local(value)? {
            return Ok(());
        }
        let Value::ActionExec(ActionResultValue { outputs, .. }) = rebuilt_val else {
            bail!(
                "recovery rebuild missing ActionExec value for '{}'",
                Key::display_encoded(encoded)
            );
        };
        let Some(new_val) = outputs.get(short_path) else {
            return Err(EvictionDigestChanged {
                producer_key: encoded.to_vec(),
                rel_path: entry_rel_path(short_path, sub_path),
                epoch,
            }
            .into());
        };
        let matches = if sub_path.is_empty() {
            new_val.semantic_eq(value)
        } else {
            project_tree_subpath(new_val, sub_path)
                .is_ok_and(|projected| projected.semantic_eq(value))
        };
        if !matches {
            return Err(EvictionDigestChanged {
                producer_key: encoded.to_vec(),
                rel_path: entry_rel_path(short_path, sub_path),
                epoch,
            }
            .into());
        }
        if !self.artifact_blobs_local(value)? {
            bail!("CAS blob for '{short_path}' remained missing after recovery");
        }
        Ok(())
    }

    fn recover_producer_single_flight(
        &self,
        epoch: u64,
        owner: &ConfiguredLabel,
        action_idx: u32,
        encoded: &[u8],
        stack: &CallStack,
    ) -> Result<Arc<Value>> {
        let (slot, is_owner) = loop {
            if let Some(eviction) = self.recovery.aborted_eviction(epoch) {
                return Err(eviction.into());
            }
            if let Some(cached) = self.recovery.cached_outcome(epoch, encoded)
                && let Some(resolved) =
                    self.resolve_cached_recovery_outcome(epoch, encoded, cached)?
            {
                return resolved;
            }
            match self.recovery.slots.entry((epoch, encoded.to_vec())) {
                Entry::Occupied(existing) => break (existing.get().clone(), false),
                Entry::Vacant(vacant) => {
                    // Check in-memory outcomes under the slot shard lock, releasing it before disk I/O.
                    if let Some(cached) = self.recovery.cached_outcome(epoch, encoded) {
                        drop(vacant);
                        if let Some(resolved) =
                            self.resolve_cached_recovery_outcome(epoch, encoded, cached)?
                        {
                            return resolved;
                        }
                        continue;
                    }
                    let created = Arc::new((Mutex::new(None), Condvar::new()));
                    vacant.insert(created.clone());
                    break (created, true);
                }
            }
        };
        if !is_owner {
            let mut guard = slot.0.lock();
            while guard.is_none() {
                self.scheduler.while_parked(|| slot.1.wait(&mut guard));
            }
            return match guard.as_ref().expect("recovery slot populated") {
                Ok(val) => Ok(Arc::clone(val)),
                Err(err) => Err(err.clone().into_anyhow(encoded)),
            };
        }
        let guard = RecoveryGuard {
            session: self,
            epoch,
            encoded: encoded.to_vec(),
            slot,
            completed: false,
        };
        if let Some(eviction) = self.recovery.aborted_eviction(epoch) {
            guard.complete(Err(SlotError::EvictionDigestChanged(eviction.clone())));
            return Err(eviction.into());
        }
        self.counters
            .cas_evictions_recovered
            .fetch_add(1, Ordering::Relaxed);
        match self.recompute_action_bypassing_cache(owner, action_idx, stack) {
            Ok(rebuilt) => match rebuilt.value {
                Some(val) if matches!(val.as_ref(), Value::ActionExec(_)) => {
                    guard.complete(Ok(Arc::clone(&val)));
                    Ok(val)
                }
                _ => {
                    let message = format!(
                        "recovery rebuild missing ActionExec value for '{}'",
                        Key::display_encoded(encoded)
                    );
                    guard.complete(Err(SlotError::Other(message.clone())));
                    bail!("{message}")
                }
            },
            Err(err) => {
                guard.complete(Err(SlotError::from_anyhow(&err)));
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
        let mut sink = Vec::new();
        for artifact_id in requested {
            sink.clear();
            let val = self.resolve_artifact_value_deferred(artifact_id, stack, &mut sink)?;
            resolved.push((artifact_id.clone(), val));
        }
        self.group_resolved_artifacts(display_label, resolved, stack)
    }

    fn group_resolved_artifacts(
        &self,
        display_label: &CanonicalLabel,
        resolved: impl IntoIterator<Item = (ArtifactId, ArtifactValue)>,
        stack: &CallStack,
    ) -> Result<(Vec<BuiltOutput>, GroupedActionOutputs)> {
        let items: Vec<(ArtifactId, ArtifactValue)> = resolved.into_iter().collect();
        let batch: Vec<(&ArtifactId, &ArtifactValue)> =
            items.iter().map(|(id, val)| (id, val)).collect();
        self.ensure_batch_local_or_recover(&batch, true, stack)?;
        let mut materialized = Vec::new();
        let mut action_groups: GroupedActionOutputs = BTreeMap::new();
        for (artifact_id, val) in items {
            if let Some((owner, action_idx, short_path, sub_path)) =
                artifact_id.base_declared_with_subpath()
            {
                action_groups
                    .entry((owner.clone(), action_idx))
                    .or_default()
                    .insert(entry_rel_path(short_path, &sub_path), val);
                continue;
            }
            if let ArtifactId::Source { repo, path, .. } = artifact_id {
                let full = self.repo_root_of(&repo)?.join(&path);
                let (digest, executable, is_dir) = match val {
                    ArtifactValue::File { digest, executable } => (digest, executable, false),
                    ArtifactValue::Directory { manifest } => (manifest.tree_digest, false, true),
                };
                materialized.push(BuiltOutput {
                    label: display_label.canonical(),
                    path: full.to_string_lossy().to_string(),
                    sha256: digest.sha256,
                    size_bytes: digest.size_bytes,
                    executable,
                    is_dir,
                });
            }
        }
        Ok((materialized, action_groups))
    }

    fn artifact_blobs_local(&self, value: &ArtifactValue) -> Result<bool> {
        let mut all_local = true;
        value.try_for_each_file_digest::<Error>(|digest| {
            if all_local && !self.cache.contains_local(digest)? {
                all_local = false;
            }
            Ok(())
        })?;
        Ok(all_local)
    }
}

/// Projects a single file or subdirectory manifest out of a directory `ArtifactValue`.
pub(super) fn project_tree_subpath(value: &ArtifactValue, sub_path: &str) -> Result<ArtifactValue> {
    let ArtifactValue::Directory { manifest } = value else {
        bail!("cannot project subpath '{sub_path}' from a non-directory artifact");
    };
    let norm = normalize_rel_path(sub_path)?;
    if let Ok(idx) = manifest
        .entries
        .binary_search_by(|entry| entry.rel_path.as_str().cmp(norm.as_str()))
    {
        let exact = &manifest.entries[idx];
        if exact.symlink_target.is_some() {
            bail!("cannot project symlink entry '{norm}' from directory artifact");
        }
        return Ok(ArtifactValue::File {
            digest: exact.digest.clone(),
            executable: exact.executable,
        });
    }
    let prefix = format!("{norm}/");
    let start = manifest
        .entries
        .partition_point(|entry| entry.rel_path.as_str() < prefix.as_str());
    let mut entries = Vec::new();
    for entry in &manifest.entries[start..] {
        let Some(tail) = entry.rel_path.strip_prefix(&prefix) else {
            break;
        };
        entries.push(TreeEntry {
            rel_path: tail.to_string(),
            digest: entry.digest.clone(),
            executable: entry.executable,
            symlink_target: entry.symlink_target.clone(),
        });
    }
    if entries.is_empty() {
        bail!("subpath '{norm}' not found in directory artifact");
    }
    Ok(ArtifactValue::Directory {
        manifest: TreeManifest::from_entries(entries)?,
    })
}

pub(super) fn collect_default_artifacts(providers: &ProviderMap, out: &mut Vec<ArtifactId>) {
    let Some(default_info) = providers.get(&CanonicalProviderId::default_info()) else {
        return;
    };
    collect_default_outputs_from_fields(default_info, out);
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
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    let Some(default_info) = providers.get(&CanonicalProviderId::default_info()) else {
        return (files, dirs);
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
    collect_subtarget_default_outputs(default_info, &mut all_outputs);
    for id in all_outputs {
        let Some((owner, _, short_path, sub_path)) = id.base_declared_with_subpath() else {
            continue;
        };
        if owner != configured {
            continue;
        }
        if !sub_path.is_empty() {
            dirs.insert(entry_rel_path(short_path, &sub_path));
        } else if id.base_declared().is_some_and(|(_, _, is_dir)| is_dir) {
            dirs.insert(short_path.to_string());
        } else {
            files.insert(short_path.to_string());
        }
    }
    (files, dirs)
}

fn entry_rel_path(short_path: &str, sub_path: &str) -> String {
    if sub_path.is_empty() {
        short_path.to_string()
    } else {
        format!("{short_path}/{sub_path}")
    }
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

fn collect_subtarget_default_outputs(
    default_info: &BTreeMap<String, ProviderValue>,
    out: &mut Vec<ArtifactId>,
) {
    let Some(ProviderValue::Dict(sub_targets)) = default_info.get("sub_targets") else {
        return;
    };
    for entry in sub_targets.values() {
        let ProviderValue::List(prov_list) = entry else {
            continue;
        };
        for prov in prov_list {
            if let ProviderValue::Provider { id, fields } = prov
                && *id == CanonicalProviderId::default_info()
            {
                collect_default_outputs_from_fields(fields, out);
            }
        }
    }
}

type RecoverySlot = Arc<(Mutex<Option<Result<Arc<Value>, SlotError>>>, Condvar)>;

const MAX_RETRIES_PER_PRODUCER: usize = 2;

struct EvictionBuffer {
    pending: Vec<(u64, EvictionDigestChanged)>,
    last: Option<EvictionDigestChanged>,
}

#[derive(Default)]
struct RetryCoordinator {
    marked_epoch: HashMap<Vec<u8>, u64>,
    retries_per_producer: HashMap<Vec<u8>, usize>,
}

impl RetryCoordinator {
    fn prune_marked(&self, pending: &mut Vec<(u64, EvictionDigestChanged)>) {
        pending.retain(|(recorded, item)| {
            self.marked_epoch
                .get(&item.producer_key)
                .copied()
                .unwrap_or(0)
                < *recorded
        });
    }
}

/// Epoch-scoped single-flight, memoization, and fail-fast abort state for CAS eviction recovery.
pub(crate) struct RecoveryState {
    epoch: AtomicU64,
    evicted_epoch: AtomicU64,
    slots: DashMap<(u64, Vec<u8>), RecoverySlot>,
    outcomes: DashMap<Vec<u8>, (u64, Result<Arc<Value>, SlotError>)>,
    evictions: Mutex<EvictionBuffer>,
    retry_state: Mutex<RetryCoordinator>,
}

impl RecoveryState {
    pub(crate) fn new() -> Self {
        Self {
            epoch: AtomicU64::new(1),
            evicted_epoch: AtomicU64::new(0),
            slots: DashMap::new(),
            outcomes: DashMap::new(),
            evictions: Mutex::new(EvictionBuffer {
                pending: Vec::new(),
                last: None,
            }),
            retry_state: Mutex::new(RetryCoordinator::default()),
        }
    }

    pub(crate) fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(crate) fn cached_outcome(
        &self,
        epoch: u64,
        encoded: &[u8],
    ) -> Option<Result<Arc<Value>, SlotError>> {
        let entry = self.outcomes.get(encoded)?;
        (entry.0 == epoch).then(|| entry.1.clone())
    }

    pub(crate) fn invalidate_outcome_if_epoch(&self, epoch: u64, encoded: &[u8]) {
        self.outcomes
            .remove_if(encoded, |_, (recorded, _)| *recorded == epoch);
    }

    pub(crate) fn record_outcome(
        &self,
        epoch: u64,
        encoded: &[u8],
        outcome: Result<Arc<Value>, SlotError>,
    ) {
        match self.outcomes.entry(encoded.to_vec()) {
            Entry::Occupied(mut existing) => {
                if existing.get().0 <= epoch {
                    *existing.get_mut() = (epoch, outcome);
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert((epoch, outcome));
            }
        }
    }

    pub(crate) fn record_eviction(&self, epoch: u64, changed: EvictionDigestChanged) {
        let mut evictions = self.evictions.lock();
        evictions.last = Some(changed.clone());
        let exists = evictions.pending.iter().any(|(recorded, item)| {
            *recorded == epoch && item.producer_key == changed.producer_key
        });
        if !exists {
            evictions.pending.push((epoch, changed));
        }
        self.evicted_epoch.fetch_max(epoch, Ordering::AcqRel);
    }

    pub(crate) fn aborted_eviction(&self, epoch: u64) -> Option<EvictionDigestChanged> {
        if self.evicted_epoch.load(Ordering::Acquire) < epoch
            && self.epoch.load(Ordering::Acquire) == epoch
        {
            return None;
        }
        let evictions = self.evictions.lock();
        if let Some((_, changed)) = evictions
            .pending
            .iter()
            .find(|(recorded, _)| *recorded >= epoch)
        {
            return Some(changed.clone());
        }
        (self.epoch.load(Ordering::Acquire) != epoch)
            .then(|| evictions.last.clone())
            .flatten()
    }

    pub(crate) fn try_advance_after_eviction(
        &self,
        attempt_epoch: u64,
        fallback: &EvictionDigestChanged,
        mark_suspect: impl FnOnce(&[Vec<u8>]) -> Result<()>,
    ) -> Result<bool> {
        let mut coordinator = self.retry_state.lock();
        let (order, candidates) = self.collect_pending_evictions(attempt_epoch, fallback);
        let unmarked: Vec<(Vec<u8>, u64)> = order
            .into_iter()
            .filter_map(|key| {
                let recorded_epoch = candidates[&key];
                let already_marked = coordinator.marked_epoch.get(&key).copied().unwrap_or(0);
                (already_marked < recorded_epoch).then_some((key, recorded_epoch))
            })
            .collect();
        if unmarked.is_empty() {
            let mut evictions = self.evictions.lock();
            coordinator.prune_marked(&mut evictions.pending);
            return Ok(true);
        }
        let exhausted = unmarked.iter().any(|(key, _)| {
            coordinator
                .retries_per_producer
                .get(key)
                .copied()
                .unwrap_or(0)
                >= MAX_RETRIES_PER_PRODUCER
        });
        if exhausted {
            return Ok(false);
        }
        let keys: Vec<Vec<u8>> = unmarked.iter().map(|(key, _)| key.clone()).collect();
        mark_suspect(&keys)?;
        let current_epoch = self.epoch.load(Ordering::Acquire);
        for (key, recorded_epoch) in unmarked {
            *coordinator
                .retries_per_producer
                .entry(key.clone())
                .or_insert(0) += 1;
            let entry = coordinator.marked_epoch.entry(key).or_insert(0);
            *entry = (*entry).max(current_epoch.max(recorded_epoch));
        }
        let mut evictions = self.evictions.lock();
        evictions.last = Some(fallback.clone());
        coordinator.prune_marked(&mut evictions.pending);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        Ok(true)
    }

    fn collect_pending_evictions(
        &self,
        attempt_epoch: u64,
        fallback: &EvictionDigestChanged,
    ) -> (Vec<Vec<u8>>, HashMap<Vec<u8>, u64>) {
        let mut order = Vec::new();
        let mut candidates: HashMap<Vec<u8>, u64> = HashMap::new();
        let evictions = self.evictions.lock();
        for (recorded, item) in &evictions.pending {
            if *recorded <= attempt_epoch {
                record_candidate(&mut order, &mut candidates, &item.producer_key, *recorded);
            }
        }
        drop(evictions);
        record_candidate(
            &mut order,
            &mut candidates,
            &fallback.producer_key,
            fallback.epoch.max(1),
        );
        (order, candidates)
    }
}

fn record_candidate(
    order: &mut Vec<Vec<u8>>,
    candidates: &mut HashMap<Vec<u8>, u64>,
    key: &[u8],
    epoch: u64,
) {
    match candidates.get_mut(key) {
        Some(existing) => *existing = (*existing).max(epoch),
        None => {
            let owned = key.to_vec();
            order.push(owned.clone());
            candidates.insert(owned, epoch);
        }
    }
}

struct MissingProducer<'a> {
    owner: ConfiguredLabel,
    action_idx: u32,
    items: Vec<(&'a str, String, &'a ArtifactValue)>,
}

fn collect_missing_producers<'a>(
    resolved: &[(&'a ArtifactId, &'a ArtifactValue)],
    still_missing: &BTreeSet<&str>,
) -> Vec<MissingProducer<'a>> {
    let mut producers: Vec<MissingProducer<'a>> = Vec::new();
    let mut producer_idx: HashMap<(ConfiguredLabel, u32), usize> = HashMap::new();
    for (artifact_id, value) in resolved {
        if matches!(artifact_id, ArtifactId::Source { .. }) {
            continue;
        }
        let has_missing = value
            .try_for_each_file_digest::<()>(|digest| {
                if still_missing.contains(digest.sha256.as_str()) {
                    return Err(());
                }
                Ok(())
            })
            .is_err();
        if !has_missing {
            continue;
        }
        let Some((owner, action_idx, short_path, sub_path)) =
            artifact_id.base_declared_with_subpath()
        else {
            continue;
        };
        let key = (owner.clone(), action_idx);
        let idx = match producer_idx.get(&key) {
            Some(&idx) => idx,
            None => {
                let idx = producers.len();
                producer_idx.insert(key, idx);
                producers.push(MissingProducer {
                    owner: owner.clone(),
                    action_idx,
                    items: Vec::new(),
                });
                idx
            }
        };
        producers[idx].items.push((short_path, sub_path, *value));
    }
    producers
}

struct RecoveryGuard<'a, 'rt> {
    session: &'a CommandSession<'rt>,
    epoch: u64,
    encoded: Vec<u8>,
    slot: RecoverySlot,
    completed: bool,
}

impl RecoveryGuard<'_, '_> {
    fn complete(mut self, outcome: Result<Arc<Value>, SlotError>) {
        self.finish(outcome);
    }

    fn finish(&mut self, outcome: Result<Arc<Value>, SlotError>) {
        if self.completed {
            return;
        }
        self.completed = true;
        // Record outcome before removing the slot so subsequent callers never miss completion.
        self.session
            .recovery
            .record_outcome(self.epoch, &self.encoded, outcome.clone());
        self.session
            .recovery
            .slots
            .remove(&(self.epoch, self.encoded.clone()));
        let mut guard = self.slot.0.lock();
        *guard = Some(outcome);
        self.slot.1.notify_all();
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
        self.finish(Err(SlotError::Other(message)));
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
