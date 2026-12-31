use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::slice;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use dashmap::DashSet;
use parking_lot::Mutex;

use crate::cache::h2c::GrpcResponse;
use crate::cache::h2c::H2cPool;
use crate::cache::local::LocalCache;
use crate::cache::proto::encode_bool_field;
use crate::cache::proto::encode_bytes_field;
use crate::cache::proto::encode_message_field;
use crate::cache::proto::encode_string_field;
use crate::cache::proto::encode_varint_field;
use crate::cache::reapi_codec::DEFAULT_MAX_BATCH_BYTES;
use crate::cache::reapi_codec::GRPC_NOT_FOUND;
use crate::cache::reapi_codec::GRPC_UNAVAILABLE;
use crate::cache::reapi_codec::decode_action_result;
use crate::cache::reapi_codec::decode_batch_read_response;
use crate::cache::reapi_codec::decode_bytestream_read_response;
use crate::cache::reapi_codec::decode_find_missing_response;
use crate::cache::reapi_codec::decode_reapi_tree;
use crate::cache::reapi_codec::decode_server_capabilities;
use crate::cache::reapi_codec::encode_action_result;
use crate::cache::reapi_codec::encode_digest_field;
use crate::cache::reapi_codec::encode_reapi_tree;
use crate::cache::reapi_codec::ensure_grpc_ok;
use crate::cache::reapi_codec::verify_batch_update_response;
use crate::fs_util::sha256_bytes;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;

pub use crate::cache::reapi_codec::ServerCapabilities;

const BYTESTREAM_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const BYTESTREAM_CHUNK_BYTES: usize = 256 * 1024;
const BATCH_ENTRY_OVERHEAD_BYTES: u64 = 128;
const FIND_MISSING_CHUNK_SIZE: usize = 2_000;
const MAX_CONCURRENT_TRANSFERS: usize = 6;
const MAX_KNOWN_REMOTE_BLOBS: usize = 16_384;
const UNAVAILABLE_BACKOFF_MS: &[u64] = &[100, 300, 900, 2000];

const PATH_GET_CAPABILITIES: &str = "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities";
const PATH_GET_ACTION_RESULT: &str = "/build.bazel.remote.execution.v2.ActionCache/GetActionResult";
const PATH_UPDATE_ACTION_RESULT: &str =
    "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult";
const PATH_FIND_MISSING_BLOBS: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs";
const PATH_BATCH_READ_BLOBS: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs";
const PATH_BATCH_UPDATE_BLOBS: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs";
const PATH_BYTESTREAM_READ: &str = "/google.bytestream.ByteStream/Read";
const PATH_BYTESTREAM_WRITE: &str = "/google.bytestream.ByteStream/Write";

static UPLOAD_SEQ: AtomicU64 = AtomicU64::new(1);
static UPLOAD_NONCE: OnceLock<String> = OnceLock::new();

/// Pure-Rust cleartext HTTP/2 (`h2c`) gRPC client for REAPI v2 (`package-cache`).
pub struct ReapiClient {
    pool: H2cPool,
    instance_name: String,
    max_batch_bytes: AtomicU64,
    capabilities_lock: Mutex<Option<ServerCapabilities>>,
    known_remote_blobs: DashSet<String>,
}

enum UploadTask {
    Batch(Vec<(Digest, UploadSource)>),
    Stream(Digest, UploadSource),
}

enum UploadSource {
    Memory(Vec<u8>),
    File(PathBuf),
}

enum DownloadTask {
    Batch(Vec<Digest>),
    Stream(Digest),
}

