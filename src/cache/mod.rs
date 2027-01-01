mod action_cache;
mod gc;
mod h2c;
mod hpack;
pub mod local;
mod proto;
pub mod reapi;
mod reapi_codec;
mod reapi_transfer;
mod stamps;
mod tree;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::slice;
use std::sync::Arc;

use anyhow::Result;

use crate::cache::local::LocalCache;
use crate::model::ActionResultValue;
use crate::model::Digest;
use crate::model::TreeManifest;

pub use crate::cache::gc::SweepStats;
pub use crate::cache::gc::TMP_STALE_ZERO_AGE;
pub use crate::cache::stamps::observe_host_file_with_cache;

/// Origin layer that satisfied an action-cache lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheHitSource {
    Local,
    Remote,
}

/// Content-addressed blob storage interface implemented by local and layered caches.
pub trait CasStore: Send + Sync {
    fn contains(&self, digest: &Digest) -> Result<bool>;
    fn find_missing(&self, digests: &[Digest]) -> Result<Vec<Digest>>;
    fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>>;
    fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool>;
    fn put_bytes(&self, bytes: &[u8]) -> Result<Digest>;
    fn put_file(&self, path: &Path) -> Result<Digest>;
    fn local_blob_path(&self, digest: &Digest) -> Option<PathBuf>;
}

/// Action cache interface keyed strictly by canonical `action_digest`.
pub trait ActionCache: Send + Sync {
    fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>>;
    fn put_action_result(&self, action_digest: &Digest, result: &ActionResultValue) -> Result<()>;
}

/// Unified cache boundary combining content-addressed blobs and action results.
pub trait ArtifactCache: CasStore + ActionCache {}

impl<T: CasStore + ActionCache> ArtifactCache for T {}

/// Pluggable remote CAS and action-cache backend layered beneath `LayeredCache`.
pub trait RemoteCache: Send + Sync {
    fn clear_known_remote_blobs(&self);
    fn find_missing_blobs(&self, digests: &[Digest]) -> Result<Vec<Digest>>;
    fn get_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>>;
    fn get_blob_to_local(&self, digest: &Digest, local: &LocalCache) -> Result<bool>;
    fn batch_download_to_local(&self, digests: &[Digest], local: &LocalCache) -> Result<bool>;
    fn get_action_result_with_local(
        &self,
        action_digest: &Digest,
        local: Option<&LocalCache>,
    ) -> Result<Option<ActionResultValue>>;
    fn upload_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
        local: &LocalCache,
    ) -> Result<()>;
}

/// Local-first cache optionally layered over a pluggable remote cache backend.
pub struct LayeredCache {
    local: Arc<LocalCache>,
    remote: Option<Arc<dyn RemoteCache>>,
    allow_upload: bool,
}

impl LayeredCache {
    /// Creates a local-only layered cache.
    pub fn local_only(local: LocalCache) -> Self {
        Self {
            local: Arc::new(local),
            remote: None,
            allow_upload: false,
        }
    }

    /// Creates a local-first cache backed by a pluggable `RemoteCache` implementation.
    pub fn with_remote(
        local: LocalCache,
        remote: impl RemoteCache + 'static,
        allow_upload: bool,
    ) -> Self {
        Self {
            local: Arc::new(local),
            remote: Some(Arc::new(remote)),
            allow_upload,
        }
    }

    /// Creates a layered cache sharing an already-opened `LocalCache` and optional `RemoteCache`.
    pub fn from_shared_local(
        local: Arc<LocalCache>,
        remote: Option<Arc<dyn RemoteCache>>,
        allow_upload: bool,
    ) -> Self {
        Self {
            local,
            remote,
            allow_upload,
        }
    }

    /// Returns a handle to the underlying local cache (used by `TreeCache` materialization).
    pub fn local(&self) -> &LocalCache {
        &self.local
    }

