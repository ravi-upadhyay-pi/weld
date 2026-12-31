use std::env;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::NamedTempFile;
use tempfile::tempdir_in;

use crate::fs_util::is_executable;
use crate::fs_util::link_or_copy_file;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

/// Local content-addressed blob store, immutable `TreeCache`, action cache, and download cache.
pub struct LocalCache {
    cas_root: PathBuf,
    tmp_dir: PathBuf,
    trees_root: PathBuf,
    ac_root: PathBuf,
    download_cache_dir: Option<PathBuf>,
}

impl LocalCache {
    /// Opens or creates the local cache hierarchy under `state_dir`.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let cas_root = state_dir.join("cas").join("sha256");
        let tmp_dir = state_dir.join("cas").join("tmp");
        let trees_root = state_dir.join("trees");
        let ac_root = state_dir.join("ac").join("sha256");
        for dir in [&cas_root, &tmp_dir, &trees_root, &ac_root] {
            fs::create_dir_all(dir)
                .with_context(|| format!("create cache dir {}", dir.display()))?;
        }
        Ok(Self {
            cas_root,
            tmp_dir,
            trees_root,
            ac_root,
            download_cache_dir: default_download_cache_dir(),
        })
    }

    /// Overrides the cross-repo download cache directory (primarily for tests).
    pub fn with_download_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.download_cache_dir = dir;
        self
    }

    /// Returns the canonical path of an existing verified CAS blob, if present.
    pub fn verified_blob_path(&self, sha256: &str) -> Result<Option<PathBuf>> {
        let path = self.blob_path(sha256)?;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            if meta.file_type().is_symlink() {
                remove_if_exists(&path)?;
            }
            return Ok(None);
        }
        let Ok((actual_hash, _)) = sha256_file(&path) else {
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if actual_hash != sha256 {
            remove_if_exists(&path)?;
            return Ok(None);
        }
        Ok(Some(path))
    }

    /// Returns the expected on-disk path for `sha256` without verifying contents.
    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self.cas_root.join(&sha256[..2]).join(sha256))
    }

    /// Returns true if a verified blob with `digest.sha256` and matching size exists locally.
    pub fn contains_blob(&self, digest: &Digest) -> Result<bool> {
        let Some(path) = self.verified_blob_path(&digest.sha256)? else {
            return Ok(false);
        };
        Ok(fs::metadata(path)?.len() == digest.size_bytes)
    }

    /// Stores `bytes` as a read-only CAS blob without per-blob `fsync`.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<Digest> {
        let sha256 = sha256_bytes(bytes);
        let size_bytes = bytes.len() as u64;
        if self.verified_blob_path(&sha256)?.is_some() {
            return Ok(Digest { sha256, size_bytes });
        }
        let dest = self.blob_path(&sha256)?;
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("CAS blob has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        tmp.write_all(bytes)?;
        set_readonly_mode(tmp.path(), false)?;
        tmp.persist(&dest)
            .map_err(|err| anyhow!("persist CAS blob {}: {}", dest.display(), err.error))?;
        Ok(Digest { sha256, size_bytes })
    }

    /// Streams `src_path` into a read-only CAS blob without buffering the entire file in memory.
    pub fn put_file(&self, src_path: &Path) -> Result<Digest> {
        let (sha256, size_bytes) = sha256_file(src_path)?;
        if self.verified_blob_path(&sha256)?.is_some() {
            return Ok(Digest { sha256, size_bytes });
        }
        let dest = self.blob_path(&sha256)?;
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("CAS blob has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        let mut reader = File::open(src_path)
            .with_context(|| format!("open {} for CAS ingest", src_path.display()))?;
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        io::copy(&mut reader, &mut tmp)?;
        set_readonly_mode(tmp.path(), false)?;
        tmp.persist(&dest)
            .map_err(|err| anyhow!("persist CAS blob {}: {}", dest.display(), err.error))?;
        Ok(Digest { sha256, size_bytes })
    }

    /// Reads and verifies a CAS blob into memory.
    pub fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let Some(path) = self.verified_blob_path(&digest.sha256)? else {
            return Ok(None);
        };
        let bytes = fs::read(&path).with_context(|| format!("read CAS blob {}", path.display()))?;
        if bytes.len() as u64 != digest.size_bytes {
            remove_if_exists(&path)?;
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Materializes a verified CAS blob to `dest` via hardlink (or copy when modes differ).
    pub fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        let Some(blob_path) = self.verified_blob_path(&digest.sha256)? else {
            return Ok(false);
        };
        if fs::metadata(&blob_path)?.len() != digest.size_bytes {
            remove_if_exists(&blob_path)?;
            return Ok(false);
        }
        link_or_copy_file(&blob_path, dest, executable)?;
        Ok(true)
    }

    /// Materializes `manifest` once into an immutable directory under `state_dir/trees/<digest>`.
    pub fn materialize_tree(&self, manifest: &TreeManifest) -> Result<PathBuf> {
        validate_sha256(&manifest.tree_digest.sha256)?;
        let target_dir = self.trees_root.join(&manifest.tree_digest.sha256);
        if target_dir.is_dir() {
            return Ok(target_dir);
        }
        let staging = tempdir_in(&self.trees_root)?;
        for entry in &manifest.entries {
            self.populate_tree_entry(staging.path(), entry)?;
        }
        let staging_path = staging.keep();
        match fs::rename(&staging_path, &target_dir) {
            Ok(()) => Ok(target_dir),
            Err(err) => {
                let _ = remove_if_exists(&staging_path);
                if target_dir.is_dir() {
                    return Ok(target_dir);
                }
                Err(err).with_context(|| format!("install tree {}", target_dir.display()))
            }
        }
    }

    /// Loads a local action cache entry keyed strictly by `action_digest.sha256`.
    pub fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        let path = self.ac_path(&action_digest.sha256)?;
        let Ok(bytes) = fs::read(&path) else {
            return Ok(None);
        };
        let Ok(result) = serde_json::from_slice::<ActionResultValue>(&bytes) else {
            let _ = remove_if_exists(&path);
            return Ok(None);
        };
        Ok(Some(result))
    }

    /// Stores a local action cache entry keyed strictly by `action_digest.sha256`.
    pub fn put_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
    ) -> Result<()> {
        let path = self.ac_path(&action_digest.sha256)?;
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("AC entry has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)?;
        let bytes = serde_json::to_vec(result)?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(&bytes)?;
        tmp.persist(&path)
            .map_err(|err| anyhow!("persist AC entry {}: {}", path.display(), err.error))?;
        Ok(())
    }

    /// Returns true if every file blob referenced by `result` is present and valid locally.
    pub fn contains_all_outputs(&self, result: &ActionResultValue) -> Result<bool> {
        for value in result.outputs.values() {
            match value {
                ArtifactValue::File { digest, .. } => {
                    if !self.contains_blob(digest)? {
                        return Ok(false);
                    }
                }
                ArtifactValue::Directory { manifest } => {
                    for entry in &manifest.entries {
                        if entry.symlink_target.is_none() && !self.contains_blob(&entry.digest)? {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// Checks the shared download cache for `sha256` and ingests matching bytes into local CAS.
    pub fn ingest_from_download_cache(
        &self,
        sha256: &str,
        expected_size: Option<u64>,
    ) -> Result<Option<Digest>> {
        validate_sha256(sha256)?;
        let Some(cache_dir) = &self.download_cache_dir else {
            return Ok(None);
        };
        let path = cache_dir.join(sha256);
        if !path.is_file() {
            return Ok(None);
        }
        let (actual_hash, size_bytes) = sha256_file(&path)?;
        if actual_hash != sha256 || expected_size.is_some_and(|want| want != size_bytes) {
            let _ = remove_if_exists(&path);
            return Ok(None);
        }
        Ok(Some(self.put_file(&path)?))
    }

    /// Saves a verified downloaded file into the shared download cache.
    pub fn save_to_download_cache(&self, sha256: &str, src_path: &Path) -> Result<()> {
        validate_sha256(sha256)?;
        let Some(cache_dir) = &self.download_cache_dir else {
            return Ok(());
        };
        fs::create_dir_all(cache_dir)?;
        let dest = cache_dir.join(sha256);
        if dest.is_file() {
            return Ok(());
        }
        let mut reader = File::open(src_path)?;
        let mut tmp = NamedTempFile::new_in(cache_dir)?;
        io::copy(&mut reader, &mut tmp)?;
        set_readonly_mode(tmp.path(), false)?;
        let _ = tmp.persist(&dest);
        Ok(())
    }

    fn populate_tree_entry(&self, root: &Path, entry: &TreeEntry) -> Result<()> {
        let rel = normalize_rel_path(&entry.rel_path)?;
        let dest = root.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(target) = &entry.symlink_target {
            validate_tree_symlink(&rel, target)?;
            create_symlink(target, &dest)?;
            return Ok(());
        }
        let Some(blob_path) = self.verified_blob_path(&entry.digest.sha256)? else {
            bail!(
                "missing CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        };
        if !entry.executable && fs::hard_link(&blob_path, &dest).is_ok() {
            return Ok(());
        }
        let mut reader = File::open(&blob_path)?;
        let mut writer = File::create(&dest)?;
        io::copy(&mut reader, &mut writer)?;
        set_readonly_mode(&dest, entry.executable)?;
        Ok(())
    }

    fn ac_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self
            .ac_root
            .join(&sha256[..2])
            .join(format!("{sha256}.json")))
    }
}

/// Checks whether `path` already exists as a regular file with matching SHA-256 and executable bit.
pub fn file_matches(path: &Path, expected_sha256: &str, expected_exec: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || is_executable(&meta) != expected_exec {
        return false;
    }
    sha256_file(path).is_ok_and(|(actual, _)| actual == expected_sha256)
}

/// Validates that `sha256` is a 64-character lowercase/ASCII hex string.
pub(crate) fn validate_sha256(sha256: &str) -> Result<()> {
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid sha256 digest '{sha256}'");
    }
    Ok(())
}

/// Ensures a symlink inside an immutable tree stays relative and cannot escape the tree root.
pub(crate) fn validate_tree_symlink(entry_rel: &str, target: &str) -> Result<()> {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        bail!("unsafe symlink target '{target}' at '{entry_rel}'");
    }
    let mut depth: isize = entry_rel
        .rsplit_once('/')
        .map_or(0, |(parent, _)| parent.split('/').count() as isize);
    for component in Path::new(target).components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    bail!("symlink target '{target}' at '{entry_rel}' escapes directory root");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("absolute symlink target '{target}' rejected at '{entry_rel}'");
            }
        }
    }
    Ok(())
}

fn default_download_cache_dir() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("WELD_DOWNLOAD_CACHE")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(xdg) = env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("weld/downloads"));
    }
    env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".cache/weld/downloads"))
}

#[cfg(unix)]
fn create_symlink(target: &str, dest: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    symlink(target, dest).with_context(|| format!("symlink {} -> {target}", dest.display()))
}

#[cfg(not(unix))]
fn create_symlink(_target: &str, dest: &Path) -> Result<()> {
    bail!(
        "symlinks are unsupported on this platform: {}",
        dest.display()
    )
}
