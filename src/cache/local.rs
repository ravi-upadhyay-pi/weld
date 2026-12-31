use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as Sha2Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;
use tempfile::PathPersistError;
use tempfile::tempdir_in;

use crate::fs_util::atomic_write_bytes;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::create_symlink;
use crate::fs_util::hex_encode;
use crate::fs_util::is_executable;
use crate::fs_util::is_same_inode_and_mode;
use crate::fs_util::link_or_copy_file;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::FileObservation;
use crate::model::Stats;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

const COPY_CHUNK_BYTES: usize = 64 * 1024;
const MAX_SYMLINK_HOPS: usize = 40;
const STAMP_CACHE_VERSION: u32 = 1;
const STAMP_CACHE_FILE: &str = "verified_stamps.bin";
const AC_CACHE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
enum CachedArtifactValue {
    File { digest: Digest, executable: bool },
    Directory { tree_digest: Digest },
}

#[derive(Serialize, Deserialize)]
struct ActionCacheEntry {
    version: u32,
    action_digest: String,
    duration_ms: u64,
    outputs: BTreeMap<String, CachedArtifactValue>,
    tree_manifests: BTreeMap<String, TreeManifest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct BlobStamp {
    size: u64,
    mtime: Option<SystemTime>,
    #[cfg(unix)]
    ctime: (i64, i64),
    dev_ino: (u64, u64),
    executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HostFileStamp {
    stamp: BlobStamp,
    sha256: String,
    executable: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedStamps {
    version: u32,
    entries: Vec<(String, BlobStamp)>,
    host_entries: Vec<(String, HostFileStamp)>,
}

impl BlobStamp {
    fn from_meta(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let dev_ino = (meta.dev(), meta.ino());
        #[cfg(unix)]
        let ctime = (meta.ctime(), meta.ctime_nsec());
        #[cfg(not(unix))]
        let dev_ino = (0, 0);
        Self {
            size: meta.len(),
            mtime: meta.modified().ok(),
            #[cfg(unix)]
            ctime,
            dev_ino,
            executable: is_executable(meta),
        }
    }
}

/// Local content-addressed blob store, immutable `TreeCache`, action cache, and download cache.
pub struct LocalCache {
    cas_dir: PathBuf,
    cas_root: PathBuf,
    #[cfg(unix)]
    exec_cas_root: PathBuf,
    tmp_dir: PathBuf,
    trees_root: PathBuf,
    ac_root: PathBuf,
    stamps_path: PathBuf,
    download_cache_dir: Option<PathBuf>,
    verified_blobs: DashMap<PathBuf, BlobStamp>,
    host_stamps: DashMap<String, HostFileStamp>,
    stamps_dirty: AtomicBool,
    force_verify: bool,
}

impl LocalCache {
    /// Opens or creates the local cache hierarchy under `state_dir`.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let cas_dir = state_dir.join("cas");
        let cas_root = cas_dir.join("sha256");
        #[cfg(unix)]
        let exec_cas_root = cas_dir.join("exec");
        let tmp_dir = cas_dir.join("tmp");
        let trees_root = state_dir.join("trees");
        let ac_root = state_dir.join("ac").join("sha256");
        for dir in [
            &cas_root,
            #[cfg(unix)]
            &exec_cas_root,
            &tmp_dir,
            &trees_root,
            &ac_root,
        ] {
            fs::create_dir_all(dir)
                .with_context(|| format!("create cache dir {}", dir.display()))?;
        }
        let stamps_path = cas_dir.join(STAMP_CACHE_FILE);
        let force_verify = env::var_os("WELD_VERIFY_CAS").is_some_and(|val| val == "1");
        let (verified_blobs, host_stamps) = if force_verify {
            (DashMap::new(), DashMap::new())
        } else {
            load_verified_stamps(&cas_dir, &stamps_path)
        };
        Ok(Self {
            cas_dir,
            cas_root,
            #[cfg(unix)]
            exec_cas_root,
            tmp_dir,
            trees_root,
            ac_root,
            stamps_path,
            download_cache_dir: default_download_cache_dir(),
            verified_blobs,
            host_stamps,
            stamps_dirty: AtomicBool::new(false),
            force_verify,
        })
    }

    /// Overrides whether CAS and host reads bypass the stat-backed verification cache (primarily for tests).
    pub fn with_force_verify(mut self, force_verify: bool) -> Self {
        self.force_verify = force_verify;
        if force_verify {
            self.verified_blobs.clear();
            self.host_stamps.clear();
        }
        self
    }

    /// Atomically persists newly verified CAS and host file stamps when modified.
    pub fn flush_stamps(&self) -> Result<()> {
        if !self.stamps_dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let mut entries = Vec::with_capacity(self.verified_blobs.len());
        for entry in self.verified_blobs.iter() {
            if let Ok(rel) = entry.key().strip_prefix(&self.cas_dir) {
                entries.push((rel.to_string_lossy().replace('\\', "/"), *entry.value()));
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut host_entries: Vec<(String, HostFileStamp)> = self
            .host_stamps
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        host_entries.sort_by(|left, right| left.0.cmp(&right.0));
        let payload = postcard::to_allocvec(&PersistedStamps {
            version: STAMP_CACHE_VERSION,
            entries,
            host_entries,
        })
        .context("serialize CAS stamp cache")?;
        if let Err(err) = atomic_write_bytes(&self.stamps_path, &payload, false) {
            self.stamps_dirty.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }

    /// Observes a host file by following symlinks, reusing persisted stat stamps when unchanged.
    pub fn observe_host_file(&self, path: &str, stats: &mut Stats) -> Result<FileObservation> {
        let Ok(meta) = fs::metadata(path) else {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Missing);
        };
        if meta.is_dir() {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Directory);
        }
        if !meta.is_file() {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Missing);
        }
        let stamp = BlobStamp::from_meta(&meta);
        if !self.force_verify
            && stamp.mtime.is_some()
            && let Some(cached) = self.host_stamps.get(path)
            && cached.stamp == stamp
        {
            return Ok(FileObservation::File {
                sha256: cached.sha256.clone(),
                executable: cached.executable,
            });
        }
        let (sha256, _size) = sha256_file(Path::new(path))?;
        stats.files_hashed += 1;
        let executable = is_executable(&meta);
        self.host_stamps.insert(
            path.to_string(),
            HostFileStamp {
                stamp,
                sha256: sha256.clone(),
                executable,
            },
        );
        self.stamps_dirty.store(true, Ordering::Release);
        Ok(FileObservation::File { sha256, executable })
    }

    fn remove_host_stamp(&self, path: &str) {
        if self.host_stamps.remove(path).is_some() {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(crate) fn verified_stamp_count(&self) -> usize {
        self.verified_blobs.len()
    }

    /// Overrides the cross-repo download cache directory (primarily for tests).
    pub fn with_download_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.download_cache_dir = dir;
        self
    }

    /// Returns the canonical path of an existing verified CAS blob, if present.
    pub fn verified_blob_path(&self, sha256: &str) -> Result<Option<PathBuf>> {
        Ok(self.verified_blob_with_meta(sha256)?.map(|(path, _)| path))
    }

    /// Returns the canonical path and metadata of an existing verified CAS blob in a single `stat`.
    pub fn verified_blob_with_meta(&self, sha256: &str) -> Result<Option<(PathBuf, Metadata)>> {
        let path = self.blob_path(sha256)?;
        self.verify_blob_at(
            path,
            sha256,
            #[cfg(unix)]
            false,
        )
    }

    fn verify_blob_at(
        &self,
        path: PathBuf,
        sha256: &str,
        #[cfg(unix)] require_exec: bool,
    ) -> Result<Option<(PathBuf, Metadata)>> {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            self.remove_verified_stamp(&path);
            return Ok(None);
        };
        if !meta.is_file() {
            self.remove_verified_stamp(&path);
            if meta.file_type().is_symlink() {
                remove_if_exists(&path)?;
            }
            return Ok(None);
        }
        let stamp = BlobStamp::from_meta(&meta);
        #[cfg(unix)]
        if require_exec && !stamp.executable {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        if !self.force_verify
            && stamp.mtime.is_some()
            && self.verified_blobs.get(&path).is_some_and(|s| *s == stamp)
        {
            return Ok(Some((path, meta)));
        }
        let Ok((actual_hash, _)) = sha256_file(&path) else {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if actual_hash != sha256 {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        self.insert_verified_stamp(path.clone(), stamp);
        Ok(Some((path, meta)))
    }

    fn insert_verified_stamp(&self, path: PathBuf, stamp: BlobStamp) {
        self.verified_blobs.insert(path, stamp);
        self.stamps_dirty.store(true, Ordering::Release);
    }

    fn remove_verified_stamp(&self, path: &Path) {
        if self.verified_blobs.remove(path).is_some() {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    #[cfg(not(unix))]
    fn record_verified_blob(&self, path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_file()
        {
            self.insert_verified_stamp(path.to_path_buf(), BlobStamp::from_meta(&meta));
        }
    }

    fn install_or_verify_blob(
        &self,
        tmp: NamedTempFile,
        dest: &Path,
        sha256: &str,
        executable: bool,
        #[cfg(unix)] require_exec: bool,
    ) -> Result<bool> {
        #[cfg(unix)]
        set_readonly_mode(tmp.path(), executable)?;
        #[cfg(unix)]
        let pre_stamp = tmp
            .as_file()
            .metadata()
            .ok()
            .map(|meta| BlobStamp::from_meta(&meta));
        if persist_cas_blob(tmp, dest, executable)? {
            // Re-stat after link/unlink so multigrain ctime updates on Linux >= 6.13 and APFS do not miss.
            #[cfg(unix)]
            if let Some(pre) = pre_stamp
                && let Ok(post_meta) = fs::symlink_metadata(dest)
                && post_meta.is_file()
            {
                let post = BlobStamp::from_meta(&post_meta);
                if post.dev_ino == pre.dev_ino
                    && post.size == pre.size
                    && post.mtime == pre.mtime
                    && post.executable == pre.executable
                {
                    self.insert_verified_stamp(dest.to_path_buf(), post);
                }
            }
            #[cfg(not(unix))]
            self.record_verified_blob(dest);
            return Ok(true);
        }
        Ok(self
            .verify_blob_at(
                dest.to_path_buf(),
                sha256,
                #[cfg(unix)]
                require_exec,
            )?
            .is_some())
    }

    #[cfg(unix)]
    fn exec_blob_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self.exec_cas_root.join(&sha256[..2]).join(sha256))
    }

    #[cfg(unix)]
    fn ensure_exec_blob(&self, sha256: &str, ro_blob: &Path) -> Result<PathBuf> {
        let exec_path = self.exec_blob_path(sha256)?;
        // Cache hits return without taking EXEC_FILE_LOCK; only slow-path creation opens a writable fd.
        if let Some((existing, _)) = self.verify_blob_at(exec_path.clone(), sha256, true)? {
            return Ok(existing);
        }
        let parent = exec_path
            .parent()
            .ok_or_else(|| anyhow!("exec CAS blob has no parent: {}", exec_path.display()))?;
        fs::create_dir_all(parent)?;
        // Linux fork() inherits open writable fds before execve, so sibling spawns can hit ETXTBSY until close.
        let _exec_guard = lock_exec_write();
        if let Some((existing, _)) = self.verify_blob_at(exec_path.clone(), sha256, true)? {
            return Ok(existing);
        }
        for attempt in 0..2 {
            let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
            let mut reader = File::open(ro_blob).with_context(|| {
                format!("open {} for exec CAS materialization", ro_blob.display())
            })?;
            io::copy(&mut reader, tmp.as_file_mut())
                .with_context(|| format!("copy {} to exec CAS", ro_blob.display()))?;
            if self.install_or_verify_blob(tmp, &exec_path, sha256, true, true)? {
                return Ok(exec_path);
            }
            if attempt == 1 {
                bail!(
                    "failed to install verified exec CAS blob {}",
                    exec_path.display()
                );
            }
        }
        unreachable!()
    }

    /// Returns the expected on-disk path for `sha256` without verifying contents.
    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self.cas_root.join(&sha256[..2]).join(sha256))
    }

    /// Returns true if a verified blob with `digest.sha256` and matching size exists locally.
    pub fn contains_blob(&self, digest: &Digest) -> Result<bool> {
        let Some((_, meta)) = self.verified_blob_with_meta(&digest.sha256)? else {
            return Ok(false);
        };
        Ok(meta.len() == digest.size_bytes)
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
        for attempt in 0..2 {
            let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
            tmp.write_all(bytes)?;
            if self.install_or_verify_blob(
                tmp,
                &dest,
                &sha256,
                false,
                #[cfg(unix)]
                false,
            )? {
                return Ok(Digest { sha256, size_bytes });
            }
            if attempt == 1 {
                bail!("failed to install verified CAS blob {}", dest.display());
            }
        }
        unreachable!()
    }

    /// Returns true if `dest` is hardlinked to the verified local CAS blob for `digest` with matching mode.
    pub fn is_materialized_from_cas(&self, digest: &Digest, dest: &Path, executable: bool) -> bool {
        let Ok(dest_meta) = fs::symlink_metadata(dest) else {
            return false;
        };
        if !dest_meta.is_file() || is_executable(&dest_meta) != executable {
            return false;
        }
        let Ok(Some((_, blob_meta))) = self.verified_blob_with_meta(&digest.sha256) else {
            return false;
        };
        if blob_meta.len() != digest.size_bytes {
            return false;
        }
        #[cfg(unix)]
        if executable {
            let Ok(exec_path) = self.exec_blob_path(&digest.sha256) else {
                return false;
            };
            let Ok(Some((_, exec_meta))) = self.verify_blob_at(exec_path, &digest.sha256, true)
            else {
                return false;
            };
            return is_same_inode_and_mode(&exec_meta, &dest_meta, true);
        }
        is_same_inode_and_mode(&blob_meta, &dest_meta, executable)
    }

    /// Ingests `src_path`, avoiding a temp copy when the verified blob for `expected_sha256` already exists.
    pub fn put_file_with_known_digest(
        &self,
        src_path: &Path,
        expected_sha256: &str,
        expected_size: u64,
    ) -> Result<Digest> {
        if let Some(blob_path) = self.verified_blob_path(expected_sha256)?
            && fs::metadata(&blob_path)?.len() == expected_size
            && let Ok(src_meta) = fs::metadata(src_path)
            && src_meta.is_file()
            && src_meta.len() == expected_size
        {
            let (actual_sha256, actual_size) = sha256_file(src_path)
                .with_context(|| format!("hash {} for known-digest check", src_path.display()))?;
            if actual_sha256 == expected_sha256 && actual_size == expected_size {
                return Ok(Digest {
                    sha256: actual_sha256,
                    size_bytes: actual_size,
                });
            }
        }
        self.put_file(src_path)
    }

    /// Streams `src_path` into a read-only CAS blob in a single read-and-hash pass.
    pub fn put_file(&self, src_path: &Path) -> Result<Digest> {
        for attempt in 0..2 {
            let mut reader = File::open(src_path)
                .with_context(|| format!("open {} for CAS ingest", src_path.display()))?;
            let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
            let (sha256, size_bytes) = copy_and_hash(&mut reader, tmp.as_file_mut())
                .with_context(|| format!("hash and copy {}", src_path.display()))?;
            if self.finalize_tmp_blob(tmp, &sha256)? {
                return Ok(Digest { sha256, size_bytes });
            }
            if attempt == 1 {
                bail!(
                    "failed to install verified CAS blob {}",
                    self.blob_path(&sha256)?.display()
                );
            }
        }
        unreachable!()
    }

    /// Streams arbitrary bytes from `reader` directly into a read-only CAS blob in a single pass.
    pub fn put_reader(&self, reader: &mut impl Read) -> Result<Digest> {
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (sha256, size_bytes) =
            copy_and_hash(reader, tmp.as_file_mut()).context("stream reader into CAS")?;
        if !self.finalize_tmp_blob(tmp, &sha256)? {
            bail!(
                "failed to install verified CAS blob {}",
                self.blob_path(&sha256)?.display()
            );
        }
        Ok(Digest { sha256, size_bytes })
    }

    /// Opens a streaming temp-file writer in `cas/tmp` that hashes incrementally and installs atomically.
    pub fn begin_blob_stream(&self, digest: &Digest) -> Result<BlobStreamWriter<'_>> {
        validate_sha256(&digest.sha256)?;
        Ok(BlobStreamWriter {
            cache: self,
            expected: digest.clone(),
            tmp: NamedTempFile::new_in(&self.tmp_dir)?,
            hasher: Sha256::new(),
            size_bytes: 0,
        })
    }

    fn finalize_tmp_blob(&self, tmp: NamedTempFile, sha256: &str) -> Result<bool> {
        if self.verified_blob_path(sha256)?.is_some() {
            return Ok(true);
        }
        let dest = self.blob_path(sha256)?;
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("CAS blob has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        self.install_or_verify_blob(
            tmp,
            &dest,
            sha256,
            false,
            #[cfg(unix)]
            false,
        )
    }

    /// Reads and verifies a CAS blob into memory in a single pass.
    pub fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(&digest.sha256)?;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            self.remove_verified_stamp(&path);
            return Ok(None);
        };
        if !meta.is_file() {
            self.remove_verified_stamp(&path);
            if meta.file_type().is_symlink() {
                remove_if_exists(&path)?;
            }
            return Ok(None);
        }
        let Ok(bytes) = fs::read(&path) else {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if bytes.len() as u64 != digest.size_bytes || sha256_bytes(&bytes) != digest.sha256 {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Materializes a verified CAS blob to `dest` via hardlink (using `cas/exec` for executables on Unix).
    pub fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        let Some(blob_path) = self.verified_blob_path(&digest.sha256)? else {
            return Ok(false);
        };
        if fs::metadata(&blob_path)?.len() != digest.size_bytes {
            self.remove_verified_stamp(&blob_path);
            remove_if_exists(&blob_path)?;
            return Ok(false);
        }
        let source_path = self.materialize_source_path(&digest.sha256, &blob_path, executable)?;
        link_or_copy_file(&source_path, dest, executable)?;
        Ok(true)
    }

    fn materialize_source_path(
        &self,
        sha256: &str,
        blob_path: &Path,
        executable: bool,
    ) -> Result<PathBuf> {
        #[cfg(unix)]
        if executable {
            return self.ensure_exec_blob(sha256, blob_path);
        }
        #[cfg(not(unix))]
        let _ = (sha256, executable);
        Ok(blob_path.to_path_buf())
    }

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

    /// Loads a local action cache entry keyed strictly by `action_digest.sha256`.
    pub fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        let path = self.ac_path(&action_digest.sha256)?;
        let Ok(bytes) = fs::read(&path) else {
            return Ok(None);
        };
        let Ok(entry) = postcard::from_bytes::<ActionCacheEntry>(&bytes) else {
            let _ = remove_if_exists(&path);
            return Ok(None);
        };
        if entry.version != AC_CACHE_VERSION {
            let _ = remove_if_exists(&path);
            return Ok(None);
        }
        let mut outputs = BTreeMap::new();
        for (name, val) in entry.outputs {
            let hydrated = match val {
                CachedArtifactValue::File { digest, executable } => {
                    ArtifactValue::File { digest, executable }
                }
                CachedArtifactValue::Directory { tree_digest } => {
                    let Some(manifest) = entry.tree_manifests.get(&tree_digest.sha256) else {
                        let _ = remove_if_exists(&path);
                        return Ok(None);
                    };
                    ArtifactValue::Directory {
                        manifest: manifest.clone(),
                    }
                }
            };
            outputs.insert(name, hydrated);
        }
        Ok(Some(ActionResultValue {
            action_digest: entry.action_digest,
            outputs,
            duration_ms: entry.duration_ms,
        }))
    }

    /// Stores a self-contained binary action cache entry keyed strictly by `action_digest.sha256`.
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
        let mut outputs = BTreeMap::new();
        let mut tree_manifests = BTreeMap::new();
        for (name, val) in &result.outputs {
            let cached = match val {
                ArtifactValue::File { digest, executable } => CachedArtifactValue::File {
                    digest: digest.clone(),
                    executable: *executable,
                },
                ArtifactValue::Directory { manifest } => {
                    tree_manifests
                        .entry(manifest.tree_digest.sha256.clone())
                        .or_insert_with(|| manifest.clone());
                    CachedArtifactValue::Directory {
                        tree_digest: manifest.tree_digest.clone(),
                    }
                }
            };
            outputs.insert(name.clone(), cached);
        }
        let bytes = postcard::to_allocvec(&ActionCacheEntry {
            version: AC_CACHE_VERSION,
            action_digest: result.action_digest.clone(),
            duration_ms: result.duration_ms,
            outputs,
            tree_manifests,
        })?;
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

    fn ac_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self
            .ac_root
            .join(&sha256[..2])
            .join(format!("{sha256}.bin")))
    }
}