    /// Splits a `LayeredCache` into its shared local cache, optional remote client, and upload flag.
    pub fn into_parts(self) -> (Arc<LocalCache>, Option<Arc<dyn RemoteCache>>, bool) {
        (self.local, self.remote, self.allow_upload)
    }

    /// Returns true when `dest` is hardlinked to the verified local CAS blob for `digest` with matching mode.
    pub fn is_materialized_from_cas(&self, digest: &Digest, dest: &Path, executable: bool) -> bool {
        self.local
            .is_materialized_from_cas(digest, dest, executable)
    }

    /// Stores `src` in local CAS without creating a temp file when `expected_sha256` is already cached.
    pub fn put_file_with_known_digest(
        &self,
        src: &Path,
        expected_sha256: &str,
        expected_size: u64,
    ) -> Result<Digest> {
        self.local
            .put_file_with_known_digest(src, expected_sha256, expected_size)
    }

    /// Ensures `digest` is materialized in local CAS, fetching from remote REAPI CAS if missing.
    pub fn ensure_local_blob(&self, digest: &Digest) -> Result<Option<PathBuf>> {
        if let Some(path) = self.verified_blob_matching_size(digest)? {
            return Ok(Some(path));
        }
        let Some(remote) = &self.remote else {
            return Ok(None);
        };
        if !remote.get_blob_to_local(digest, &self.local)? {
            return Ok(None);
        }
        self.verified_blob_matching_size(digest)
    }

