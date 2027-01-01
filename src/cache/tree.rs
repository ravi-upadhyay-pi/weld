use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
#[cfg(any(windows, test))]
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use parking_lot::Mutex;
use tempfile::Builder;

use crate::cache::gc::touch_mtime_if_stale;
use crate::cache::local::LocalCache;
use crate::cache::local::copy_and_hash;
use crate::cache::local::validate_sha256;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;
use crate::model::validate_manifest_symlinks;

impl LocalCache {
    /// Returns the already-materialized immutable tree directory when present and read-only on disk.
    pub fn existing_tree_dir(&self, tree_sha256: &str) -> Result<Option<PathBuf>> {
        validate_sha256(tree_sha256)?;
        let target_dir = self.trees_root.join(tree_sha256);
        let Ok(meta) = fs::symlink_metadata(&target_dir) else {
            return Ok(None);
        };
        if is_symlink_or_reparse(&meta) || !meta.is_dir() {
            return Ok(None);
        }
        #[cfg(unix)]
        if (meta.permissions().mode() & 0o222) != 0 {
            return Ok(None);
        }
        #[cfg(not(unix))]
        if !meta.permissions().readonly() {
            return Ok(None);
        }
        let _ = touch_mtime_if_stale(&target_dir, meta);
        Ok(Some(target_dir))
    }

    /// Materializes `manifest` once into an immutable directory under `state_dir/trees/<digest>`.
    pub fn materialize_tree(&self, manifest: &TreeManifest) -> Result<PathBuf> {
        let tree_sha = manifest.tree_digest.sha256.as_str();
        if let Some(target_dir) = self.existing_tree_dir(tree_sha)? {
            return Ok(target_dir);
        }
        let result = {
            let lock = self.tree_lock(tree_sha);
            let _guard = lock.lock();
            self.materialize_tree_locked(tree_sha, manifest)
        };
        self.tree_locks
            .remove_if(tree_sha, |_, entry| Arc::strong_count(entry) == 1);
        result
    }

    fn materialize_tree_locked(&self, tree_sha: &str, manifest: &TreeManifest) -> Result<PathBuf> {
        if let Some(target_dir) = self.existing_tree_dir(tree_sha)? {
            return Ok(target_dir);
        }
        let _file_lock = self.lock_tree_file(tree_sha)?;
        if let Some(target_dir) = self.existing_tree_dir(tree_sha)? {
            return Ok(target_dir);
        }
        let target_dir = self.trees_root.join(tree_sha);
        remove_if_exists(&target_dir)?;
        validate_manifest_symlinks(&manifest.entries)?;
        let staging_path = Builder::new()
            .prefix("tree-")
            .tempdir_in(&self.tmp_dir)?
            .keep();
        let mut staging_guard = StagingDirGuard(Some(staging_path.clone()));
        let mut seen = HashSet::new();
        let mut pending_symlinks = Vec::new();
        for entry in manifest.entries.iter() {
            let rel = normalize_rel_path(&entry.rel_path)?;
            if !seen.insert(rel.clone()) {
                bail!("duplicate entry '{rel}' in tree manifest");
            }
            if let Some(target) = &entry.symlink_target {
                pending_symlinks.push((rel, target.as_str()));
                continue;
            }
            self.populate_tree_file(&staging_path, &rel, entry)?;
        }
        #[cfg(windows)]
        order_symlinks_after_targets(&mut pending_symlinks);
        #[cfg(not(windows))]
        {
            for (rel, target) in pending_symlinks {
                create_tree_symlink(&staging_path, &rel, target)?;
            }
            set_tree_subdirs_readonly(&staging_path)?;
        }
        // Mark the top-level directory read-only after rename because updating `..` on a
        // cross-directory rename (cas/tmp -> trees) fails with EACCES on 0555 directories.
        match fs::rename(&staging_path, &target_dir) {
            Ok(()) => {
                staging_guard.retarget(&target_dir);
                #[cfg(windows)]
                {
                    for (rel, target) in pending_symlinks {
                        create_tree_symlink(&target_dir, &rel, target)?;
                    }
                    set_tree_subdirs_readonly(&target_dir)?;
                }
                set_readonly_mode(&target_dir, true)?;
                staging_guard.disarm();
                Ok(target_dir)
            }
            Err(err) => {
                if let Some(existing) = self.existing_tree_dir(tree_sha)? {
                    return Ok(existing);
                }
                Err(err).with_context(|| format!("install tree {}", target_dir.display()))
            }
        }
    }

