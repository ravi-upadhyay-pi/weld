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
#[cfg(unix)]
use crate::fs_util::is_same_inode_and_mode;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::link_or_copy_file;
use crate::fs_util::lock_exec_write;
use crate::fs_util::non_empty_env_os;
use crate::fs_util::remove_if_exists;
use crate::fs_util::set_readonly_mode;
use crate::fs_util::sha256_bytes;
use crate::fs_util::sha256_file;
use crate::fs_util::user_cache_base_dir;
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
        Ok(self
            .verified_blob_with_meta_for_mode(sha256, false)?
            .map(|(path, meta, _)| (path, meta)))
    }

    /// Looks up a verified blob preferring the mode-matched shard (`cas/exec` for executables
    /// on Unix) and falling back to the peer shard. The returned bool is true when the shard mode matches.
    pub fn verified_blob_with_meta_for_mode(
        &self,
        sha256: &str,
        executable: bool,
    ) -> Result<Option<(PathBuf, Metadata, bool)>> {
        #[cfg(unix)]
        {
            let (primary_path, primary_exec, peer_path, peer_exec) = if executable {
                (
                    self.exec_blob_path(sha256)?,
                    true,
                    self.blob_path(sha256)?,
                    false,
                )
            } else {
                (
                    self.blob_path(sha256)?,
                    false,
                    self.exec_blob_path(sha256)?,
                    true,
                )
            };
            if let Some((path, meta)) = self.verify_blob_at(primary_path, sha256, primary_exec)? {
                return Ok(Some((path, meta, true)));
            }
            if let Some((path, meta)) = self.verify_blob_at(peer_path, sha256, peer_exec)? {
                return Ok(Some((path, meta, false)));
            }
            Ok(None)
        }
        #[cfg(not(unix))]
        {
            let _ = executable;
            let path = self.blob_path(sha256)?;
            Ok(self
                .verify_blob_at(path, sha256)?
                .map(|(path, meta)| (path, meta, true)))
        }
    }

    /// Returns the expected on-disk path for `sha256` in the read-only shard without verifying contents.
    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        sharded_blob_path(&self.cas_root, sha256)
    }

    /// Returns the expected on-disk path for `sha256` in the executable shard without verifying contents.
    #[cfg(unix)]
    pub fn exec_blob_path(&self, sha256: &str) -> Result<PathBuf> {
        sharded_blob_path(&self.exec_cas_root, sha256)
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
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        tmp.write_all(bytes)?;
        self.finalize_tmp_blob_with_mode(tmp, &sha256, false)?;
        Ok(Digest { sha256, size_bytes })
    }

    /// Returns true if `dest` is hardlinked to the verified local CAS blob for `digest` with matching mode.
    pub fn is_materialized_from_cas(&self, digest: &Digest, dest: &Path, executable: bool) -> bool {
        #[cfg(not(unix))]
        {
            let _ = (digest, dest, executable);
            false
        }
        #[cfg(unix)]
        {
            let Ok(dest_meta) = fs::symlink_metadata(dest) else {
                return false;
            };
            if !dest_meta.is_file()
                || dest_meta.len() != digest.size_bytes
                || is_executable(&dest_meta) != executable
            {
                return false;
            }
            let cas_path = if executable {
                self.exec_blob_path(&digest.sha256)
            } else {
                self.blob_path(&digest.sha256)
            };
            let Ok(cas_path) = cas_path else {
                return false;
            };
            let Ok(Some((_, blob_meta))) =
                self.verify_blob_at(cas_path, &digest.sha256, executable)
            else {
                return false;
            };
            blob_meta.len() == digest.size_bytes
                && is_same_inode_and_mode(&blob_meta, &dest_meta, executable)
        }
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
        self.put_file_with_mode(src_path, false)
    }

    /// Streams `src_path` into the mode-matched CAS shard (`cas/exec` on Unix when `executable`).
    pub fn put_file_with_mode(&self, src_path: &Path, executable: bool) -> Result<Digest> {
        let mut reader = File::open(src_path)
            .with_context(|| format!("open {} for CAS ingest", src_path.display()))?;
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (sha256, size_bytes) = copy_and_hash(&mut reader, tmp.as_file_mut())
            .with_context(|| format!("hash and copy {}", src_path.display()))?;
        self.finalize_tmp_blob_with_mode(tmp, &sha256, executable)?;
        Ok(Digest { sha256, size_bytes })
    }

    /// Streams arbitrary bytes from `reader` directly into a read-only CAS blob in a single pass.
    pub fn put_reader(&self, reader: &mut impl Read) -> Result<Digest> {
        self.put_reader_with_mode(reader, false)
    }

    /// Streams arbitrary bytes from `reader` into the mode-matched CAS shard in a single pass.
    pub fn put_reader_with_mode(&self, reader: &mut impl Read, executable: bool) -> Result<Digest> {
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (sha256, size_bytes) =
            copy_and_hash(reader, tmp.as_file_mut()).context("stream reader into CAS")?;
        self.finalize_tmp_blob_with_mode(tmp, &sha256, executable)?;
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

    /// Reads and verifies a CAS blob into memory in a single pass across peer shards.
    pub fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let primary = self.blob_path(&digest.sha256)?;
        if let Some(bytes) = self.read_verified_blob_bytes(&primary, digest)? {
            return Ok(Some(bytes));
        }
        #[cfg(unix)]
        {
            let exec_path = self.exec_blob_path(&digest.sha256)?;
            return self.read_verified_blob_bytes(&exec_path, digest);
        }
        #[cfg(not(unix))]
        Ok(None)
    }

    /// Materializes a verified CAS blob to `dest`, hardlinking from the mode-matched shard
    /// and copying only on a cross-mode collision in the peer shard.
    pub fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        let Some((blob_path, meta, _)) =
            self.verified_blob_with_meta_for_mode(&digest.sha256, executable)?
        else {
            return Ok(false);
        };
        if meta.len() != digest.size_bytes {
            return Ok(false);
        }
        link_or_copy_file(&blob_path, dest, executable)?;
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
        let mut reader = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        let (actual_sha256, size_bytes) = copy_and_hash(&mut reader, tmp.as_file_mut())?;
        if actual_sha256 != sha256 || expected_size.is_some_and(|want| want != size_bytes) {
            let _ = remove_if_exists(&path);
            return Ok(None);
        }
        self.finalize_tmp_blob_with_mode(tmp, &actual_sha256, false)?;
        Ok(Some(Digest {
            sha256: actual_sha256,
            size_bytes,
        }))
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

    pub(super) fn evict_blob(&self, path: &Path) -> Result<()> {
        self.remove_verified_stamp(path);
        remove_if_exists(path)
    }

    pub(super) fn remove_verified_stamp(&self, path: &Path) {
        if let Some(tables) = self.stamps.get()
            && tables.verified_blobs.remove(path).is_some()
        {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    pub(super) fn remove_verified_stamp_for_gc(&self, path: &Path) {
        if self.force_verify || (self.stamps.get().is_none() && !self.stamps_path.is_file()) {
            return;
        }
        if self.stamp_tables().verified_blobs.remove(path).is_some() {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    fn read_verified_blob_bytes(&self, path: &Path, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let Some(meta) = self.stat_regular_blob(path)? else {
            return Ok(None);
        };
        let bytes = match fs::read(path) {
            Ok(bytes) if sha256_bytes(&bytes) == digest.sha256 => bytes,
            _ => {
                self.evict_blob(path)?;
                return Ok(None);
            }
        };
        if bytes.len() as u64 != digest.size_bytes {
            return Ok(None);
        }
        let (fresh_meta, touched) = touch_mtime_if_stale(path, meta);
        if touched {
            self.insert_verified_stamp(path.to_path_buf(), BlobStamp::from_meta(&fresh_meta));
        }
        Ok(Some(bytes))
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
            self.evict_blob(&path)?;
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
        if !matches!(sha256_file(&path), Ok((actual, _)) if actual == sha256) {
            self.evict_blob(&path)?;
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
        if self.force_verify {
            return;
        }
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
                            executable,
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

    fn finalize_tmp_blob_with_mode(
        &self,
        tmp: NamedTempFile,
        sha256: &str,
        executable: bool,
    ) -> Result<()> {
        #[cfg(unix)]
        if executable {
            let dest = self.exec_blob_path(sha256)?;
            if self.verify_blob_at(dest.clone(), sha256, true)?.is_some() {
                return Ok(());
            }
            let parent = dest
                .parent()
                .ok_or_else(|| anyhow!("exec CAS blob has no parent: {}", dest.display()))?;
            fs::create_dir_all(parent)?;
            // Linux fork() inherits open writable fds before execve, so sibling spawns can hit ETXTBSY until close.
            let _exec_guard = lock_exec_write();
            if self.verify_blob_at(dest.clone(), sha256, true)?.is_some() {
                return Ok(());
            }
            if !self.install_or_verify_blob(tmp, &dest, sha256, true)? {
                bail!(
                    "failed to install verified exec CAS blob {}",
                    dest.display()
                );
            }
            return Ok(());
        }
        #[cfg(not(unix))]
        let _ = executable;
        let dest = self.blob_path(sha256)?;
        if self
            .verify_blob_at(
                dest.clone(),
                sha256,
                #[cfg(unix)]
                false,
            )?
            .is_some()
        {
            return Ok(());
        }
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("CAS blob has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        if !self.install_or_verify_blob(tmp, &dest, sha256, false)? {
            bail!("failed to install verified CAS blob {}", dest.display());
        }
        Ok(())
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
        self.cache
            .finalize_tmp_blob_with_mode(self.tmp, &actual_sha, false)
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
        let count = match reader.read(&mut buffer) {
            Ok(count) => count,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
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
    if let Some(explicit) = non_empty_env_os("WELD_DOWNLOAD_CACHE") {
        return Some(PathBuf::from(explicit));
    }
    user_cache_base_dir().map(|base| base.join("downloads"))
}