    /// Materializes an immutable directory manifest into `state_dir/trees/<digest>`,
    /// pulling any missing file blobs from the remote CAS first.
    pub fn materialize_tree(&self, manifest: &TreeManifest) -> Result<PathBuf> {
        if let Some(existing) = self.local.existing_tree_dir(&manifest.tree_digest.sha256)? {
            return Ok(existing);
        }
        if self.remote.is_some() {
            let needed = self.collect_missing_local(
                manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.symlink_target.is_none())
                    .map(|entry| &entry.digest),
            )?;
            if !needed.is_empty() {
                self.fetch_missing_from_remote(&needed)?;
            }
        }
        self.local.materialize_tree(manifest)
    }

    /// Resolves a `DownloadFile` blob through local CAS -> remote REAPI CAS -> download cache
    /// before allowing network download.
    pub fn resolve_download(
        &self,
        sha256: &str,
        size_bytes: Option<u64>,
    ) -> Result<Option<Digest>> {
        if let Some((_, meta)) = self.local.verified_blob_with_meta(sha256)? {
            let actual_size = meta.len();
            if size_bytes.is_none_or(|want| want == actual_size) {
                return Ok(Some(Digest {
                    sha256: sha256.to_string(),
                    size_bytes: actual_size,
                }));
            }
        }
        if let Some(remote) = &self.remote
            && let Some(size) = size_bytes
        {
            let digest = Digest {
                sha256: sha256.to_string(),
                size_bytes: size,
            };
            if remote.get_blob_to_local(&digest, &self.local)? {
                return Ok(Some(digest));
            }
        }
        self.local.ingest_from_download_cache(sha256, size_bytes)
    }

    /// Persists a verified downloaded file into the shared cross-repo download cache.
    pub fn save_download_cache(&self, sha256: &str, path: &Path) -> Result<()> {
        self.local.save_to_download_cache(sha256, path)
    }

    /// Returns true when `digest` is already verified in local CAS.
    pub(crate) fn contains_local(&self, digest: &Digest) -> Result<bool> {
        self.local.contains_blob(digest)
    }

    /// Fetches any deduplicated digests missing from local CAS via one batched remote request.
    pub(crate) fn prefetch_missing_local(&self, digests: &[Digest]) -> Result<()> {
        if self.remote.is_none() || digests.is_empty() {
            return Ok(());
        }
        let missing = self.collect_missing_local(digests)?;
        if !missing.is_empty() {
            self.fetch_missing_from_remote(&missing)?;
        }
        Ok(())
    }

    /// Fetches an `ActionResult`, remapping canonical remote output paths back to `expected_short_paths`.
    /// Remote hits store metadata only (Build-without-the-Bytes) until blobs are staged or materialized.
    pub fn get_action_result_canonical(
        &self,
        action_digest: &Digest,
        owner_prefix: &str,
        expected_short_paths: &[String],
    ) -> Result<Option<(ActionResultValue, CacheHitSource)>> {
        if let Some(local_result) = self.local.get_action_result(action_digest)? {
            if self.remote.is_some() || self.ensure_outputs_local(&local_result)? {
                return Ok(Some((local_result, CacheHitSource::Local)));
            }
        }
        let Some(remote) = &self.remote else {
            return Ok(None);
        };
        let Some(remote_result) =
            remote.get_action_result_with_local(action_digest, Some(&self.local))?
        else {
            return Ok(None);
        };
        let remapped = remap_remote_outputs(remote_result, owner_prefix, expected_short_paths);
        self.local.put_action_result(action_digest, &remapped)?;
        Ok(Some((remapped, CacheHitSource::Remote)))
    }

    /// Stores locally by `short_path` and uploads to remote REAPI keyed by canonical workspace-relative paths.
    pub fn put_action_result_canonical(
        &self,
        action_digest: &Digest,
        owner_prefix: &str,
        result: &ActionResultValue,
    ) -> Result<()> {
        self.local.put_action_result(action_digest, result)?;
        if !self.allow_upload {
            return Ok(());
        }
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        let canonical_result = prefix_action_outputs(result, owner_prefix);
        remote.upload_action_result(action_digest, &canonical_result, &self.local)
    }

    pub(crate) fn fetch_missing_from_remote(&self, digests: &[Digest]) -> Result<bool> {
        let Some(remote) = &self.remote else {
            return Ok(false);
        };
        remote.batch_download_to_local(digests, &self.local)
    }

    fn ensure_outputs_local(&self, result: &ActionResultValue) -> Result<bool> {
        let digests = result.referenced_file_digests();
        if self.remote.is_none() {
            for digest in &digests {
                if !self.local.contains_blob(digest)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let missing = self.collect_missing_local(&digests)?;
        if missing.is_empty() {
            return Ok(true);
        }
        self.fetch_missing_from_remote(&missing)
    }

    fn collect_missing_local<'a>(
        &self,
        digests: impl IntoIterator<Item = &'a Digest>,
    ) -> Result<Vec<Digest>> {
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for digest in digests {
            if seen.insert(digest.sha256.as_str()) && !self.local.contains_blob(digest)? {
                missing.push(digest.clone());
            }
        }
        Ok(missing)
    }

    fn verified_blob_matching_size(&self, digest: &Digest) -> Result<Option<PathBuf>> {
        let Some((path, meta)) = self.local.verified_blob_with_meta(&digest.sha256)? else {
            return Ok(None);
        };
        Ok((meta.len() == digest.size_bytes).then_some(path))
    }
}

impl CasStore for LayeredCache {
    fn contains(&self, digest: &Digest) -> Result<bool> {
        if self.local.contains_blob(digest)? {
            return Ok(true);
        }
        let Some(remote) = &self.remote else {
            return Ok(false);
        };
        Ok(remote
            .find_missing_blobs(slice::from_ref(digest))?
            .is_empty())
    }

    fn find_missing(&self, digests: &[Digest]) -> Result<Vec<Digest>> {
        let missing = self.collect_missing_local(digests)?;
        if missing.is_empty() {
            return Ok(missing);
        }
        let Some(remote) = &self.remote else {
            return Ok(missing);
        };
        remote.find_missing_blobs(&missing)
    }

    fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.local.get_bytes(digest)? {
            return Ok(Some(bytes));
        }
        let Some(remote) = &self.remote else {
            return Ok(None);
        };
        let Some(bytes) = remote.get_blob(digest)? else {
            return Ok(None);
        };
        self.local.put_bytes(&bytes)?;
        Ok(Some(bytes))
    }

    fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool> {
        if self.local.get_to_file(digest, dest, executable)? {
            return Ok(true);
        }
        let Some(remote) = &self.remote else {
            return Ok(false);
        };
        if !remote.get_blob_to_local(digest, &self.local)? {
            return Ok(false);
        }
        self.local.get_to_file(digest, dest, executable)
    }

    fn put_bytes(&self, bytes: &[u8]) -> Result<Digest> {
        self.local.put_bytes(bytes)
    }

    fn put_file(&self, path: &Path) -> Result<Digest> {
        self.local.put_file(path)
    }

    fn local_blob_path(&self, digest: &Digest) -> Option<PathBuf> {
        self.verified_blob_matching_size(digest).ok().flatten()
    }
}

impl ActionCache for LayeredCache {
    fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        if let Some(local_result) = self.local.get_action_result(action_digest)?
            && self.ensure_outputs_local(&local_result)?
        {
            return Ok(Some(local_result));
        }
        let Some(remote) = &self.remote else {
            return Ok(None);
        };
        let Some(remote_result) =
            remote.get_action_result_with_local(action_digest, Some(&self.local))?
        else {
            return Ok(None);
        };
        if !self.ensure_outputs_local(&remote_result)? {
            return Ok(None);
        }
        self.local
            .put_action_result(action_digest, &remote_result)?;
        Ok(Some(remote_result))
    }

    fn put_action_result(&self, action_digest: &Digest, result: &ActionResultValue) -> Result<()> {
        self.local.put_action_result(action_digest, result)?;
        if !self.allow_upload {
            return Ok(());
        }
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        remote.upload_action_result(action_digest, result, &self.local)
    }
}

fn prefix_action_outputs(result: &ActionResultValue, owner_prefix: &str) -> ActionResultValue {
    let prefix = owner_prefix.trim_end_matches('/');
    let outputs = result
        .outputs
        .iter()
        .map(|(path, val)| {
            let key = if path.starts_with("weld-out/gen/") {
                path.clone()
            } else {
                format!("{prefix}/{path}")
            };
            (key, val.clone())
        })
        .collect();
    ActionResultValue {
        action_digest: result.action_digest.clone(),
        outputs,
        duration_ms: result.duration_ms,
    }
}

fn remap_remote_outputs(
    result: ActionResultValue,
    owner_prefix: &str,
    expected_short_paths: &[String],
) -> ActionResultValue {
    let exact_prefix = format!("{}/", owner_prefix.trim_end_matches('/'));
    let outputs = result
        .outputs
        .into_iter()
        .map(|(path, val)| {
            if let Some(stripped) = path.strip_prefix(&exact_prefix) {
                return (stripped.to_string(), val);
            }
            if let Some(stripped) = strip_canonical_output_prefix(&path) {
                return (stripped.to_string(), val);
            }
            if let Some(exact) = expected_short_paths.iter().find(|short| path == **short) {
                return (exact.clone(), val);
            }
            if let Some(longest) = expected_short_paths
                .iter()
                .filter(|short| {
                    path.strip_suffix(short.as_str())
                        .is_some_and(|head| head.ends_with('/'))
                })
                .max_by_key(|short| short.len())
            {
                return (longest.clone(), val);
            }
            (path, val)
        })
        .collect();
    ActionResultValue {
        action_digest: result.action_digest,
        outputs,
        duration_ms: result.duration_ms,
    }
}

fn strip_canonical_output_prefix(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("weld-out/gen/")?;
    let mut parts = rest.splitn(4, '/');
    let _cfg = parts.next()?;
    let _repo_hash = parts.next()?;
    let depth: usize = parts.next()?.parse().ok()?;
    let mut tail = parts.next()?;
    for _ in 0..depth.max(1) + 1 {
        let (_, after) = tail.split_once('/')?;
        tail = after;
    }
    (!tail.is_empty()).then_some(tail)
}

#[cfg(test)]
#[path = "../../tests/unit_cache.rs"]
mod tests;