impl ReapiClient {
    /// Connects lazily to a cleartext `h2c` REAPI v2 server (`host:port`, `http://`, or `grpc://`).
    pub fn connect(address: &str, instance_name: &str, tls: bool) -> Result<Self> {
        if tls {
            bail!("TLS is not supported by Weld's h2c REAPI client (address: '{address}')");
        }
        let authority = normalize_endpoint(address)?;
        Ok(Self {
            pool: H2cPool::new(authority.clone(), authority),
            instance_name: instance_name.trim_matches('/').to_string(),
            max_batch_bytes: AtomicU64::new(DEFAULT_MAX_BATCH_BYTES),
            capabilities_lock: Mutex::new(None),
            known_remote_blobs: DashSet::new(),
        })
    }

    /// Queries `Capabilities/GetCapabilities` and applies the negotiated batch size limit.
    pub fn get_capabilities(&self) -> Result<ServerCapabilities> {
        let caps = self.fetch_capabilities()?;
        *self.capabilities_lock.lock() = Some(caps.clone());
        Ok(caps)
    }

    fn ensure_capabilities(&self) -> Result<()> {
        let mut slot = self.capabilities_lock.lock();
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(self.fetch_capabilities()?);
        Ok(())
    }

    fn fetch_capabilities(&self) -> Result<ServerCapabilities> {
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        let resp = self.unary_with_retry(PATH_GET_CAPABILITIES, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "GetCapabilities")?;
        let caps = decode_server_capabilities(&resp.body)?;
        if caps.max_batch_total_size_bytes > 0 {
            self.max_batch_bytes
                .store(caps.max_batch_total_size_bytes, Ordering::Relaxed);
        }
        Ok(caps)
    }

