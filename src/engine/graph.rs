use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use super::Engine;
use super::build::target_build_dep_labels;
use crate::cas::hash_file;
use crate::changes::discover_repo_packages;
use crate::changes::is_git_ignored;
use crate::changes::observe_dir;
use crate::changes::observe_file;
use crate::executor::is_abs_host_path;
use crate::executor::unwrap_location_ref;
use crate::label::TargetLabel;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::TargetBuildValue;
use crate::model::TargetDecl;
use crate::model::TestOutcome;
use crate::model::Value;

struct TargetBuildFrame {
    label: String,
    existing: Option<NodeRecord>,
    decl_rec: NodeRecord,
    decl: TargetDecl,
    pending_deps: Vec<String>,
    next_dep_idx: usize,
    dep_records: HashMap<String, NodeRecord>,
    suspect_edges: Option<Vec<Edge>>,
}

impl Engine {
    pub(super) fn demand_target_decl(&mut self, label: &str) -> Result<TargetDecl> {
        let rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        match rec.value {
            Some(Value::TargetDecl(decl)) => Ok(decl),
            _ => bail!("missing target declaration for '{label}'"),
        }
    }

    pub(super) fn demand_target_build(&mut self, label: &str) -> Result<TargetBuildValue> {
        let rec = self.demand_target_build_node(label, false)?;
        match rec.value {
            Some(Value::TargetBuild(val)) => Ok(val),
            _ => bail!("missing target build value for '{label}'"),
        }
    }

    pub(super) fn demand_target_build_node(
        &mut self,
        root_label: &str,
        force_recompute_root: bool,
    ) -> Result<NodeRecord> {
        let base_depth = self.active_stack.len();
        let result = self.run_target_build_loop(root_label, force_recompute_root);
        while self.active_stack.len() > base_depth {
            if let Some(popped) = self.active_stack.pop() {
                self.active_set.remove(&popped);
            }
        }
        result
    }

    pub(super) fn demand_target_subtarget_node(
        &mut self,
        label: &str,
        subtarget: &str,
        preloaded_build: Option<&NodeRecord>,
    ) -> Result<NodeRecord> {
        let key = Key::TargetSubtarget {
            label: label.to_string(),
            subtarget: subtarget.to_string(),
        };
        let encoded = key.encode();
        if self.active_set.contains(&encoded) {
            bail!("dependency cycle detected: {}", self.format_cycle(&encoded));
        }
        let existing = self.store.get_node(&encoded, &mut self.stats)?;
        if let Some(rec) = &existing
            && rec.state == NodeState::Valid
            && rec.value.is_some()
        {
            return Ok(rec.clone());
        }
        self.active_stack.push(encoded.clone());
        self.active_set.insert(encoded.clone());
        let result =
            self.refresh_target_subtarget(&key, label, subtarget, preloaded_build, existing);
        self.active_stack.pop();
        self.active_set.remove(&encoded);
        result
    }

    fn refresh_target_subtarget(
        &mut self,
        key: &Key,
        label: &str,
        subtarget: &str,
        preloaded_build: Option<&NodeRecord>,
        existing: Option<NodeRecord>,
    ) -> Result<NodeRecord> {
        let build_rec = match preloaded_build {
            Some(rec) => rec.clone(),
            None => self.demand_target_build_node(label, false)?,
        };
        let Some(Value::TargetBuild(tb)) = build_rec.value.as_ref() else {
            bail!("missing build value for dependency '{label}'");
        };
        let artifacts = tb
            .subtargets
            .get(subtarget)
            .cloned()
            .ok_or_else(|| anyhow!("target '{label}' has no subtarget '{subtarget}'"))?;
        let new_edges = vec![edge(0, &build_rec)];
        self.store_computed_node(
            key,
            existing.as_ref(),
            Value::TargetSubtarget { artifacts },
            new_edges,
        )
    }

