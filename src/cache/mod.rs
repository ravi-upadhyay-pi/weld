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

use anyhow::Error;
use anyhow::Result;

use crate::cache::local::LocalCache;
use crate::model::ActionResultValue;
use crate::model::Digest;
use crate::model::TreeManifest;

pub use crate::cache::gc::SweepStats;
pub use crate::cache::gc::TMP_STALE_ZERO_AGE;
pub use crate::cache::stamps::observe_host_file_with_cache;

const GEN_OUTPUT_PREFIX: &str = "weld-out/gen/";

/// Origin layer that satisfied an action-cache lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheHitSource {
    Local,
    Remote,
}

/// Content-addressed blob storage interface implemented by local and layered caches.
pub trait CasStore: Send + Sync {
    fn contains(&self, digest: &Digest) -> Result<bool>;
    fn get_bytes(&self, digest: &Digest) -> Result<Option<Vec<u8>>>;
    fn get_to_file(&self, digest: &Digest, dest: &Path, executable: bool) -> Result<bool>;
    fn put_bytes(&self, bytes: &[u8]) -> Result<Digest>;
    fn put_file(&self, path: &Path) -> Result<Digest>;
}

/// Action cache interface keyed strictly by canonical `action_digest`.
pub trait ActionCache: Send + Sync {
    fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>>;
    fn put_action_result(&self, action_digest: &Digest, result: &ActionResultValue) -> Result<()>;
}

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
            self.ensure_digests_fetched(
                manifest
                    .entries
                    .iter()
                    .filter(|entry| entry.symlink_target.is_none())
                    .map(|entry| &entry.digest),
            )?;
        }
        self.local.materialize_tree(manifest)
    }

    /// Resolves a `DownloadFile` blob through local CAS -> download cache before allowing network download.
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
        self.local.ingest_from_download_cache(sha256, size_bytes)
    }

    /// Fetches an `ActionResult` from the local action cache only when all output blobs are local.
    pub fn get_action_result_local_only(
        &self,
        action_digest: &Digest,
    ) -> Result<Option<ActionResultValue>> {
        let Some(local_result) = self.local.get_action_result(action_digest)? else {
            return Ok(None);
        };
        if !self.all_outputs_local(&local_result)? {
            return Ok(None);
        }
        Ok(Some(local_result))
    }

    /// Persists a verified downloaded file into the shared cross-repo download cache.
    pub fn save_download_cache(&self, sha256: &str, path: &Path) -> Result<()> {
        self.local.save_to_download_cache(sha256, path)
    }

    /// Fetches an `ActionResult`, remapping canonical remote output paths back to `expected_short_paths`.
    /// Remote hits store metadata only (Build-without-the-Bytes) until blobs are staged or materialized.
    pub fn get_action_result_canonical(
        &self,
        action_digest: &Digest,
        owner_prefix: &str,
        expected_short_paths: &[String],
    ) -> Result<Option<(ActionResultValue, CacheHitSource)>> {
        if let Some(local_result) = self.local.get_action_result(action_digest)?
            && (self.remote.is_some() || self.ensure_outputs_local(&local_result)?)
        {
            return Ok(Some((local_result, CacheHitSource::Local)));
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

    /// Stores locally by `short_path` and uploads to remote REAPI when `upload_remote` is true.
    pub fn put_action_result_canonical(
        &self,
        action_digest: &Digest,
        owner_prefix: &str,
        result: &ActionResultValue,
        upload_remote: bool,
    ) -> Result<()> {
        self.upload_action_result_if_allowed(
            action_digest,
            result,
            Some(owner_prefix),
            upload_remote,
        )
    }

    /// Returns true when `digest` is already verified in local CAS.
    pub(crate) fn contains_local(&self, digest: &Digest) -> Result<bool> {
        self.local.contains_blob(digest)
    }

    /// Fetches any deduplicated digests missing from local CAS via one batched remote request.
    pub(crate) fn prefetch_missing_local(&self, digests: &[Digest]) -> Result<()> {
        if self.remote.is_some() && !digests.is_empty() {
            self.ensure_digests_fetched(digests)?;
        }
        Ok(())
    }

    fn ensure_digests_fetched<'a>(
        &self,
        digests: impl IntoIterator<Item = &'a Digest>,
    ) -> Result<bool> {
        let Some(remote) = &self.remote else {
            for digest in digests {
                if !self.local.contains_blob(digest)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        };
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for digest in digests {
            if seen.insert(digest.sha256.as_str()) && !self.local.contains_blob(digest)? {
                missing.push(digest.clone());
            }
        }
        if missing.is_empty() {
            return Ok(true);
        }
        remote.batch_download_to_local(&missing, &self.local)
    }

    fn all_outputs_local(&self, result: &ActionResultValue) -> Result<bool> {
        for value in result.outputs.values() {
            let mut found_all = true;
            value.try_for_each_file_digest::<Error>(|digest| {
                if found_all && !self.local.contains_blob(digest)? {
                    found_all = false;
                }
                Ok(())
            })?;
            if !found_all {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn ensure_outputs_local(&self, result: &ActionResultValue) -> Result<bool> {
        let Some(remote) = &self.remote else {
            return self.all_outputs_local(result);
        };
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for value in result.outputs.values() {
            value.try_for_each_file_digest::<Error>(|digest| {
                if seen.insert(digest.sha256.as_str()) && !self.local.contains_blob(digest)? {
                    missing.push(digest.clone());
                }
                Ok(())
            })?;
        }
        if missing.is_empty() {
            return Ok(true);
        }
        remote.batch_download_to_local(&missing, &self.local)
    }

    fn upload_action_result_if_allowed(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
        owner_prefix: Option<&str>,
        upload_remote: bool,
    ) -> Result<()> {
        self.local.put_action_result(action_digest, result)?;
        if !self.allow_upload || !upload_remote {
            return Ok(());
        }
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        match owner_prefix {
            Some(prefix) => {
                let canonical_result = prefix_action_outputs(result, prefix);
                remote.upload_action_result(action_digest, &canonical_result, &self.local)
            }
            None => remote.upload_action_result(action_digest, result, &self.local),
        }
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
        self.upload_action_result_if_allowed(action_digest, result, None, true)
    }
}

fn prefix_action_outputs(result: &ActionResultValue, owner_prefix: &str) -> ActionResultValue {
    let prefix = owner_prefix.trim_end_matches('/');
    let outputs = result
        .outputs
        .iter()
        .map(|(path, val)| {
            let key = if path.starts_with(GEN_OUTPUT_PREFIX) {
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
    let rest = path.strip_prefix(GEN_OUTPUT_PREFIX)?;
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