    /// Fetches an `ActionResult` from the remote cache, returning `Ok(None)` on `NOT_FOUND`.
    pub fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        self.get_action_result_with_local(action_digest, None)
    }

    /// Clears cached remote blob presence markers at command boundaries to avoid stale eviction assumptions.
    pub fn clear_known_remote_blobs(&self) {
        self.known_remote_blobs.clear();
    }

    fn remember_remote_blob(&self, sha256: &str) {
        if self.known_remote_blobs.len() >= MAX_KNOWN_REMOTE_BLOBS {
            self.known_remote_blobs.clear();
        }
        self.known_remote_blobs.insert(sha256.to_string());
    }

    /// Fetches an `ActionResult`, batching missing directory `Tree` fetches and caching them in `local`.
    pub fn get_action_result_with_local(
        &self,
        action_digest: &Digest,
        local: Option<&LocalCache>,
    ) -> Result<Option<ActionResultValue>> {
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        encode_digest_field(&mut req, 2, action_digest);
        let resp = self.unary_with_retry(PATH_GET_ACTION_RESULT, &req)?;
        if resp.status == GRPC_NOT_FOUND {
            return Ok(None);
        }
        ensure_grpc_ok(resp.status, &resp.message, "GetActionResult")?;
        let decoded = decode_action_result(&resp.body)?;
        if decoded.exit_code != 0 {
            return Ok(None);
        }
        let mut outputs = BTreeMap::new();
        for (path, digest, executable) in decoded.files {
            outputs.insert(path, ArtifactValue::File { digest, executable });
        }
        let mut tree_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut missing_trees = Vec::new();
        let mut seen_trees = BTreeSet::new();
        for (_, tree_digest) in &decoded.directories {
            if let Some(cache) = local
                && let Some(bytes) = cache.get_bytes(tree_digest)?
            {
                tree_blobs.insert(tree_digest.sha256.clone(), bytes);
                continue;
            }
            if seen_trees.insert(tree_digest.sha256.clone()) {
                missing_trees.push(tree_digest.clone());
            }
        }
        if !missing_trees.is_empty() {
            let fetched = self.batch_get_blobs(&missing_trees)?;
            if let Some(cache) = local {
                for bytes in fetched.values() {
                    cache.put_bytes(bytes)?;
                }
            }
            tree_blobs.extend(fetched);
        }
        for (path, tree_digest) in decoded.directories {
            let Some(tree_bytes) = tree_blobs.get(&tree_digest.sha256) else {
                return Ok(None);
            };
            let manifest = decode_reapi_tree(tree_bytes)?;
            outputs.insert(path, ArtifactValue::Directory { manifest });
        }
        Ok(Some(ActionResultValue {
            action_digest: action_digest.sha256.clone(),
            outputs,
            duration_ms: 0,
        }))
    }

    /// Uploads all missing file blobs and serialized REAPI `Tree` blobs concurrently before calling
    /// `UpdateActionResult` so remote caches never store dangling references.
    pub fn upload_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
        local: &LocalCache,
    ) -> Result<()> {
        self.ensure_capabilities()?;
        let candidates = collect_upload_candidates(result)?;
        let unverified: Vec<Digest> = candidates
            .all_digests
            .iter()
            .filter(|digest| !self.known_remote_blobs.contains(&digest.sha256))
            .cloned()
            .collect();
        let missing = if unverified.is_empty() {
            Vec::new()
        } else {
            self.find_missing_blobs(&unverified)?
        };
        let threshold = self.stream_threshold();
        let max_batch = self.max_batch_limit();
        let mut tasks = Vec::new();
        let mut small_batch: Vec<(Digest, UploadSource)> = Vec::new();
        let mut batch_bytes = 0u64;
        for digest in missing {
            let entry_cost = batch_entry_cost(&digest);
            let source = match candidates.tree_by_hash.get(&digest.sha256) {
                Some(bytes) => UploadSource::Memory(bytes.clone()),
                None => {
                    let Some(blob_path) = local.verified_blob_path(&digest.sha256)? else {
                        // Skip remote AC upload for metadata-only outputs evicted remotely and absent locally.
                        return Ok(());
                    };
                    UploadSource::File(blob_path)
                }
            };
            if digest.size_bytes >= threshold || entry_cost > max_batch {
                tasks.push(UploadTask::Stream(digest, source));
                continue;
            }
            if !small_batch.is_empty() && batch_bytes.saturating_add(entry_cost) > max_batch {
                tasks.push(UploadTask::Batch(mem::take(&mut small_batch)));
                batch_bytes = 0;
            }
            batch_bytes = batch_bytes.saturating_add(entry_cost);
            small_batch.push((digest, source));
        }
        if !small_batch.is_empty() {
            tasks.push(UploadTask::Batch(small_batch));
        }
        run_bounded_parallel(&tasks, |task| match task {
            UploadTask::Stream(digest, UploadSource::Memory(bytes)) => {
                self.put_blob_stream(digest, bytes)
            }
            UploadTask::Stream(digest, UploadSource::File(path)) => {
                self.put_blob_from_file(digest, path)
            }
            UploadTask::Batch(items) => {
                let mut payload = Vec::with_capacity(items.len());
                for (digest, source) in items {
                    let bytes = match source {
                        UploadSource::Memory(raw) => raw.clone(),
                        UploadSource::File(path) => fs::read(path)?,
                    };
                    payload.push((digest.clone(), bytes));
                }
                self.batch_update_blobs(&payload)
            }
        })?;
        self.update_action_result(action_digest, result, &candidates.tree_digests)
    }

    /// Sends `ActionCache/UpdateActionResult` using pre-computed `tree_digests` for directories.
    pub fn update_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
        tree_digests: &BTreeMap<String, Digest>,
    ) -> Result<()> {
        let encoded_result = encode_action_result(result, tree_digests)?;
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        encode_digest_field(&mut req, 2, action_digest);
        encode_message_field(&mut req, 3, &encoded_result);
        let resp = self.unary_with_retry(PATH_UPDATE_ACTION_RESULT, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "UpdateActionResult")
    }

    /// Queries `ContentAddressableStorage/FindMissingBlobs` in chunks to stay below gRPC message caps.
    pub fn find_missing_blobs(&self, digests: &[Digest]) -> Result<Vec<Digest>> {
        if digests.is_empty() {
            return Ok(Vec::new());
        }
        let mut missing = Vec::new();
        for chunk in digests.chunks(FIND_MISSING_CHUNK_SIZE) {
            let mut req = Vec::new();
            encode_string_field(&mut req, 1, &self.instance_name);
            for digest in chunk {
                encode_digest_field(&mut req, 2, digest);
            }
            let resp = self.unary_with_retry(PATH_FIND_MISSING_BLOBS, &req)?;
            ensure_grpc_ok(resp.status, &resp.message, "FindMissingBlobs")?;
            let chunk_missing = decode_find_missing_response(&resp.body)?;
            let missing_hashes: BTreeSet<&str> = chunk_missing
                .iter()
                .map(|digest| digest.sha256.as_str())
                .collect();
            for digest in chunk {
                if missing_hashes.contains(digest.sha256.as_str()) {
                    self.known_remote_blobs.remove(&digest.sha256);
                } else {
                    self.remember_remote_blob(&digest.sha256);
                }
            }
            missing.extend(chunk_missing);
        }
        Ok(missing)
    }

    /// Uploads a batch of small blobs via `ContentAddressableStorage/BatchUpdateBlobs`.
    pub fn batch_update_blobs(&self, blobs: &[(Digest, Vec<u8>)]) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        for (digest, data) in blobs {
            let mut item = Vec::new();
            encode_digest_field(&mut item, 1, digest);
            encode_bytes_field(&mut item, 2, data);
            encode_message_field(&mut req, 2, &item);
        }
        let resp = self.unary_with_retry(PATH_BATCH_UPDATE_BLOBS, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "BatchUpdateBlobs")?;
        verify_batch_update_response(&resp.body)?;
        for (digest, _) in blobs {
            self.remember_remote_blob(&digest.sha256);
        }
        Ok(())
    }

    /// Fetches blobs concurrently via `BatchReadBlobs` and `ByteStream/Read`.
    pub fn batch_get_blobs(&self, digests: &[Digest]) -> Result<BTreeMap<String, Vec<u8>>> {
        if digests.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.ensure_capabilities()?;
        let tasks = self.plan_download_tasks(digests);
        let results = Mutex::new(BTreeMap::new());
        run_bounded_parallel(&tasks, |task| match task {
            DownloadTask::Stream(digest) => {
                if let Some(bytes) = self.get_blob_stream(digest)? {
                    results.lock().insert(digest.sha256.clone(), bytes);
                }
                Ok(())
            }
            DownloadTask::Batch(batch) => {
                let mut local_map = BTreeMap::new();
                self.read_small_batch(batch, &mut local_map)?;
                results.lock().extend(local_map);
                Ok(())
            }
        })?;
        Ok(results.into_inner())
    }

    /// Downloads missing blobs concurrently into `local`, streaming large blobs directly to disk.
    pub fn batch_download_to_local(&self, digests: &[Digest], local: &LocalCache) -> Result<bool> {
        if digests.is_empty() {
            return Ok(true);
        }
        self.ensure_capabilities()?;
        let tasks = self.plan_download_tasks(digests);
        let all_found = AtomicBool::new(true);
        run_bounded_parallel(&tasks, |task| match task {
            DownloadTask::Stream(digest) => {
                if !self.get_blob_stream_to_local(digest, local)? {
                    all_found.store(false, Ordering::Release);
                }
                Ok(())
            }
            DownloadTask::Batch(batch) => {
                let mut local_map = BTreeMap::new();
                self.read_small_batch(batch, &mut local_map)?;
                for digest in batch {
                    let Some(bytes) = local_map.get(&digest.sha256) else {
                        all_found.store(false, Ordering::Release);
                        continue;
                    };
                    local.put_bytes(bytes)?;
                }
                Ok(())
            }
        })?;
        Ok(all_found.load(Ordering::Acquire))
    }

    /// Fetches a single blob directly into `local`, streaming large blobs without full-RAM buffering.
    pub fn get_blob_to_local(&self, digest: &Digest, local: &LocalCache) -> Result<bool> {
        self.ensure_capabilities()?;
        if digest.size_bytes >= self.stream_threshold()
            || batch_entry_cost(digest) > self.max_batch_limit()
        {
            return self.get_blob_stream_to_local(digest, local);
        }
        let mut map = BTreeMap::new();
        self.read_small_batch(slice::from_ref(digest), &mut map)?;
        let Some(bytes) = map.get(&digest.sha256) else {
            return Ok(false);
        };
        local.put_bytes(bytes)?;
        Ok(true)
    }

    /// Reads a single blob, automatically choosing `ByteStream/Read` when exceeding batch limits.
    pub fn get_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        self.ensure_capabilities()?;
        if digest.size_bytes >= self.stream_threshold()
            || batch_entry_cost(digest) > self.max_batch_limit()
        {
            return self.get_blob_stream(digest);
        }
        let mut map = BTreeMap::new();
        self.read_small_batch(slice::from_ref(digest), &mut map)?;
        Ok(map.remove(&digest.sha256))
    }

    /// Uploads a single in-memory blob via `BatchUpdateBlobs` or chunked `ByteStream/Write`.
    pub fn put_blob(&self, digest: &Digest, data: &[u8]) -> Result<()> {
        self.ensure_capabilities()?;
        if digest.size_bytes >= self.stream_threshold()
            || batch_entry_cost(digest) > self.max_batch_limit()
        {
            return self.put_blob_stream(digest, data);
        }
        self.batch_update_blobs(&[(digest.clone(), data.to_vec())])
    }

    /// Streams a file via `ByteStream/Write` in 256 KiB chunks when exceeding batch limits.
    pub fn put_blob_from_file(&self, digest: &Digest, path: &Path) -> Result<()> {
        self.ensure_capabilities()?;
        if digest.size_bytes < self.stream_threshold()
            && batch_entry_cost(digest) <= self.max_batch_limit()
        {
            let bytes = fs::read(path)?;
            return self.batch_update_blobs(&[(digest.clone(), bytes)]);
        }
        let resource = RefCell::new(self.upload_resource_name(digest));
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let state = RefCell::new((file, 0u64, false));
        let mut buffer = vec![0u8; BYTESTREAM_CHUNK_BYTES];
        let resp = retry_unavailable(
            || {
                let mut guard = state.borrow_mut();
                guard.0.seek(SeekFrom::Start(0))?;
                guard.1 = 0;
                guard.2 = false;
                *resource.borrow_mut() = self.upload_resource_name(digest);
                Ok(())
            },
            || {
                self.pool.client_stream_fn(
                    PATH_BYTESTREAM_WRITE,
                    || {
                        let mut guard = state.borrow_mut();
                        guard.0.seek(SeekFrom::Start(0))?;
                        guard.1 = 0;
                        guard.2 = false;
                        *resource.borrow_mut() = self.upload_resource_name(digest);
                        Ok(())
                    },
                    || {
                        let mut guard = state.borrow_mut();
                        if guard.2 {
                            return Ok(None);
                        }
                        let count = guard.0.read(&mut buffer)?;
                        if count == 0 && guard.1 < digest.size_bytes {
                            bail!(
                                "file '{}' truncated during ByteStream/Write ({} < {})",
                                path.display(),
                                guard.1,
                                digest.size_bytes
                            );
                        }
                        let next_offset = guard.1 + count as u64;
                        let finish = next_offset >= digest.size_bytes || count == 0;
                        let req = encode_write_request(
                            &resource.borrow(),
                            guard.1,
                            finish,
                            &buffer[..count],
                        );
                        guard.1 = next_offset;
                        if finish {
                            guard.2 = true;
                        }
                        Ok(Some(req))
                    },
                )
            },
            |resp| resp.status,
        )?;
        ensure_grpc_ok(resp.status, &resp.message, "ByteStream/Write")?;
        self.remember_remote_blob(&digest.sha256);
        Ok(())
    }

    fn max_batch_limit(&self) -> u64 {
        self.max_batch_bytes.load(Ordering::Relaxed)
    }

    fn stream_threshold(&self) -> u64 {
        BYTESTREAM_THRESHOLD_BYTES.min(self.max_batch_limit())
    }

    fn plan_download_tasks(&self, digests: &[Digest]) -> Vec<DownloadTask> {
        let threshold = self.stream_threshold();
        let max_batch = self.max_batch_limit();
        let mut tasks = Vec::new();
        let mut small = Vec::new();
        let mut small_bytes = 0u64;
        for digest in digests {
            let entry_cost = batch_entry_cost(digest);
            if digest.size_bytes >= threshold || entry_cost > max_batch {
                tasks.push(DownloadTask::Stream(digest.clone()));
                continue;
            }
            if !small.is_empty() && small_bytes.saturating_add(entry_cost) > max_batch {
                tasks.push(DownloadTask::Batch(mem::take(&mut small)));
                small_bytes = 0;
            }
            small_bytes = small_bytes.saturating_add(entry_cost);
            small.push(digest.clone());
        }
        if !small.is_empty() {
            tasks.push(DownloadTask::Batch(small));
        }
        tasks
    }

    fn get_blob_stream_to_local(&self, digest: &Digest, local: &LocalCache) -> Result<bool> {
        let resource = self.read_resource_name(digest);
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &resource);
        let writer = RefCell::new(local.begin_blob_stream(digest)?);
        let status = retry_unavailable(
            || writer.borrow_mut().reset(),
            || {
                self.pool.server_stream_fn(
                    PATH_BYTESTREAM_READ,
                    &req,
                    || writer.borrow_mut().reset(),
                    |chunk| {
                        let slice = decode_bytestream_read_response(chunk)?;
                        writer.borrow_mut().write_chunk(&slice)
                    },
                )
            },
            |st| st.code,
        )?;
        if status.code == GRPC_NOT_FOUND {
            self.known_remote_blobs.remove(&digest.sha256);
            return Ok(false);
        }
        ensure_grpc_ok(status.code, &status.message, "ByteStream/Read")?;
        writer.into_inner().finish()?;
        self.remember_remote_blob(&digest.sha256);
        Ok(true)
    }

    fn read_small_batch(
        &self,
        digests: &[Digest],
        out: &mut BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        for digest in digests {
            encode_digest_field(&mut req, 2, digest);
        }
        let resp = self.unary_with_retry(PATH_BATCH_READ_BLOBS, &req)?;
        if resp.status == GRPC_NOT_FOUND {
            for digest in digests {
                self.known_remote_blobs.remove(&digest.sha256);
            }
            return Ok(());
        }
        ensure_grpc_ok(resp.status, &resp.message, "BatchReadBlobs")?;
        for item in decode_batch_read_response(&resp.body)? {
            if item.code == GRPC_NOT_FOUND {
                self.known_remote_blobs.remove(&item.digest.sha256);
                continue;
            }
            ensure_grpc_ok(item.code, &item.message, "BatchReadBlobs item")?;
            verify_blob_integrity(&item.digest, &item.data)?;
            self.remember_remote_blob(&item.digest.sha256);
            out.insert(item.digest.sha256, item.data);
        }
        Ok(())
    }

    fn get_blob_stream(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let resource = self.read_resource_name(digest);
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &resource);
        let data = RefCell::new(Vec::with_capacity(
            digest.size_bytes.min(16 * 1024 * 1024) as usize
        ));
        let status = retry_unavailable(
            || {
                data.borrow_mut().clear();
                Ok(())
            },
            || {
                self.pool.server_stream_fn(
                    PATH_BYTESTREAM_READ,
                    &req,
                    || {
                        data.borrow_mut().clear();
                        Ok(())
                    },
                    |chunk| {
                        let slice = decode_bytestream_read_response(chunk)?;
                        data.borrow_mut().extend_from_slice(&slice);
                        Ok(())
                    },
                )
            },
            |st| st.code,
        )?;
        if status.code == GRPC_NOT_FOUND {
            self.known_remote_blobs.remove(&digest.sha256);
            return Ok(None);
        }
        ensure_grpc_ok(status.code, &status.message, "ByteStream/Read")?;
        let bytes = data.into_inner();
        verify_blob_integrity(digest, &bytes)?;
        self.remember_remote_blob(&digest.sha256);
        Ok(Some(bytes))
    }

    fn put_blob_stream(&self, digest: &Digest, data: &[u8]) -> Result<()> {
        let resource = RefCell::new(self.upload_resource_name(digest));
        let state = RefCell::new((0usize, false));
        let resp = retry_unavailable(
            || {
                *state.borrow_mut() = (0, false);
                *resource.borrow_mut() = self.upload_resource_name(digest);
                Ok(())
            },
            || {
                self.pool.client_stream_fn(
                    PATH_BYTESTREAM_WRITE,
                    || {
                        *state.borrow_mut() = (0, false);
                        *resource.borrow_mut() = self.upload_resource_name(digest);
                        Ok(())
                    },
                    || {
                        let mut guard = state.borrow_mut();
                        if guard.1 {
                            return Ok(None);
                        }
                        let offset = guard.0;
                        let end = (offset + BYTESTREAM_CHUNK_BYTES).min(data.len());
                        let finish = end == data.len();
                        let req = encode_write_request(
                            &resource.borrow(),
                            offset as u64,
                            finish,
                            &data[offset..end],
                        );
                        guard.0 = end;
                        if finish {
                            guard.1 = true;
                        }
                        Ok(Some(req))
                    },
                )
            },
            |resp| resp.status,
        )?;
        ensure_grpc_ok(resp.status, &resp.message, "ByteStream/Write")?;
        self.remember_remote_blob(&digest.sha256);
        Ok(())
    }

    fn unary_with_retry(&self, path: &str, request: &[u8]) -> Result<GrpcResponse> {
        retry_unavailable(
            || Ok(()),
            || self.pool.unary(path, request),
            |resp| resp.status,
        )
    }

    fn read_resource_name(&self, digest: &Digest) -> String {
        if self.instance_name.is_empty() {
            return format!("blobs/{}/{}", digest.sha256, digest.size_bytes);
        }
        format!(
            "{}/blobs/{}/{}",
            self.instance_name, digest.sha256, digest.size_bytes
        )
    }

    fn upload_resource_name(&self, digest: &Digest) -> String {
        let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let uuid = format!("weld-{}-{}-{seq}", process::id(), process_upload_nonce());
        if self.instance_name.is_empty() {
            return format!(
                "uploads/{uuid}/blobs/{}/{}",
                digest.sha256, digest.size_bytes
            );
        }
        format!(
            "{}/uploads/{uuid}/blobs/{}/{}",
            self.instance_name, digest.sha256, digest.size_bytes
        )
    }
}