    pub(super) fn demand_key(&mut self, key: &Key) -> Result<NodeRecord> {
        if let Key::TargetBuild { label } = key {
            return self.demand_target_build_node(label, false);
        }
        if let Key::TargetSubtarget { label, subtarget } = key {
            return self.demand_target_subtarget_node(label, subtarget, None);
        }
        let encoded = key.encode();
        if self.active_set.contains(&encoded) {
            bail!("dependency cycle detected: {}", self.format_cycle(&encoded));
        }
        let existing = self.store.get_node(&encoded, &mut self.stats)?;
        let rec = if let Some(rec) = &existing
            && rec.state == NodeState::Valid
            && rec.value.is_some()
        {
            rec.clone()
        } else {
            self.active_stack.push(encoded.clone());
            self.active_set.insert(encoded.clone());
            let result = if let Some(rec) = &existing
                && rec.state == NodeState::Suspect
                && rec.value.is_some()
                && !matches!(key, Key::MapItem { .. })
            {
                match self.try_promote_suspect(rec) {
                    Ok(Some(promoted)) => Ok(promoted),
                    Ok(None) => self.recompute_node(key, existing),
                    Err(err) => Err(err),
                }
            } else {
                self.recompute_node(key, existing)
            };
            self.active_stack.pop();
            self.active_set.remove(&encoded);
            result?
        };
        if let Key::BzlModule { path } = key
            && !self.bzl_cache.contains_key(path)
        {
            self.load_bzl_into_memory(path)?;
        }
        Ok(rec)
    }

    pub(super) fn recompute_node(
        &mut self,
        key: &Key,
        existing: Option<NodeRecord>,
    ) -> Result<NodeRecord> {
        let (new_value, new_edges) = self.compute_key(key)?;
        self.store_computed_node(key, existing.as_ref(), new_value, new_edges)
    }

    fn run_target_build_loop(
        &mut self,
        root_label: &str,
        force_recompute_root: bool,
    ) -> Result<NodeRecord> {
        let mut frames = Vec::new();
        if let Some(rec) =
            self.push_or_skip_target_build(root_label, force_recompute_root, &mut frames)?
        {
            return Ok(rec);
        }
        loop {
            let next_dep = {
                let top = frames.last_mut().expect("target build stack non-empty");
                if top.next_dep_idx < top.pending_deps.len() {
                    let dep = top.pending_deps[top.next_dep_idx].clone();
                    top.next_dep_idx += 1;
                    Some(dep)
                } else {
                    None
                }
            };
            if let Some(dep_label) = next_dep {
                if let Some(rec) = self.push_or_skip_target_build(&dep_label, false, &mut frames)? {
                    let top = frames.last_mut().expect("target build stack non-empty");
                    top.dep_records.insert(dep_label, rec);
                }
                continue;
            }
            let frame = frames.pop().expect("target build stack non-empty");
            let completed_label = frame.label.clone();
            let rec = self.finish_target_build_frame(frame)?;
            if let Some(popped) = self.active_stack.pop() {
                self.active_set.remove(&popped);
            }
            if let Some(consumer) = frames.last_mut() {
                consumer.dep_records.insert(completed_label, rec);
            } else {
                return Ok(rec);
            }
        }
    }

    fn push_or_skip_target_build(
        &mut self,
        label: &str,
        force_recompute: bool,
        frames: &mut Vec<TargetBuildFrame>,
    ) -> Result<Option<NodeRecord>> {
        let encoded = Key::TargetBuild {
            label: label.to_string(),
        }
        .encode();
        if self.active_set.contains(&encoded) {
            bail!("dependency cycle detected: {}", self.format_cycle(&encoded));
        }
        let existing = self.store.get_node(&encoded, &mut self.stats)?;
        if !force_recompute
            && let Some(rec) = &existing
            && rec.state == NodeState::Valid
            && rec.value.is_some()
        {
            self.stats.targets_skipped_clean += 1;
            return Ok(Some(rec.clone()));
        }
        let decl_rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        let Some(Value::TargetDecl(decl)) = decl_rec.value.clone() else {
            bail!("missing declaration for '{label}'");
        };
        let parsed = TargetLabel::parse(label, "")?;
        let pending_deps = target_build_dep_labels(&decl, &parsed.package)?;
        // Only keep suspect edges when TargetDecl kept its revision; otherwise removed deps are dropped.
        let suspect_edges = if !force_recompute
            && let Some(rec) = &existing
            && rec.state == NodeState::Suspect
            && rec.value.is_some()
        {
            let prev_edges = self.store.get_forward_edges(&rec.key, &mut self.stats)?;
            let decl_unchanged = prev_edges
                .first()
                .is_some_and(|e| e.dep_key == decl_rec.key && e.observed_rev == decl_rec.value_rev);
            decl_unchanged.then_some(prev_edges)
        } else {
            None
        };
        self.active_stack.push(encoded.clone());
        self.active_set.insert(encoded);
        frames.push(TargetBuildFrame {
            label: label.to_string(),
            existing,
            decl_rec,
            decl,
            pending_deps,
            next_dep_idx: 0,
            dep_records: HashMap::new(),
            suspect_edges,
        });
        Ok(None)
    }

