use std::env;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use parking_lot::Mutex;
use sha2::Digest as Sha2Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;
use tempfile::PathPersistError;
use tempfile::TempPath;

use crate::cache::gc::touch_mtime_if_stale;
use crate::cache::stamps::BlobStamp;
use crate::cache::stamps::CachedFileStamp;
use crate::cache::stamps::STAMP_CACHE_FILE;
use crate::fs_util::env_truthy;
use crate::fs_util::hex_encode;
#[cfg(unix)]
use crate::fs_util::is_executable;
use crate::fs_util::is_same_inode_and_mode;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::link_or_copy_file;
use crate::fs_util::lock_exec_write;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::model::Digest;

const COPY_CHUNK_BYTES: usize = 64 * 1024;

pub(super) struct StampTables {
    pub(super) verified_blobs: DashMap<PathBuf, BlobStamp>,
    pub(super) host_stamps: DashMap<String, CachedFileStamp>,
    pub(super) source_stamps: DashMap<String, CachedFileStamp>,
}

/// Local content-addressed blob store, immutable `TreeCache`, action cache, and download cache.
pub struct LocalCache {
    pub(super) cas_dir: PathBuf,
    pub(super) cas_root: PathBuf,
    #[cfg(unix)]
    pub(super) exec_cas_root: PathBuf,
    pub(super) tmp_dir: PathBuf,
    pub(super) trees_root: PathBuf,
    pub(super) ac_root: PathBuf,
    pub(super) stamps_path: PathBuf,
    download_cache_dir: Option<PathBuf>,
    pub(super) stamps: OnceLock<StampTables>,
    pub(super) stamps_dirty: AtomicBool,
    pub(super) stamps_flush_lock: Mutex<()>,
    pub(super) force_verify: bool,
    pub(super) tree_locks: DashMap<String, Arc<Mutex<()>>>,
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
        let force_verify = env_truthy("WELD_VERIFY_CAS");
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
            stamps: OnceLock::new(),
            stamps_dirty: AtomicBool::new(false),
            stamps_flush_lock: Mutex::new(()),
            force_verify,
            tree_locks: DashMap::new(),
        })
    }

    /// Overrides whether CAS and host reads bypass the stat-backed verification cache (primarily for tests).
    pub fn with_force_verify(mut self, force_verify: bool) -> Self {
        self.force_verify = force_verify;
        if force_verify && let Some(tables) = self.stamps.get() {
            tables.verified_blobs.clear();
            tables.host_stamps.clear();
            tables.source_stamps.clear();
        }
        self
    }

    /// Overrides the cross-repo download cache directory (primarily for tests).
    pub fn with_download_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.download_cache_dir = dir;
        self
    }

    /// Returns the root directory holding immutable materialized `TreeCache` directories.
    pub fn trees_root(&self) -> &Path {
        &self.trees_root
    }

    /// Returns the root directory holding content-addressed blob storage.
    pub fn cas_dir(&self) -> &Path {
        &self.cas_dir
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

    /// Returns the expected on-disk path for `sha256` without verifying contents.
    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        sharded_blob_path(&self.cas_root, sha256)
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
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        tmp.write_all(bytes)?;
        if !self.install_or_verify_blob(
            tmp,
            &dest,
            &sha256,
            false,
            #[cfg(unix)]
            false,
        )? {
            bail!("failed to install verified CAS blob {}", dest.display());
        }
        Ok(Digest { sha256, size_bytes })
    }

    /// Returns true if `dest` is hardlinked to the verified local CAS blob for `digest` with matching mode.
    pub fn is_materialized_from_cas(&self, digest: &Digest, dest: &Path, executable: bool) -> bool {
        let Ok(dest_meta) = fs::symlink_metadata(dest) else {
            return false;
        };
        #[cfg(unix)]
        if !dest_meta.is_file() || is_executable(&dest_meta) != executable {
            return false;
        }
        #[cfg(not(unix))]
        if !dest_meta.is_file() {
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
        if let Some((_, blob_meta)) = self.verified_blob_with_meta(expected_sha256)?
            && blob_meta.len() == expected_size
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
        let mut reader = File::open(src_path)
            .with_context(|| format!("open {} for CAS ingest", src_path.display()))?;
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (sha256, size_bytes) = copy_and_hash(&mut reader, tmp.as_file_mut())
            .with_context(|| format!("hash and copy {}", src_path.display()))?;
        if !self.finalize_tmp_blob(tmp, &sha256)? {
            bail!(
                "failed to install verified CAS blob {}",
                self.blob_path(&sha256)?.display()
            );
        }
        Ok(Digest { sha256, size_bytes })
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

    /// Reads and verifies a CAS blob into memory in a single pass.
    pub fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(&digest.sha256)?;
        let Some(meta) = self.stat_regular_blob(&path)? else {
            return Ok(None);
        };
        let Ok(bytes) = fs::read(&path) else {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        };
        if sha256_bytes(&bytes) != digest.sha256 {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        if bytes.len() as u64 != digest.size_bytes {
            return Ok(None);
        }
        let (fresh_meta, touched) = touch_mtime_if_stale(&path, meta);
        if touched {
            self.insert_verified_stamp(path, BlobStamp::from_meta(&fresh_meta));
        }
        Ok(Some(bytes))
    }

    /// Materializes a verified CAS blob to `dest` via hardlink (using `cas/exec` for executables on Unix).
    pub fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        let Some((blob_path, meta)) = self.verified_blob_with_meta(&digest.sha256)? else {
            return Ok(false);
        };
        if meta.len() != digest.size_bytes {
            return Ok(false);
        }
        let source_path = self.materialize_source_path(&digest.sha256, &blob_path, executable)?;
        link_or_copy_file(&source_path, dest, executable)?;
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
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            return Ok(None);
        }
        if expected_size.is_some_and(|want| want != meta.len()) {
            let _ = remove_if_exists(&path);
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
        if fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_file()) {
            return Ok(());
        }
        let mut reader = File::open(src_path)?;
        let mut tmp = NamedTempFile::new_in(cache_dir)?;
        io::copy(&mut reader, &mut tmp)?;
        #[cfg(unix)]
        set_readonly_mode(tmp.path(), false)?;
        let _ = persist_temp_path(tmp.into_temp_path(), &dest, false)?;
        Ok(())
    }

    pub(super) fn remove_verified_stamp(&self, path: &Path) {
        if let Some(tables) = self.stamps.get()
            && tables.verified_blobs.remove(path).is_some()
        {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    pub(super) fn remove_verified_stamp_for_gc(&self, path: &Path) {
        if self.stamps.get().is_none() && !self.stamps_path.is_file() {
            return;
        }
        if self.stamp_tables().verified_blobs.remove(path).is_some() {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    pub(super) fn materialize_source_path(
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

    fn verify_blob_at(
        &self,
        path: PathBuf,
        sha256: &str,
        #[cfg(unix)] require_exec: bool,
    ) -> Result<Option<(PathBuf, Metadata)>> {
        let Some(meta) = self.stat_regular_blob(&path)? else {
            return Ok(None);
        };
        let stamp = BlobStamp::from_meta(&meta);
        #[cfg(unix)]
        if require_exec && !stamp.executable {
            self.remove_verified_stamp(&path);
            remove_if_exists(&path)?;
            return Ok(None);
        }
        if !self.force_verify
            && stamp.mtime.is_some()
            && self
                .stamp_tables()
                .verified_blobs
                .get(&path)
                .is_some_and(|s| *s == stamp)
        {
            let (fresh_meta, touched) = touch_mtime_if_stale(&path, meta);
            if touched {
                self.insert_verified_stamp(path.clone(), BlobStamp::from_meta(&fresh_meta));
            }
            return Ok(Some((path, fresh_meta)));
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
        let (fresh_meta, touched) = touch_mtime_if_stale(&path, meta);
        let final_stamp = if touched {
            BlobStamp::from_meta(&fresh_meta)
        } else {
            stamp
        };
        self.insert_verified_stamp(path.clone(), final_stamp);
        Ok(Some((path, fresh_meta)))
    }

    fn stat_regular_blob(&self, path: &Path) -> Result<Option<Metadata>> {
        let Ok(meta) = fs::symlink_metadata(path) else {
            self.remove_verified_stamp(path);
            return Ok(None);
        };
        if meta.is_file() {
            return Ok(Some(meta));
        }
        self.remove_verified_stamp(path);
        if is_symlink_or_reparse(&meta) {
            remove_if_exists(path)?;
        }
        Ok(None)
    }

    fn insert_verified_stamp(&self, path: PathBuf, stamp: BlobStamp) {
        self.stamp_tables().verified_blobs.insert(path, stamp);
        self.stamps_dirty.store(true, Ordering::Release);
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
        let mut pending = tmp.into_temp_path();
        for attempt in 0..2 {
            match persist_temp_path(pending, dest, executable)? {
                PersistOutcome::Installed => {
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
                PersistOutcome::Exists(returned) => {
                    if self
                        .verify_blob_at(
                            dest.to_path_buf(),
                            sha256,
                            #[cfg(unix)]
                            require_exec,
                        )?
                        .is_some()
                    {
                        return Ok(true);
                    }
                    if attempt == 1 {
                        return Ok(false);
                    }
                    pending = returned;
                }
            }
        }
        Ok(false)
    }

    #[cfg(unix)]
    fn exec_blob_path(&self, sha256: &str) -> Result<PathBuf> {
        sharded_blob_path(&self.exec_cas_root, sha256)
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
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let mut reader = File::open(ro_blob)
            .with_context(|| format!("open {} for exec CAS materialization", ro_blob.display()))?;
        io::copy(&mut reader, tmp.as_file_mut())
            .with_context(|| format!("copy {} to exec CAS", ro_blob.display()))?;
        if !self.install_or_verify_blob(tmp, &exec_path, sha256, true, true)? {
            bail!(
                "failed to install verified exec CAS blob {}",
                exec_path.display()
            );
        }
        Ok(exec_path)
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

pub(super) fn copy_and_hash(
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<(String, u64)> {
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

enum PersistOutcome {
    Installed,
    Exists(TempPath),
}

fn sharded_blob_path(root: &Path, sha256: &str) -> Result<PathBuf> {
    validate_sha256(sha256)?;
    Ok(root.join(&sha256[..2]).join(sha256))
}

fn persist_temp_path(tmp: TempPath, dest: &Path, executable: bool) -> Result<PersistOutcome> {
    // Close the writable descriptor before linking into CAS so execve never observes ETXTBSY.
    #[cfg(unix)]
    let _ = executable;
    match tmp.persist_noclobber(dest) {
        Ok(()) => {
            #[cfg(not(unix))]
            set_readonly_mode(dest, executable)?;
            Ok(PersistOutcome::Installed)
        }
        Err(PathPersistError { error, path }) if error.kind() == ErrorKind::AlreadyExists => {
            Ok(PersistOutcome::Exists(path))
        }
        Err(err) => Err(anyhow!(
            "persist CAS blob {}: {}",
            dest.display(),
            err.error
        )),
    }
}

fn default_download_cache_dir() -> Option<PathBuf> {
    if let Some(explicit) = non_empty_env("WELD_DOWNLOAD_CACHE") {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = non_empty_env("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg).join("weld/downloads"));
    }
    if let Some(home) = non_empty_env("HOME") {
        return Some(PathBuf::from(home).join(".cache/weld/downloads"));
    }
    if let Some(local_app_data) = non_empty_env("LOCALAPPDATA") {
        return Some(PathBuf::from(local_app_data).join("weld/downloads"));
    }
    non_empty_env("USERPROFILE").map(|profile| PathBuf::from(profile).join(".cache/weld/downloads"))
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}