/// Streaming CAS writer hashing incoming chunks into `cas/tmp` before atomic installation.
pub struct BlobStreamWriter<'a> {
    cache: &'a LocalCache,
    expected: Digest,
    tmp: NamedTempFile,
    hasher: Sha256,
    size_bytes: u64,
}

impl BlobStreamWriter<'_> {
    /// Truncates the temp file and resets incremental hash state for an RPC retry.
    pub fn reset(&mut self) -> Result<()> {
        self.tmp = NamedTempFile::new_in(&self.cache.tmp_dir)?;
        self.hasher = Sha256::new();
        self.size_bytes = 0;
        Ok(())
    }

    /// Appends `chunk` to the staged temp file and updates the incremental SHA-256 digest.
    pub fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        self.hasher.update(chunk);
        self.tmp.write_all(chunk)?;
        self.size_bytes = self.size_bytes.saturating_add(chunk.len() as u64);
        Ok(())
    }

    /// Verifies expected size and digest before atomically installing into read-only CAS storage.
    pub fn finish(self) -> Result<()> {
        let actual_sha = hex_encode(&self.hasher.finalize());
        if self.size_bytes != self.expected.size_bytes || actual_sha != self.expected.sha256 {
            bail!(
                "REAPI blob integrity mismatch for '{}' (expected {} bytes, got {} bytes)",
                self.expected.sha256,
                self.expected.size_bytes,
                self.size_bytes
            );
        }
        if !self.cache.finalize_tmp_blob(self.tmp, &actual_sha)? {
            bail!(
                "failed to install verified CAS blob {}",
                self.cache.blob_path(&actual_sha)?.display()
            );
        }
        Ok(())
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

fn persist_cas_blob(tmp: NamedTempFile, dest: &Path, executable: bool) -> Result<bool> {
    // Close the writable descriptor before linking into CAS so execve never observes ETXTBSY.
    #[cfg(unix)]
    let _ = executable;
    match tmp.into_temp_path().persist_noclobber(dest) {
        Ok(()) => {
            #[cfg(not(unix))]
            set_readonly_mode(dest, executable)?;
            Ok(true)
        }
        Err(PathPersistError { error, .. }) if error.kind() == ErrorKind::AlreadyExists => {
            Ok(false)
        }
        Err(err) => Err(anyhow!(
            "persist CAS blob {}: {}",
            dest.display(),
            err.error
        )),
    }
}

fn load_verified_stamps(
    cas_dir: &Path,
    stamps_path: &Path,
) -> (DashMap<PathBuf, BlobStamp>, DashMap<String, HostFileStamp>) {
    let blobs = DashMap::new();
    let hosts = DashMap::new();
    let Ok(bytes) = fs::read(stamps_path) else {
        return (blobs, hosts);
    };
    let Ok(persisted) = postcard::from_bytes::<PersistedStamps>(&bytes) else {
        return (blobs, hosts);
    };
    if persisted.version != STAMP_CACHE_VERSION {
        return (blobs, hosts);
    }
    for (rel, stamp) in persisted.entries {
        if normalize_rel_path(&rel).is_ok() {
            blobs.insert(cas_dir.join(rel), stamp);
        }
    }
    for (path, entry) in persisted.host_entries {
        hosts.insert(path, entry);
    }
    (blobs, hosts)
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