fn retry_unavailable<T>(
    mut reset: impl FnMut() -> Result<()>,
    mut op: impl FnMut() -> Result<T>,
    status_of: impl Fn(&T) -> i32,
) -> Result<T> {
    let mut attempt = 0usize;
    loop {
        let value = op()?;
        if status_of(&value) != GRPC_UNAVAILABLE || attempt >= UNAVAILABLE_BACKOFF_MS.len() {
            return Ok(value);
        }
        thread::sleep(Duration::from_millis(UNAVAILABLE_BACKOFF_MS[attempt]));
        attempt += 1;
        reset()?;
    }
}

fn process_upload_nonce() -> &'static str {
    UPLOAD_NONCE.get_or_init(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let seq_addr = &UPLOAD_SEQ as *const AtomicU64 as usize;
        let seed = format!(
            "{}:{}:{}:{seq_addr}",
            process::id(),
            now.as_secs(),
            now.subsec_nanos()
        );
        sha256_bytes(seed.as_bytes())[..32].to_string()
    })
}

struct UploadCandidates {
    tree_digests: BTreeMap<String, Digest>,
    tree_by_hash: BTreeMap<String, Vec<u8>>,
    all_digests: Vec<Digest>,
}

fn collect_upload_candidates(result: &ActionResultValue) -> Result<UploadCandidates> {
    let mut tree_digests = BTreeMap::new();
    let mut tree_by_hash = BTreeMap::new();
    let mut candidates: BTreeMap<String, Digest> = BTreeMap::new();
    for (path, value) in &result.outputs {
        match value {
            ArtifactValue::File { digest, .. } => {
                candidates.insert(digest.sha256.clone(), digest.clone());
            }
            ArtifactValue::Directory { manifest } => {
                let (tree_bytes, tree_digest) = encode_reapi_tree(manifest)?;
                candidates.insert(tree_digest.sha256.clone(), tree_digest.clone());
                tree_digests.insert(path.clone(), tree_digest.clone());
                tree_by_hash.insert(tree_digest.sha256, tree_bytes);
                for entry in manifest.entries.iter() {
                    if entry.symlink_target.is_none() {
                        candidates.insert(entry.digest.sha256.clone(), entry.digest.clone());
                    }
                }
            }
        }
    }
    Ok(UploadCandidates {
        tree_digests,
        tree_by_hash,
        all_digests: candidates.into_values().collect(),
    })
}

