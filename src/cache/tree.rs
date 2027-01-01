use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use tempfile::tempdir_in;

use parking_lot::Mutex;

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
use crate::fs_util::validate_tree_symlink;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;
use crate::model::validate_manifest_symlinks;

struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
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
        let staging_path = tempdir_in(&self.trees_root)?.keep();
        let mut staging_guard = StagingDirGuard(Some(staging_path.clone()));
        let mut seen = HashSet::new();
        for entry in manifest.entries.iter() {
            let rel = normalize_rel_path(&entry.rel_path)?;
            if seen.contains(&rel) {
                bail!("duplicate entry '{rel}' in tree manifest");
            }
            self.populate_tree_entry(&staging_path, &rel, entry)?;
            seen.insert(rel);
        }
        set_tree_subdirs_readonly(&staging_path)?;
        // Keep the top-level staging dir writable until after rename on macOS: APFS rejects
        // renaming a 0555 directory with EACCES because BSD rename updates its `..` entry.
        #[cfg(not(target_os = "macos"))]
        set_readonly_mode(&staging_path, true)?;
        match fs::rename(&staging_path, &target_dir) {
            Ok(()) => {
                staging_guard.disarm();
                #[cfg(target_os = "macos")]
                set_readonly_mode(&target_dir, true)?;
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

    fn populate_tree_entry(&self, root: &Path, rel: &str, entry: &TreeEntry) -> Result<()> {
        let dest = check_no_symlinks(root, rel)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(target) = &entry.symlink_target {
            validate_tree_symlink(rel, target)?;
            create_symlink(target, &dest)?;
            return Ok(());
        }
        let Some((verified, meta)) = self.verified_blob_with_meta(&entry.digest.sha256)? else {
            bail!(
                "missing CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        };
        if meta.len() != entry.digest.size_bytes {
            self.remove_verified_stamp(&verified);
            remove_if_exists(&verified)?;
            bail!(
                "invalid CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        let link_source =
            self.materialize_source_path(&entry.digest.sha256, &verified, entry.executable)?;
        if fs::hard_link(&link_source, &dest).is_ok() {
            return Ok(());
        }
        let _exec_guard = entry.executable.then(lock_exec_write);
        let mut reader = File::open(&verified)?;
        let mut writer = File::create(&dest)?;
        let (actual_hash, actual_size) = copy_and_hash(&mut reader, &mut writer)?;
        drop(writer);
        if actual_hash != entry.digest.sha256 || actual_size != entry.digest.size_bytes {
            let _ = remove_if_exists(&dest);
            self.remove_verified_stamp(&verified);
            let _ = remove_if_exists(&verified);
            bail!(
                "corrupt CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        set_readonly_mode(&dest, entry.executable)
    }
}

fn set_tree_subdirs_readonly(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read tree dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            set_tree_dirs_readonly(&path)?;
        }
    }
    Ok(())
}

fn set_tree_dirs_readonly(dir: &Path) -> Result<()> {
    set_tree_subdirs_readonly(dir)?;
    set_readonly_mode(dir, true)
}
