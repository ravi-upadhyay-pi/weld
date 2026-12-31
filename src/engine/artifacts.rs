use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::slice;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use super::Engine;
use super::EvictionDigestChanged;
use crate::cas::Cas;
use crate::label::TargetLabel;
use crate::label::normalize_rel_path;
use crate::model::Artifact;
use crate::model::Key;
use crate::model::TargetBuildValue;
use crate::model::Value;

impl Engine {
    pub(super) fn load_artifact_bytes_with_recovery(&mut self, art: &Artifact) -> Result<Vec<u8>> {
        if let Some(bytes) = self.cas.get_verified_bytes(&art.sha256)? {
            return Ok(bytes);
        }
        if self.recovered_producers.contains(&art.producer_key) {
            bail!(
                "CAS blob '{}' for '{}' remained unavailable after recovery",
                art.sha256,
                art.rel_path
            );
        }
        self.recovered_producers.insert(art.producer_key.clone());
        self.stats.cas_evictions_recovered += 1;
        let producer = Key::decode(&art.producer_key)
            .ok_or_else(|| anyhow!("invalid producer key '{}'", art.producer_key))?;
        let prev = self.store.get_node(&art.producer_key, &mut self.stats)?;
        let prev_rev = prev.as_ref().map(|rec| rec.value_rev);
        let rebuilt = match producer {
            Key::TargetBuild { label } => self.demand_target_build_node(&label, true)?,
            other => {
                if self.active_set.contains(&art.producer_key) {
                    bail!(
                        "dependency cycle detected while recovering '{}'",
                        art.producer_key
                    );
                }
                self.active_stack.push(art.producer_key.clone());
                self.active_set.insert(art.producer_key.clone());
                let rebuilt_res = self.recompute_node(&other, prev);
                self.active_stack.pop();
                self.active_set.remove(&art.producer_key);
                rebuilt_res?
            }
        };
        if let Some(bytes) = self.cas.get_verified_bytes(&art.sha256)? {
            // Sibling outputs may have drifted during recovery even when this artifact matched.
            if prev_rev != Some(rebuilt.value_rev) {
                self.store
                    .mark_downstream_suspect(slice::from_ref(&art.producer_key), &mut self.stats)?;
            }
            return Ok(bytes);
        }
        if let Some(Value::TargetBuild(tb)) = rebuilt.value
            && tb
                .outputs
                .iter()
                .any(|out| out.rel_path == art.rel_path && out.sha256 != art.sha256)
        {
            return Err(EvictionDigestChanged {
                producer_key: art.producer_key.clone(),
                rel_path: art.rel_path.clone(),
            }
            .into());
        }
        bail!("rebuilt producer did not restore blob '{}'", art.sha256)
    }

    pub(super) fn materialize_target_outputs(
        &mut self,
        build: &TargetBuildValue,
        label: &str,
        subtarget: Option<&str>,
    ) -> Result<Vec<String>> {
        let parsed = TargetLabel::parse(label, "")?;
        let target_dir = self.out_dir.join(parsed.out_rel_dir());
        // Never prune a directory redirected outside the output tree by a local link.
        for path in target_dir.ancestors().take_while(|p| *p != self.repo_root) {
            if path.is_symlink() {
                bail!("output directory is a symlink: {}", path.display());
            }
        }
        let selected = match subtarget {
            Some(sub) => build
                .subtargets
                .get(sub)
                .ok_or_else(|| anyhow!("target '{label}' has no subtarget '{sub}'"))?
                .as_slice(),
            None => build.outputs.as_slice(),
        };
        let mut expected = BTreeSet::new();
        for artifact in &build.outputs {
            let path = &artifact.rel_path;
            if normalize_rel_path(path)? != *path || !expected.insert(path.clone()) {
                bail!("invalid or duplicate output '{path}' for {label}");
            }
        }
        for artifact in build.subtargets.values().flatten() {
            let path = &artifact.rel_path;
            if normalize_rel_path(path)? != *path {
                bail!("invalid output '{path}' for {label}");
            }
            expected.insert(path.clone());
        }
        prune_stale_outputs(&target_dir, &expected)?;
        let mut materialized = Vec::with_capacity(selected.len());
        for art in selected {
            let dest = target_dir.join(&art.rel_path);
            if !Cas::file_matches(&dest, &art.sha256, art.executable)
                && !self
                    .cas
                    .materialize_to(&art.sha256, &dest, art.executable, &mut self.stats)?
            {
                let bytes = self.load_artifact_bytes_with_recovery(art)?;
                let _ = self.cas.put_bytes(&bytes)?;
                if !self
                    .cas
                    .materialize_to(&art.sha256, &dest, art.executable, &mut self.stats)?
                {
                    bail!(
                        "failed to materialize recovered output '{}'",
                        dest.display()
                    );
                }
            }
            materialized.push(dest.to_string_lossy().to_string());
        }
        Ok(materialized)
    }

    pub(super) fn artifact_out_path(&self, label: &str, art: &Artifact) -> Result<PathBuf> {
        let parsed = TargetLabel::parse(label, "")?;
        Ok(self.out_dir.join(parsed.out_rel_dir()).join(&art.rel_path))
    }
}

fn prune_stale_outputs(target_dir: &Path, expected: &BTreeSet<String>) -> Result<()> {
    if !target_dir.is_dir() {
        return Ok(());
    }
    let mut dirs_to_visit = vec![target_dir.to_path_buf()];
    let mut visited_dirs = Vec::new();
    while let Some(dir) = dirs_to_visit.pop() {
        visited_dirs.push(dir.clone());
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs_to_visit.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(target_dir)?
                .to_string_lossy()
                .replace('\\', "/");
            if !expected.contains(&rel) {
                fs::remove_file(&path)?;
            }
        }
    }
    for dir in visited_dirs.into_iter().rev() {
        if dir != target_dir && fs::read_dir(&dir)?.next().is_none() {
            fs::remove_dir(&dir)?;
        }
    }
    Ok(())
}