    fn finish_target_build_frame(&mut self, frame: TargetBuildFrame) -> Result<NodeRecord> {
        if let Some(prev_edges) = &frame.suspect_edges
            && let Some(existing_rec) = &frame.existing
            && self.can_promote_target_build(prev_edges, &frame.dep_records)?
        {
            let mut promoted = existing_rec.clone();
            promoted.state = NodeState::Valid;
            self.stats.targets_early_cutoff += 1;
            self.store
                .put_node(promoted.clone(), None, &mut self.stats)?;
            return Ok(promoted);
        }
        let key = Key::TargetBuild {
            label: frame.label.clone(),
        };
        let (new_value, new_edges) = self.compute_target_build_from_decl(
            &frame.label,
            frame.decl_rec,
            frame.decl,
            &frame.dep_records,
        )?;
        self.store_computed_node(&key, frame.existing.as_ref(), new_value, new_edges)
    }

    fn can_promote_target_build(
        &mut self,
        prev_edges: &[Edge],
        dep_records: &HashMap<String, NodeRecord>,
    ) -> Result<bool> {
        for prev_edge in prev_edges.iter().skip(1) {
            let Some(dep_key) = Key::decode(&prev_edge.dep_key) else {
                return Ok(false);
            };
            let dep_rev = match &dep_key {
                Key::TargetBuild { label } => {
                    let Some(dep_rec) = dep_records.get(label) else {
                        return Ok(false);
                    };
                    dep_rec.value_rev
                }
                Key::TargetSubtarget { label, subtarget } => {
                    self.demand_target_subtarget_node(label, subtarget, dep_records.get(label))?
                        .value_rev
                }
                _ => self.demand_key(&dep_key)?.value_rev,
            };
            if dep_rev != prev_edge.observed_rev {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn store_computed_node(
        &mut self,
        key: &Key,
        existing: Option<&NodeRecord>,
        new_value: Value,
        new_edges: Vec<Edge>,
    ) -> Result<NodeRecord> {
        let (state, error) = match &new_value {
            Value::MapItem(verdict) if verdict.outcome == TestOutcome::Fail => {
                (NodeState::Failed, Some(verdict.diagnostics.clone()))
            }
            _ => (NodeState::Valid, None),
        };
        let value_rev = match retained_value_rev(existing, &new_value) {
            Some(rev) => {
                if matches!(key, Key::TargetBuild { .. }) {
                    self.stats.targets_early_cutoff += 1;
                }
                rev
            }
            None => self.store.alloc_rev(),
        };
        let record = NodeRecord {
            key: key.encode(),
            kind: key.kind().to_string(),
            state,
            value_rev,
            value: Some(new_value),
            error,
            updated_run_id: self.store.run_id,
        };
        self.store
            .put_node(record.clone(), Some(new_edges), &mut self.stats)?;
        Ok(record)
    }

    fn try_promote_suspect(&mut self, rec: &NodeRecord) -> Result<Option<NodeRecord>> {
        let prev_edges = self.store.get_forward_edges(&rec.key, &mut self.stats)?;
        for prev_edge in &prev_edges {
            let Some(dep_key) = Key::decode(&prev_edge.dep_key) else {
                return Ok(None);
            };
            let dep_rec = self.demand_key(&dep_key)?;
            if dep_rec.value_rev != prev_edge.observed_rev {
                return Ok(None);
            }
        }
        let mut promoted = rec.clone();
        promoted.state = NodeState::Valid;
        self.store
            .put_node(promoted.clone(), None, &mut self.stats)?;
        Ok(Some(promoted))
    }

    fn format_cycle(&self, repeated: &str) -> String {
        let start_idx = self
            .active_stack
            .iter()
            .position(|k| k == repeated)
            .unwrap_or(0);
        let mut cycle = self.active_stack[start_idx..].to_vec();
        cycle.push(repeated.to_string());
        cycle.join(" -> ")
    }

    fn compute_key(&mut self, key: &Key) -> Result<(Value, Vec<Edge>)> {
        match key {
            Key::SourceFile { path } => self.compute_source_file(path),
            Key::HostFile { path } => self.compute_host_file(path),
            Key::PackageDir { package } => self.compute_package_dir(package),
            Key::RepoPackages => self.compute_repo_packages(),
            Key::BzlModule { path } => self.compute_bzl_module(path),
            Key::BuildPackage { package } => self.compute_build_package(package),
            Key::TargetDecl { label } => self.compute_target_decl(label),
            Key::TargetBuild { .. } => unreachable!("TargetBuild is evaluated iteratively"),
            Key::TargetSubtarget { .. } => unreachable!("TargetSubtarget is evaluated directly"),
            Key::MapDiscover { label, map_name } => self.compute_map_discover(label, map_name),
            Key::MapItem {
                label,
                map_name,
                item_id,
            } => self.compute_single_map_item(label, map_name, item_id),
        }
    }

    pub(super) fn recheck_host_files(&mut self) -> Result<Vec<String>> {
        let host_keys = self.store.list_keys_by_kind("host_file", &mut self.stats)?;
        let mut changed = Vec::new();
        for key in host_keys {
            let Some(Key::HostFile { path }) = Key::decode(&key) else {
                continue;
            };
            let Some(existing) = self.store.get_node(&key, &mut self.stats)? else {
                continue;
            };
            let new_value = Value::SourceFile(self.observe_host_file_cached(&path)?);
            let same = existing
                .value
                .as_ref()
                .is_some_and(|v| v.semantic_eq(&new_value));
            if !same {
                let rev = self.store.alloc_rev();
                self.store.put_node(
                    NodeRecord {
                        key: key.clone(),
                        kind: existing.kind,
                        state: NodeState::Valid,
                        value_rev: rev,
                        value: Some(new_value),
                        error: None,
                        updated_run_id: self.store.run_id,
                    },
                    Some(Vec::new()),
                    &mut self.stats,
                )?;
                changed.push(key);
            }
        }
        Ok(changed)
    }

    pub(super) fn host_tool_obs(&mut self, tool: &str) -> Result<Option<FileObservation>> {
        let inner = unwrap_location_ref(tool);
        if is_abs_host_path(inner) {
            Ok(Some(self.observe_host_file_cached(inner)?))
        } else {
            Ok(None)
        }
    }

    fn compute_source_file(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = observe_file(&self.repo_root, path, &mut self.stats)?;
        if is_git_ignored(&self.repo_root, path) {
            self.store.baseline.ignored_inputs.insert(path.to_string());
        }
        Ok((Value::SourceFile(obs), Vec::new()))
    }

    fn compute_host_file(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = self.observe_host_file_cached(path)?;
        Ok((Value::SourceFile(obs), Vec::new()))
    }

    fn observe_host_file_cached(&mut self, path: &str) -> Result<FileObservation> {
        if let Some(obs) = self.host_file_cache.get(path) {
            return Ok(obs.clone());
        }
        let target = Path::new(path);
        let obs = match fs::metadata(target) {
            Ok(meta) if meta.is_file() => {
                let (sha256, executable) = hash_file(target)?;
                self.stats.files_hashed += 1;
                FileObservation::File { sha256, executable }
            }
            Ok(_) => FileObservation::Directory,
            Err(_) => FileObservation::Missing,
        };
        self.host_file_cache.insert(path.to_string(), obs.clone());
        Ok(obs)
    }

    fn compute_package_dir(&mut self, package: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = observe_dir(&self.repo_root, package)?;
        Ok((Value::PackageDir(obs), Vec::new()))
    }

    fn compute_repo_packages(&mut self) -> Result<(Value, Vec<Edge>)> {
        let packages = discover_repo_packages(&self.repo_root)?;
        Ok((Value::RepoPackages { packages }, Vec::new()))
    }
}

pub(super) fn retained_value_rev(prev: Option<&NodeRecord>, new_value: &Value) -> Option<u64> {
    prev.filter(|rec| rec.state != NodeState::Failed)
        .and_then(|rec| rec.value.as_ref().map(|val| (val, rec.value_rev)))
        .filter(|(prev_val, _)| prev_val.semantic_eq(new_value))
        .map(|(_, rev)| rev)
}

pub(super) fn edge(ordinal: usize, dep: &NodeRecord) -> Edge {
    Edge {
        dep_key: dep.key.clone(),
        ordinal,
        observed_rev: dep.value_rev,
    }
}
