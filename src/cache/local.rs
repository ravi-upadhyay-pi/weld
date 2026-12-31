use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use sha2::Digest as Sha2Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;
use tempfile::PathPersistError;
use tempfile::tempdir_in;

use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::hex_encode;
use crate::fs_util::is_executable;
use crate::fs_util::link_or_copy_file;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::model::ActionResultValue;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

const COPY_CHUNK_BYTES: usize = 64 * 1024;
const MAX_SYMLINK_HOPS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlobStamp {
    size: u64,
    mtime: Option<SystemTime>,
    dev_ino: (u64, u64),
    executable: bool,
}

impl BlobStamp {
    fn from_meta(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let dev_ino = (meta.dev(), meta.ino());
        #[cfg(not(unix))]
        let dev_ino = (0, 0);
        Self {
            size: meta.len(),
            mtime: meta.modified().ok(),
            dev_ino,
            executable: is_executable(meta),
        }
    }
}

/// Local content-addressed blob store, immutable `TreeCache`, action cache, and download cache.
pub struct LocalCache {
    cas_root: PathBuf,
    exec_cas_root: PathBuf,
    tmp_dir: PathBuf,
    trees_root: PathBuf,
    ac_root: PathBuf,
    download_cache_dir: Option<PathBuf>,
    verified_blobs: DashMap<PathBuf, BlobStamp>,
}