    fn lock_tree_file(&self, tree_sha: &str) -> Result<File> {
        let lock_path = self.tmp_dir.join(format!("tree-{tree_sha}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open tree lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", lock_path.display()))?;
        Ok(file)
    }

    fn tree_lock(&self, tree_sha: &str) -> Arc<Mutex<()>> {
        self.tree_locks
            .entry(tree_sha.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn populate_tree_file(&self, root: &Path, rel: &str, entry: &TreeEntry) -> Result<()> {
        let dest = prepare_entry_dest(root, rel)?;
        let Some((verified, meta, matched_mode)) =
            self.verified_blob_with_meta_for_mode(&entry.digest.sha256, entry.executable)?
        else {
            bail!(
                "missing CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        };
        if meta.len() != entry.digest.size_bytes {
            bail!(
                "invalid CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        // On macOS, avoid hardlinking Mach-O executables from `cas/exec/` into `trees/` so
        // `dyld` `F_GETPATH` resolves `@loader_path` inside the tree rather than `cas/exec/`.
        let allow_hardlink = matched_mode && (!cfg!(target_os = "macos") || !entry.executable);
        if allow_hardlink && fs::hard_link(&verified, &dest).is_ok() {
            return Ok(());
        }
        let _exec_guard = entry.executable.then(lock_exec_write);
        let mut reader = File::open(&verified)?;
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)?;
        let (actual_hash, actual_size) = copy_and_hash(&mut reader, &mut writer)?;
        drop(writer);
        if actual_hash != entry.digest.sha256 || actual_size != entry.digest.size_bytes {
            let _ = remove_if_exists(&dest);
            let _ = self.evict_blob(&verified);
            bail!(
                "corrupt CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        set_readonly_mode(&dest, entry.executable)
    }
}

struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
    fn retarget(&mut self, path: &Path) {
        self.0 = Some(path.to_path_buf());
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = remove_if_exists(&path);
        }
    }
}

fn prepare_entry_dest(root: &Path, rel: &str) -> Result<PathBuf> {
    let dest = check_no_symlinks(root, rel)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(dest)
}

fn create_tree_symlink(root: &Path, rel: &str, target: &str) -> Result<()> {
    let dest = prepare_entry_dest(root, rel)?;
    create_symlink(target, &dest)
}

#[cfg(any(windows, test))]
pub(super) fn order_symlinks_after_targets<'a>(symlinks: &mut Vec<(String, &'a str)>) {
    let all: HashSet<String> = symlinks.iter().map(|(rel, _)| rel.clone()).collect();
    let mut resolved: HashSet<String> = HashSet::new();
    let mut pending = mem::take(symlinks);
    let mut ordered = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let before = pending.len();
        let mut next = Vec::new();
        for (rel, target) in pending {
            let blocked = resolve_relative_link_key(&rel, target)
                .as_deref()
                .is_some_and(|key| has_unresolved_target_prefix(key, &all, &resolved));
            if blocked {
                next.push((rel, target));
            } else {
                resolved.insert(rel.clone());
                ordered.push((rel, target));
            }
        }
        if next.len() == before {
            ordered.extend(next);
            break;
        }
        pending = next;
    }
    *symlinks = ordered;
}

#[cfg(any(windows, test))]
fn has_unresolved_target_prefix(
    key: &str,
    all: &HashSet<String>,
    resolved: &HashSet<String>,
) -> bool {
    let mut cursor = key;
    loop {
        if all.contains(cursor) && !resolved.contains(cursor) {
            return true;
        }
        let Some((prefix, _)) = cursor.rsplit_once('/') else {
            return false;
        };
        cursor = prefix;
    }
}

#[cfg(any(windows, test))]
fn resolve_relative_link_key(rel: &str, target: &str) -> Option<String> {
    if target.starts_with('/') || target.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = rel
        .rsplit_once('/')
        .map_or(Vec::new(), |(parent, _)| parent.split('/').collect());
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn set_tree_subdirs_readonly(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read tree dir {}", dir.display()))? {
        let entry = entry?;
        #[cfg(windows)]
        let is_real_dir = {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            !is_symlink_or_reparse(&meta) && meta.is_dir()
        };
        #[cfg(not(windows))]
        let is_real_dir = {
            let file_type = entry.file_type()?;
            !file_type.is_symlink() && file_type.is_dir()
        };
        if is_real_dir {
            set_tree_dirs_readonly(&entry.path())?;
        }
    }
    Ok(())
}

fn set_tree_dirs_readonly(dir: &Path) -> Result<()> {
    set_tree_subdirs_readonly(dir)?;
    set_readonly_mode(dir, true)
}