fn encode_write_request(resource: &str, offset: u64, finish: bool, chunk: &[u8]) -> Vec<u8> {
    let mut req = Vec::new();
    encode_string_field(&mut req, 1, resource);
    encode_varint_field(&mut req, 2, offset);
    encode_bool_field(&mut req, 3, finish);
    encode_bytes_field(&mut req, 10, chunk);
    req
}

fn batch_entry_cost(digest: &Digest) -> u64 {
    digest.size_bytes.saturating_add(BATCH_ENTRY_OVERHEAD_BYTES)
}

fn verify_blob_integrity(digest: &Digest, data: &[u8]) -> Result<()> {
    if data.len() as u64 != digest.size_bytes || sha256_bytes(data) != digest.sha256 {
        bail!(
            "REAPI blob integrity mismatch for '{}' (expected {} bytes, got {} bytes)",
            digest.sha256,
            digest.size_bytes,
            data.len()
        );
    }
    Ok(())
}

fn run_bounded_parallel<T: Sync>(
    tasks: &[T],
    worker: impl Fn(&T) -> Result<()> + Sync,
) -> Result<()> {
    if tasks.len() <= 1 {
        for task in tasks {
            worker(task)?;
        }
        return Ok(());
    }
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let worker_count = MAX_CONCURRENT_TRANSFERS.min(tasks.len());
    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                while !failed.load(Ordering::Acquire) {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(task) = tasks.get(idx) else {
                        break;
                    };
                    if let Err(err) = worker(task) {
                        failed.store(true, Ordering::Release);
                        let mut guard = first_err.lock();
                        if guard.is_none() {
                            *guard = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some(err) = first_err.into_inner() {
        return Err(err);
    }
    Ok(())
}

fn normalize_endpoint(address: &str) -> Result<String> {
    let stripped = address
        .strip_prefix("http://")
        .or_else(|| address.strip_prefix("grpc://"))
        .unwrap_or(address)
        .trim_end_matches('/');
    if stripped.is_empty() || !stripped.contains(':') {
        bail!("invalid REAPI address '{address}': expected host:port");
    }
    Ok(stripped.to_string())
}

#[cfg(test)]
#[path = "../../tests/unit_reapi.rs"]
mod tests;