impl LocalCache {
    /// Opens or creates the local cache hierarchy under `state_dir`.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let cas_root = state_dir.join("cas").join("sha256");
        let exec_cas_root = state_dir.join("cas").join("exec");
        let tmp_dir = state_dir.join("cas").join("tmp");
        let trees_root = state_dir.join("trees");
        let ac_root = state_dir.join("ac").join("sha256");
        for dir in [&cas_root, &exec_cas_root, &tmp_dir, &trees_root, &ac_root] {
            fs::create_dir_all(dir)
                .with_context(|| format!("create cache dir {}", dir.display()))?;
        }
        Ok(Self {
            cas_root,
            exec_cas_root,
            tmp_dir,
            trees_root,
            ac_root,
            download_cache_dir: default_download_cache_dir(),
            verified_blobs: DashMap::new(),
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
        self.verify_blob_at(path, sha256, false)
    }

    fn verify_blob_at(
        &self,
        path: PathBuf,
        sha256: &str,
        require_exec: bool,
    ) -> Result<Option<PathBuf>> {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            self.verified_blobs.remove(&path);
            return Ok(None);
        };
        if !meta.is_file() {
            self.verified_blobs.remove(&path);
            if meta.file_type().is_symlink() {
                remove_if_exists(&path)?;
            }
            return Ok(None);
        }
        let stamp = BlobStamp::from_meta(&meta);
        if require_exec && !stamp.executable {
            self.verified_blobs.remove(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        if self.verified_blobs.get(&path).is_some_and(|s| *s == stamp) {
            return Ok(Some(path));
        }
        let Ok((actual_hash, _)) = sha256_file(&path) else {
            self.verified_blobs.remove(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if actual_hash != sha256 {
            self.verified_blobs.remove(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        self.verified_blobs.insert(path.clone(), stamp);
        Ok(Some(path))
    }

    fn record_verified_blob(&self, path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_file()
        {
            self.verified_blobs
                .insert(path.to_path_buf(), BlobStamp::from_meta(&meta));
        }
    }

    fn exec_blob_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self.exec_cas_root.join(&sha256[..2]).join(sha256))
    }

    fn ensure_exec_blob(&self, sha256: &str, ro_blob: &Path) -> Result<PathBuf> {
        let exec_path = self.exec_blob_path(sha256)?;
        if let Some(existing) = self.verify_blob_at(exec_path.clone(), sha256, true)? {
            return Ok(existing);
        }
        let parent = exec_path
            .parent()
            .ok_or_else(|| anyhow!("exec CAS blob has no parent: {}", exec_path.display()))?;
        fs::create_dir_all(parent)?;
        let _exec_guard = lock_exec_write();
        if let Some(existing) = self.verify_blob_at(exec_path.clone(), sha256, true)? {
            return Ok(existing);
        }
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let mut reader = File::open(ro_blob)
            .with_context(|| format!("open {} for exec CAS materialization", ro_blob.display()))?;
        io::copy(&mut reader, tmp.as_file_mut())
            .with_context(|| format!("copy {} to exec CAS", ro_blob.display()))?;
        set_readonly_mode(tmp.path(), true)?;
        persist_cas_blob(tmp, &exec_path)?;
        self.record_verified_blob(&exec_path);
        Ok(exec_path)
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
        persist_cas_blob(tmp, &dest)?;
        self.record_verified_blob(&dest);
        Ok(Digest { sha256, size_bytes })
    }

    /// Streams `src_path` into a read-only CAS blob in a single read-and-hash pass.
    pub fn put_file(&self, src_path: &Path) -> Result<Digest> {
        let mut reader = File::open(src_path)
            .with_context(|| format!("open {} for CAS ingest", src_path.display()))?;
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (sha256, size_bytes) = copy_and_hash(&mut reader, tmp.as_file_mut())
            .with_context(|| format!("hash and copy {}", src_path.display()))?;
        if self.verified_blob_path(&sha256)?.is_some() {
            return Ok(Digest { sha256, size_bytes });
        }
        let dest = self.blob_path(&sha256)?;
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("CAS blob has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        set_readonly_mode(tmp.path(), false)?;
        persist_cas_blob(tmp, &dest)?;
        self.record_verified_blob(&dest);
        Ok(Digest { sha256, size_bytes })
    }

    /// Reads and verifies a CAS blob into memory in a single pass.
    pub fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(&digest.sha256)?;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            if meta.file_type().is_symlink() {
                remove_if_exists(&path)?;
            }
            return Ok(None);
        }
        let Ok(bytes) = fs::read(&path) else {
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if bytes.len() as u64 != digest.size_bytes || sha256_bytes(&bytes) != digest.sha256 {
            remove_if_exists(&path)?;
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Materializes a verified CAS blob to `dest` via hardlink (using `cas/exec` for executables).
    pub fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        let Some(blob_path) = self.verified_blob_path(&digest.sha256)? else {
            return Ok(false);
        };
        if fs::metadata(&blob_path)?.len() != digest.size_bytes {
            remove_if_exists(&blob_path)?;
            return Ok(false);
        }
        let source_path = if executable {
            self.ensure_exec_blob(&digest.sha256, &blob_path)?
        } else {
            blob_path
        };
        link_or_copy_file(&source_path, dest, executable)?;
        Ok(true)
    }

    /// Returns the already-materialized immutable tree directory when present on disk.
    pub fn existing_tree_dir(&self, tree_sha256: &str) -> Result<Option<PathBuf>> {
        validate_sha256(tree_sha256)?;
        let target_dir = self.trees_root.join(tree_sha256);
        Ok(target_dir.is_dir().then_some(target_dir))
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
        if target_dir.is_dir() {
            let _ = remove_if_exists(&staging_path);
            return Ok(target_dir);
        }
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
        let digest = self.put_file(&path)?;
        if digest.sha256 != sha256 || expected_size.is_some_and(|want| want != digest.size_bytes) {
            let _ = remove_if_exists(&path);
            return Ok(None);
        }
        Ok(Some(digest))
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
            remove_if_exists(&blob_path)?;
            bail!(
                "invalid CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        if !entry.executable {
            let Some(verified) = self.verified_blob_path(&entry.digest.sha256)? else {
                bail!(
                    "missing CAS blob '{}' for tree entry '{rel}'",
                    entry.digest.sha256
                );
            };
            if fs::hard_link(&verified, &dest).is_ok() {
                return Ok(());
            }
        }
        let mut reader = File::open(&blob_path)?;
        let mut writer = File::create(&dest)?;
        let (actual_hash, actual_size) = copy_and_hash(&mut reader, &mut writer)?;
        if actual_hash != entry.digest.sha256 || actual_size != entry.digest.size_bytes {
            let _ = remove_if_exists(&dest);
            let _ = remove_if_exists(&blob_path);
            bail!(
                "corrupt CAS blob '{}' for tree entry '{rel}'",
                entry.digest.sha256
            );
        }
        set_readonly_mode(&dest, entry.executable)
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

/// Validates that `sha256` is a 64-character lowercase hexadecimal string.
pub(crate) fn validate_sha256(sha256: &str) -> Result<()> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        bail!("invalid sha256 digest '{sha256}'");
    }
    Ok(())
}

/// Ensures a symlink inside an immutable tree stays relative and cannot escape the tree root.
pub(crate) fn validate_tree_symlink(entry_rel: &str, target: &str) -> Result<()> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains('\0')
    {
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

/// Validates every symlink and chained symlink traversal inside a directory manifest.
pub(crate) fn validate_manifest_symlinks(entries: &[TreeEntry]) -> Result<()> {
    let mut symlinks = BTreeMap::new();
    for entry in entries {
        if let Some(target) = &entry.symlink_target {
            let rel = normalize_rel_path(&entry.rel_path)?;
            validate_tree_symlink(&rel, target)?;
            symlinks.insert(rel, target.clone());
        }
    }
    validate_symlink_map(&symlinks)
}

/// Validates chained symlink paths from `(entry_rel, target)` pairs without constructing `TreeEntry`s.
pub(crate) fn validate_symlink_map(symlinks: &BTreeMap<String, String>) -> Result<()> {
    for (entry_rel, target) in symlinks {
        let mut current: Vec<String> = entry_rel
            .rsplit_once('/')
            .map_or(Vec::new(), |(parent, _)| {
                parent.split('/').map(ToString::to_string).collect()
            });
        let mut remaining: VecDeque<String> = target.split('/').map(ToString::to_string).collect();
        let mut hops = 0usize;
        while let Some(segment) = remaining.pop_front() {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                if current.pop().is_none() {
                    bail!("chained symlink '{entry_rel}' -> '{target}' escapes directory root");
                }
                continue;
            }
            current.push(segment);
            let candidate = current.join("/");
            if let Some(next_target) = symlinks.get(&candidate) {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    bail!("symlink cycle or excessive chain depth at '{entry_rel}'");
                }
                validate_tree_symlink(&candidate, next_target)?;
                current.pop();
                for part in next_target.split('/').rev() {
                    remaining.push_front(part.to_string());
                }
            }
        }
    }
    Ok(())
}

fn copy_and_hash(reader: &mut impl Read, writer: &mut impl Write) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; COPY_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok((hex_encode(&hasher.finalize()), total));
        }
        hasher.update(&buffer[..count]);
        writer.write_all(&buffer[..count])?;
        total += count as u64;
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

fn persist_cas_blob(tmp: NamedTempFile, dest: &Path) -> Result<()> {
    // Close the writable descriptor before linking into CAS so execve never observes ETXTBSY.
    match tmp.into_temp_path().persist_noclobber(dest) {
        Ok(()) => Ok(()),
        Err(PathPersistError { error, .. }) if error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(())
        }
        Err(err) => Err(anyhow!(
            "persist CAS blob {}: {}",
            dest.display(),
            err.error
        )),
    }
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
