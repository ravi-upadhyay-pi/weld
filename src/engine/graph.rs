use std::fs;
use std::path::Path;

use anyhow::Result;
use anyhow::bail;

use super::Engine;
use crate::cas::hash_file;
use crate::changes::discover_repo_packages;
use crate::changes::is_git_ignored;
use crate::changes::observe_dir;
use crate::changes::observe_file;
use crate::executor::is_abs_host_path;
use crate::executor::unwrap_location_ref;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::TargetBuildValue;
use crate::model::TargetDecl;
use crate::model::TestOutcome;
use crate::model::Value;

pub(super) const MAX_DEMAND_DEPTH: usize = 64;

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
        let rec = self.demand_key(&Key::TargetBuild {
            label: label.to_string(),
        })?;
        match rec.value {
            Some(Value::TargetBuild(val)) => Ok(val),
            _ => bail!("missing target build value for '{label}'"),
        }
    }

    pub(super) fn demand_key(&mut self, key: &Key) -> Result<NodeRecord> {
        let encoded = key.encode();
        if self.active_set.contains(&encoded) {
            let start_idx = self
                .active_stack
                .iter()
                .position(|k| k == &encoded)
                .unwrap_or(0);
            let mut cycle = self.active_stack[start_idx..].to_vec();
            cycle.push(encoded);
            bail!("dependency cycle detected: {}", cycle.join(" -> "));
        }
        let existing = self.store.get_node(&encoded, &mut self.stats)?;
        let rec = if let Some(rec) = &existing
            && rec.state == NodeState::Valid
            && rec.value.is_some()
        {
            if matches!(key, Key::TargetBuild { .. }) {
                self.stats.targets_skipped_clean += 1;
            }
            rec.clone()
        } else {
            if self.active_stack.len() >= MAX_DEMAND_DEPTH {
                bail!(
                    "dependency depth limit ({MAX_DEMAND_DEPTH}) exceeded while evaluating '{encoded}'"
                );
            }
            self.active_stack.push(encoded.clone());
            self.active_set.insert(encoded.clone());
            let result = if let Some(rec) = &existing
                && rec.state == NodeState::Suspect
                && rec.value.is_some()
                && !matches!(key, Key::MapItem { .. })
            {
                match self.try_promote_suspect(key, rec) {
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
        let (state, error) = match &new_value {
            Value::MapItem(verdict) if verdict.outcome == TestOutcome::Fail => {
                (NodeState::Failed, Some(verdict.diagnostics.clone()))
            }
            _ => (NodeState::Valid, None),
        };
        let value_rev = match retained_value_rev(existing.as_ref(), &new_value) {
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

    fn try_promote_suspect(&mut self, key: &Key, rec: &NodeRecord) -> Result<Option<NodeRecord>> {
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
        if matches!(key, Key::TargetBuild { .. }) {
            self.stats.targets_early_cutoff += 1;
        }
        self.store
            .put_node(promoted.clone(), None, &mut self.stats)?;
        Ok(Some(promoted))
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
            Key::TargetBuild { label } => self.compute_target_build(label),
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
