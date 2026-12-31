use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::process;
use std::slice;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::cache::h2c::H2cPool;
use crate::cache::local::LocalCache;
use crate::cache::proto::encode_bool_field;
use crate::cache::proto::encode_bytes_field;
use crate::cache::proto::encode_message_field;
use crate::cache::proto::encode_string_field;
use crate::cache::proto::encode_varint_field;
use crate::cache::reapi_codec::DEFAULT_MAX_BATCH_BYTES;
use crate::cache::reapi_codec::GRPC_NOT_FOUND;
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

/// Pure-Rust cleartext HTTP/2 (`h2c`) gRPC client for REAPI v2 (`package-cache`).
pub struct ReapiClient {
    pool: H2cPool,
    instance_name: String,
    max_batch_bytes: AtomicU64,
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
        })
    }

    /// Queries `Capabilities/GetCapabilities` and applies the negotiated batch size limit.
    pub fn get_capabilities(&self) -> Result<ServerCapabilities> {
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        let resp = self.pool.unary(PATH_GET_CAPABILITIES, &req)?;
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
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        encode_digest_field(&mut req, 2, action_digest);
        let resp = self.pool.unary(PATH_GET_ACTION_RESULT, &req)?;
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
        for (path, tree_digest) in decoded.directories {
            let Some(tree_bytes) = self.get_blob(&tree_digest)? else {
                return Ok(None);
            };
            let manifest = decode_reapi_tree(&tree_bytes)?;
            outputs.insert(path, ArtifactValue::Directory { manifest });
        }
        Ok(Some(ActionResultValue {
            action_digest: action_digest.sha256.clone(),
            outputs,
            duration_ms: 0,
        }))
    }

    /// Uploads all missing file blobs and serialized REAPI `Tree` blobs before calling
    /// `UpdateActionResult` so `package-cache` never stores dangling references.
    pub fn upload_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
        local: &LocalCache,
    ) -> Result<()> {
        let candidates = collect_upload_candidates(result)?;
        let missing = self.find_missing_blobs(&candidates.all_digests)?;
        let threshold = self.stream_threshold();
        let mut small_batch: Vec<(Digest, Vec<u8>)> = Vec::new();
        let mut batch_bytes = 0u64;
        for digest in &missing {
            let entry_cost = batch_entry_cost(digest);
            if let Some(bytes) = candidates.tree_by_hash.get(&digest.sha256) {
                if digest.size_bytes >= threshold || entry_cost > self.max_batch_limit() {
                    self.put_blob_stream(digest, bytes)?;
                    continue;
                }
                self.flush_batch_if_full(entry_cost, &mut small_batch, &mut batch_bytes)?;
                batch_bytes = batch_bytes.saturating_add(entry_cost);
                small_batch.push((digest.clone(), bytes.clone()));
                continue;
            }
            let Some(blob_path) = local.verified_blob_path(&digest.sha256)? else {
                bail!(
                    "missing local CAS blob '{}' while uploading action result",
                    digest.sha256
                );
            };
            if digest.size_bytes >= threshold || entry_cost > self.max_batch_limit() {
                self.put_blob_from_file(digest, &blob_path)?;
                continue;
            }
            let bytes = fs::read(&blob_path)?;
            self.flush_batch_if_full(entry_cost, &mut small_batch, &mut batch_bytes)?;
            batch_bytes = batch_bytes.saturating_add(entry_cost);
            small_batch.push((digest.clone(), bytes));
        }
        if !small_batch.is_empty() {
            self.batch_update_blobs(&small_batch)?;
        }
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
        let resp = self.pool.unary(PATH_UPDATE_ACTION_RESULT, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "UpdateActionResult")
    }

    /// Queries `ContentAddressableStorage/FindMissingBlobs`.
    pub fn find_missing_blobs(&self, digests: &[Digest]) -> Result<Vec<Digest>> {
        if digests.is_empty() {
            return Ok(Vec::new());
        }
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        for digest in digests {
            encode_digest_field(&mut req, 2, digest);
        }
        let resp = self.pool.unary(PATH_FIND_MISSING_BLOBS, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "FindMissingBlobs")?;
        decode_find_missing_response(&resp.body)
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
        let resp = self.pool.unary(PATH_BATCH_UPDATE_BLOBS, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "BatchUpdateBlobs")?;
        verify_batch_update_response(&resp.body)
    }

    /// Fetches blobs using `BatchReadBlobs` for small blobs and `ByteStream/Read` for large ones.
    pub fn batch_get_blobs(&self, digests: &[Digest]) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut small = Vec::new();
        let mut small_bytes = 0u64;
        let threshold = self.stream_threshold();
        let max_batch = self.max_batch_limit();
        for digest in digests {
            let entry_cost = batch_entry_cost(digest);
            if digest.size_bytes >= threshold || entry_cost > max_batch {
                if let Some(bytes) = self.get_blob_stream(digest)? {
                    out.insert(digest.sha256.clone(), bytes);
                }
                continue;
            }
            if !small.is_empty() && small_bytes.saturating_add(entry_cost) > max_batch {
                self.read_small_batch(&small, &mut out)?;
                small.clear();
                small_bytes = 0;
            }
            small_bytes = small_bytes.saturating_add(entry_cost);
            small.push(digest.clone());
        }
        if !small.is_empty() {
            self.read_small_batch(&small, &mut out)?;
        }
        Ok(out)
    }

    /// Reads a single blob, automatically choosing `ByteStream/Read` when exceeding batch limits.
    pub fn get_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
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
        if digest.size_bytes >= self.stream_threshold()
            || batch_entry_cost(digest) > self.max_batch_limit()
        {
            return self.put_blob_stream(digest, data);
        }
        self.batch_update_blobs(&[(digest.clone(), data.to_vec())])
    }

    /// Streams a file via `ByteStream/Write` in 256 KiB chunks when exceeding batch limits.
    pub fn put_blob_from_file(&self, digest: &Digest, path: &Path) -> Result<()> {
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
        let resp = self.pool.client_stream_fn(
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
                let req =
                    encode_write_request(&resource.borrow(), guard.1, finish, &buffer[..count]);
                guard.1 = next_offset;
                if finish {
                    guard.2 = true;
                }
                Ok(Some(req))
            },
        )?;
        ensure_grpc_ok(resp.status, &resp.message, "ByteStream/Write")
    }

    fn max_batch_limit(&self) -> u64 {
        self.max_batch_bytes.load(Ordering::Relaxed)
    }

    fn stream_threshold(&self) -> u64 {
        BYTESTREAM_THRESHOLD_BYTES.min(self.max_batch_limit())
    }

    fn flush_batch_if_full(
        &self,
        next_cost: u64,
        batch: &mut Vec<(Digest, Vec<u8>)>,
        batch_bytes: &mut u64,
    ) -> Result<()> {
        if !batch.is_empty() && batch_bytes.saturating_add(next_cost) > self.max_batch_limit() {
            self.batch_update_blobs(batch)?;
            batch.clear();
            *batch_bytes = 0;
        }
        Ok(())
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
        let resp = self.pool.unary(PATH_BATCH_READ_BLOBS, &req)?;
        if resp.status == GRPC_NOT_FOUND {
            return Ok(());
        }
        ensure_grpc_ok(resp.status, &resp.message, "BatchReadBlobs")?;
        for item in decode_batch_read_response(&resp.body)? {
            if item.code == GRPC_NOT_FOUND {
                continue;
            }
            ensure_grpc_ok(item.code, &item.message, "BatchReadBlobs item")?;
            verify_blob_integrity(&item.digest, &item.data)?;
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
        let status = self.pool.server_stream_fn(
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
        )?;
        if status.code == GRPC_NOT_FOUND {
            return Ok(None);
        }
        ensure_grpc_ok(status.code, &status.message, "ByteStream/Read")?;
        let bytes = data.into_inner();
        verify_blob_integrity(digest, &bytes)?;
        Ok(Some(bytes))
    }

    fn put_blob_stream(&self, digest: &Digest, data: &[u8]) -> Result<()> {
        let resource = RefCell::new(self.upload_resource_name(digest));
        let state = RefCell::new((0usize, false));
        let resp = self.pool.client_stream_fn(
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
        )?;
        ensure_grpc_ok(resp.status, &resp.message, "ByteStream/Write")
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
        let uuid = format!("weld-{}-{seq}", process::id());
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
