use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::tempdir_in;

use crate::cache::local::LocalCache;
use crate::cache::local::copy_and_hash;
use crate::cache::local::validate_manifest_symlinks;
use crate::cache::local::validate_sha256;
use crate::cache::local::validate_tree_symlink;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

impl LocalCache {
    /// Returns the already-materialized immutable tree directory when present on disk.
    pub fn existing_tree_dir(&self, tree_sha256: &str) -> Result<Option<PathBuf>> {
        validate_sha256(tree_sha256)?;
        let target_dir = self.trees_root.join(tree_sha256);
        let Ok(meta) = fs::symlink_metadata(&target_dir) else {
            return Ok(None);
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            remove_if_exists(&target_dir)?;
            return Ok(None);
        }
        #[cfg(unix)]
        if (meta.permissions().mode() & 0o222) != 0 {
            remove_if_exists(&target_dir)?;
            return Ok(None);
        }
        Ok(Some(target_dir))
    }

    /// Materializes `manifest` once into an immutable directory under `state_dir/trees/<digest>`.
    pub fn materialize_tree(&self, manifest: &TreeManifest) -> Result<PathBuf> {
        if let Some(target_dir) = self.existing_tree_dir(&manifest.tree_digest.sha256)? {
            return Ok(target_dir);
        }
        let target_dir = self.trees_root.join(&manifest.tree_digest.sha256);
        validate_manifest_symlinks(&manifest.entries)?;
        let staging = tempdir_in(&self.trees_root)?;
        let mut seen = BTreeSet::new();
        for entry in manifest.entries.iter() {
            let rel = normalize_rel_path(&entry.rel_path)?;
            if !seen.insert(rel.clone()) {
                bail!("duplicate entry '{rel}' in tree manifest");
            }
            self.populate_tree_entry(staging.path(), &rel, entry)?;
        }
        let staging_path = staging.keep();
        set_tree_dirs_readonly(&staging_path)?;
        if let Some(existing) = self.existing_tree_dir(&manifest.tree_digest.sha256)? {
            let _ = remove_if_exists(&staging_path);
            return Ok(existing);
        }
        match fs::rename(&staging_path, &target_dir) {
            Ok(()) => Ok(target_dir),
            Err(err) => {
                let _ = remove_if_exists(&staging_path);
                if let Some(existing) = self.existing_tree_dir(&manifest.tree_digest.sha256)? {
                    return Ok(existing);
                }
                Err(err).with_context(|| format!("install tree {}", target_dir.display()))
            }
        }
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
        let blob_path = self.blob_path(&entry.digest.sha256)?;
        let meta = fs::symlink_metadata(&blob_path).map_err(|_| {
            anyhow!(
                "missing CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            )
        })?;
        if !meta.is_file() || meta.len() != entry.digest.size_bytes {
            self.remove_verified_stamp(&blob_path);
            remove_if_exists(&blob_path)?;
            bail!(
                "invalid CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        let Some(verified) = self.verified_blob_path(&entry.digest.sha256)? else {
            bail!(
                "missing CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        };
        let link_source =
            self.materialize_source_path(&entry.digest.sha256, &verified, entry.executable)?;
        #[cfg(unix)]
        let can_hardlink = true;
        #[cfg(not(unix))]
        let can_hardlink = !entry.executable;
        if can_hardlink && fs::hard_link(&link_source, &dest).is_ok() {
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

fn set_tree_dirs_readonly(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read tree dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            set_tree_dirs_readonly(&path)?;
        }
    }
    set_readonly_mode(dir, true)
}
