use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::cache::h2c::H2cPool;
use crate::cache::local::LocalCache;
use crate::fs_util::sha256_bytes;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::normalize_rel_path;

const GRPC_OK: i32 = 0;
const GRPC_NOT_FOUND: i32 = 5;
const BYTESTREAM_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const BYTESTREAM_CHUNK_BYTES: usize = 256 * 1024;
const DEFAULT_MAX_BATCH_BYTES: u64 = 2 * 1024 * 1024;
const DIGEST_FUNCTION_SHA256: u64 = 1;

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

/// Advertised REAPI v2 server cache capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub supports_sha256: bool,
    pub max_batch_total_size_bytes: u64,
}

/// Pure-Rust cleartext HTTP/2 (`h2c`) gRPC client for REAPI v2 (`package-cache`).
pub struct ReapiClient {
    pool: H2cPool,
    instance_name: String,
    max_batch_bytes: u64,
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
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
        })
    }

    /// Queries `Capabilities/GetCapabilities` from the remote REAPI v2 endpoint.
    pub fn get_capabilities(&self) -> Result<ServerCapabilities> {
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &self.instance_name);
        let resp = self.pool.unary(PATH_GET_CAPABILITIES, &req)?;
        ensure_grpc_ok(resp.status, &resp.message, "GetCapabilities")?;
        decode_server_capabilities(&resp.body)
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
        let mut tree_blobs: BTreeMap<String, (Digest, Vec<u8>)> = BTreeMap::new();
        let mut candidate_digests: BTreeMap<String, Digest> = BTreeMap::new();
        for (path, value) in &result.outputs {
            match value {
                ArtifactValue::File { digest, .. } => {
                    candidate_digests.insert(digest.sha256.clone(), digest.clone());
                }
                ArtifactValue::Directory { manifest } => {
                    let (tree_bytes, tree_digest) = encode_reapi_tree(manifest)?;
                    candidate_digests.insert(tree_digest.sha256.clone(), tree_digest.clone());
                    tree_blobs.insert(path.clone(), (tree_digest, tree_bytes));
                    for entry in &manifest.entries {
                        if entry.symlink_target.is_none() {
                            candidate_digests
                                .insert(entry.digest.sha256.clone(), entry.digest.clone());
                        }
                    }
                }
            }
        }
        let all_digests: Vec<Digest> = candidate_digests.into_values().collect();
        let missing = self.find_missing_blobs(&all_digests)?;
        let mut small_batch: Vec<(Digest, Vec<u8>)> = Vec::new();
        let mut batch_bytes = 0u64;
        let tree_by_hash: BTreeMap<String, (Digest, Vec<u8>)> = tree_blobs
            .values()
            .map(|(digest, bytes)| (digest.sha256.clone(), (digest.clone(), bytes.clone())))
            .collect();
        for digest in &missing {
            if let Some((_, bytes)) = tree_by_hash.get(&digest.sha256) {
                if digest.size_bytes >= BYTESTREAM_THRESHOLD_BYTES {
                    self.put_blob_stream(digest, bytes)?;
                    continue;
                }
                self.flush_batch_if_full(digest.size_bytes, &mut small_batch, &mut batch_bytes)?;
                batch_bytes += digest.size_bytes;
                small_batch.push((digest.clone(), bytes.clone()));
                continue;
            }
            let Some(blob_path) = local.verified_blob_path(&digest.sha256)? else {
                bail!(
                    "missing local CAS blob '{}' while uploading action result",
                    digest.sha256
                );
            };
            if digest.size_bytes >= BYTESTREAM_THRESHOLD_BYTES {
                self.put_blob_from_file(digest, &blob_path)?;
                continue;
            }
            let bytes = std::fs::read(&blob_path)?;
            self.flush_batch_if_full(digest.size_bytes, &mut small_batch, &mut batch_bytes)?;
            batch_bytes += digest.size_bytes;
            small_batch.push((digest.clone(), bytes));
        }
        if !small_batch.is_empty() {
            self.batch_update_blobs(&small_batch)?;
        }
        let tree_digests: BTreeMap<String, Digest> = tree_blobs
            .into_iter()
            .map(|(path, (digest, _))| (path, digest))
            .collect();
        self.update_action_result(action_digest, result, &tree_digests)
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
        for digest in digests {
            if digest.size_bytes >= BYTESTREAM_THRESHOLD_BYTES {
                if let Some(bytes) = self.get_blob_stream(digest)? {
                    out.insert(digest.sha256.clone(), bytes);
                }
                continue;
            }
            if !small.is_empty() && small_bytes + digest.size_bytes > self.max_batch_bytes {
                self.read_small_batch(&small, &mut out)?;
                small.clear();
                small_bytes = 0;
            }
            small_bytes += digest.size_bytes;
            small.push(digest.clone());
        }
        if !small.is_empty() {
            self.read_small_batch(&small, &mut out)?;
        }
        Ok(out)
    }

    /// Reads a single blob, automatically choosing `ByteStream/Read` for blobs `>= 2 MiB`.
    pub fn get_blob(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        if digest.size_bytes >= BYTESTREAM_THRESHOLD_BYTES {
            return self.get_blob_stream(digest);
        }
        let mut map = BTreeMap::new();
        self.read_small_batch(std::slice::from_ref(digest), &mut map)?;
        Ok(map.remove(&digest.sha256))
    }

    /// Uploads a single in-memory blob via `BatchUpdateBlobs` or chunked `ByteStream/Write`.
    pub fn put_blob(&self, digest: &Digest, data: &[u8]) -> Result<()> {
        if digest.size_bytes >= BYTESTREAM_THRESHOLD_BYTES {
            return self.put_blob_stream(digest, data);
        }
        self.batch_update_blobs(&[(digest.clone(), data.to_vec())])
    }

    /// Streams a file >= 2 MiB via `ByteStream/Write` in 256 KiB chunks.
    pub fn put_blob_from_file(&self, digest: &Digest, path: &Path) -> Result<()> {
        if digest.size_bytes < BYTESTREAM_THRESHOLD_BYTES {
            let bytes = std::fs::read(path)?;
            return self.batch_update_blobs(&[(digest.clone(), bytes)]);
        }
        let resource = self.upload_resource_name(digest);
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut buffer = vec![0u8; BYTESTREAM_CHUNK_BYTES];
        let mut offset = 0u64;
        let resp = self.pool.client_stream_fn(PATH_BYTESTREAM_WRITE, || {
            let count = file.read(&mut buffer)?;
            if count == 0 && offset > 0 {
                return Ok(None);
            }
            let finish = offset + count as u64 >= digest.size_bytes || count == 0;
            let mut req = Vec::new();
            encode_string_field(&mut req, 1, &resource);
            encode_varint_field(&mut req, 2, offset);
            encode_bool_field(&mut req, 3, finish);
            encode_bytes_field(&mut req, 10, &buffer[..count]);
            offset += count as u64;
            Ok(Some(req))
        })?;
        ensure_grpc_ok(resp.status, &resp.message, "ByteStream/Write")
    }

    fn flush_batch_if_full(
        &self,
        next_size: u64,
        batch: &mut Vec<(Digest, Vec<u8>)>,
        batch_bytes: &mut u64,
    ) -> Result<()> {
        if !batch.is_empty() && *batch_bytes + next_size > self.max_batch_bytes {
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
        for (digest, data, code) in decode_batch_read_response(&resp.body)? {
            if code == GRPC_OK && sha256_bytes(&data) == digest.sha256 {
                out.insert(digest.sha256, data);
            }
        }
        Ok(())
    }

    fn get_blob_stream(&self, digest: &Digest) -> Result<Option<Vec<u8>>> {
        let resource = self.read_resource_name(digest);
        let mut req = Vec::new();
        encode_string_field(&mut req, 1, &resource);
        let mut data = Vec::with_capacity(digest.size_bytes.min(16 * 1024 * 1024) as usize);
        let status = self
            .pool
            .server_stream_each(PATH_BYTESTREAM_READ, &req, |chunk| {
                let slice = decode_bytestream_read_response(chunk)?;
                data.extend_from_slice(&slice);
                Ok(())
            })?;
        if status.code == GRPC_NOT_FOUND {
            return Ok(None);
        }
        ensure_grpc_ok(status.code, &status.message, "ByteStream/Read")?;
        if sha256_bytes(&data) != digest.sha256 || data.len() as u64 != digest.size_bytes {
            return Ok(None);
        }
        Ok(Some(data))
    }

    fn put_blob_stream(&self, digest: &Digest, data: &[u8]) -> Result<()> {
        let resource = self.upload_resource_name(digest);
        let mut offset = 0usize;
        let resp = self.pool.client_stream_fn(PATH_BYTESTREAM_WRITE, || {
            if offset >= data.len() && offset > 0 {
                return Ok(None);
            }
            let end = (offset + BYTESTREAM_CHUNK_BYTES).min(data.len());
            let finish = end == data.len();
            let mut req = Vec::new();
            encode_string_field(&mut req, 1, &resource);
            encode_varint_field(&mut req, 2, offset as u64);
            encode_bool_field(&mut req, 3, finish);
            encode_bytes_field(&mut req, 10, &data[offset..end]);
            offset = end;
            if data.is_empty() {
                offset = 1;
            }
            Ok(Some(req))
        })?;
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
        let uuid = format!("weld-{}-{seq}", std::process::id());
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

/// Serializes a `TreeManifest` into a REAPI v2 `Tree` protobuf blob and returns its digest.
pub(crate) fn encode_reapi_tree(manifest: &TreeManifest) -> Result<(Vec<u8>, Digest)> {
    let mut root = FolderNode::default();
    for entry in &manifest.entries {
        let rel = normalize_rel_path(&entry.rel_path)?;
        let parts: Vec<&str> = rel.split('/').collect();
        root.insert(&parts, entry);
    }
    let mut children = Vec::new();
    let root_bytes = root.encode_directory(&mut children);
    let mut tree_bytes = Vec::new();
    encode_message_field(&mut tree_bytes, 1, &root_bytes);
    for child in &children {
        encode_message_field(&mut tree_bytes, 2, child);
    }
    let digest = Digest {
        sha256: sha256_bytes(&tree_bytes),
        size_bytes: tree_bytes.len() as u64,
    };
    Ok((tree_bytes, digest))
}

/// Decodes a serialized REAPI v2 `Tree` protobuf blob back into a deterministic `TreeManifest`.
pub(crate) fn decode_reapi_tree(bytes: &[u8]) -> Result<TreeManifest> {
    let mut reader = ProtoReader::new(bytes);
    let mut root_bytes: Option<&[u8]> = None;
    let mut children_by_hash: BTreeMap<String, &[u8]> = BTreeMap::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => root_bytes = Some(raw),
            (2, WireValue::Bytes(raw)) => {
                children_by_hash.insert(sha256_bytes(raw), raw);
            }
            _ => {}
        }
    }
    let root = root_bytes.ok_or_else(|| anyhow!("REAPI Tree missing root Directory"))?;
    let mut entries = Vec::new();
    collect_directory_entries(root, "", &children_by_hash, &mut entries)?;
    Ok(TreeManifest::from_entries(entries))
}

#[derive(Default)]
struct FolderNode {
    files: BTreeMap<String, (Digest, bool)>,
    symlinks: BTreeMap<String, String>,
    dirs: BTreeMap<String, FolderNode>,
}

impl FolderNode {
    fn insert(&mut self, parts: &[&str], entry: &TreeEntry) {
        let Some((head, tail)) = parts.split_first() else {
            return;
        };
        if !tail.is_empty() {
            self.dirs
                .entry((*head).to_string())
                .or_default()
                .insert(tail, entry);
            return;
        }
        if let Some(target) = &entry.symlink_target {
            self.symlinks.insert((*head).to_string(), target.clone());
            return;
        }
        self.files.insert(
            (*head).to_string(),
            (entry.digest.clone(), entry.executable),
        );
    }

    fn encode_directory(&self, children: &mut Vec<Vec<u8>>) -> Vec<u8> {
        let mut dir_bytes = Vec::new();
        for (name, (digest, executable)) in &self.files {
            let mut node = Vec::new();
            encode_string_field(&mut node, 1, name);
            encode_digest_field(&mut node, 2, digest);
            encode_bool_field(&mut node, 4, *executable);
            encode_message_field(&mut dir_bytes, 1, &node);
        }
        for (name, child) in &self.dirs {
            let child_bytes = child.encode_directory(children);
            let child_digest = Digest {
                sha256: sha256_bytes(&child_bytes),
                size_bytes: child_bytes.len() as u64,
            };
            children.push(child_bytes);
            let mut node = Vec::new();
            encode_string_field(&mut node, 1, name);
            encode_digest_field(&mut node, 2, &child_digest);
            encode_message_field(&mut dir_bytes, 2, &node);
        }
        for (name, target) in &self.symlinks {
            let mut node = Vec::new();
            encode_string_field(&mut node, 1, name);
            encode_string_field(&mut node, 2, target);
            encode_message_field(&mut dir_bytes, 3, &node);
        }
        dir_bytes
    }
}

fn collect_directory_entries(
    dir_bytes: &[u8],
    prefix: &str,
    children: &BTreeMap<String, &[u8]>,
    out: &mut Vec<TreeEntry>,
) -> Result<()> {
    let mut reader = ProtoReader::new(dir_bytes);
    while let Some((field, value)) = reader.next_field()? {
        let WireValue::Bytes(raw) = value else {
            continue;
        };
        match field {
            1 => {
                let (name, digest, executable) = decode_file_node(raw)?;
                out.push(TreeEntry {
                    rel_path: join_tree_path(prefix, &name),
                    digest,
                    executable,
                    symlink_target: None,
                });
            }
            2 => {
                let (name, digest) = decode_dir_node(raw)?;
                let child = children.get(&digest.sha256).ok_or_else(|| {
                    anyhow!("REAPI Tree missing child directory '{}'", digest.sha256)
                })?;
                collect_directory_entries(child, &join_tree_path(prefix, &name), children, out)?;
            }
            3 => {
                let (name, target) = decode_symlink_node(raw)?;
                out.push(TreeEntry {
                    rel_path: join_tree_path(prefix, &name),
                    digest: Digest {
                        sha256: sha256_bytes(target.as_bytes()),
                        size_bytes: target.len() as u64,
                    },
                    executable: false,
                    symlink_target: Some(target),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn join_tree_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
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

fn ensure_grpc_ok(code: i32, message: &str, rpc: &str) -> Result<()> {
    if code == GRPC_OK {
        return Ok(());
    }
    bail!("REAPI {rpc} failed (grpc-status {code}): {message}")
}

struct DecodedActionResult {
    files: Vec<(String, Digest, bool)>,
    directories: Vec<(String, Digest)>,
}

fn encode_action_result(
    result: &ActionResultValue,
    tree_digests: &BTreeMap<String, Digest>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (path, value) in &result.outputs {
        match value {
            ArtifactValue::File { digest, executable } => {
                let mut file_msg = Vec::new();
                encode_string_field(&mut file_msg, 1, path);
                encode_digest_field(&mut file_msg, 2, digest);
                encode_bool_field(&mut file_msg, 4, *executable);
                encode_message_field(&mut out, 2, &file_msg);
            }
            ArtifactValue::Directory { .. } => {
                let tree_digest = tree_digests
                    .get(path)
                    .ok_or_else(|| anyhow!("missing tree_digest for output directory '{path}'"))?;
                let mut dir_msg = Vec::new();
                encode_string_field(&mut dir_msg, 1, path);
                encode_digest_field(&mut dir_msg, 3, tree_digest);
                encode_message_field(&mut out, 4, &dir_msg);
            }
        }
    }
    Ok(out)
}

fn decode_action_result(bytes: &[u8]) -> Result<DecodedActionResult> {
    let mut reader = ProtoReader::new(bytes);
    let mut files = Vec::new();
    let mut directories = Vec::new();
    while let Some((field, value)) = reader.next_field()? {
        let WireValue::Bytes(raw) = value else {
            continue;
        };
        match field {
            2 => files.push(decode_output_file(raw)?),
            4 => directories.push(decode_output_directory(raw)?),
            _ => {}
        }
    }
    Ok(DecodedActionResult { files, directories })
}

fn decode_server_capabilities(bytes: &[u8]) -> Result<ServerCapabilities> {
    let mut reader = ProtoReader::new(bytes);
    let mut supports_sha256 = false;
    let mut max_batch_total_size_bytes = DEFAULT_MAX_BATCH_BYTES;
    while let Some((field, value)) = reader.next_field()? {
        if field == 1
            && let WireValue::Bytes(cache_caps) = value
        {
            let mut caps = ProtoReader::new(cache_caps);
            while let Some((cap_field, cap_value)) = caps.next_field()? {
                match (cap_field, cap_value) {
                    (1, WireValue::Varint(func)) if func == DIGEST_FUNCTION_SHA256 => {
                        supports_sha256 = true;
                    }
                    (1, WireValue::Bytes(packed)) => {
                        let mut packed_reader = ProtoReader::new(packed);
                        while let Some(func) = packed_reader.read_varint_opt()? {
                            if func == DIGEST_FUNCTION_SHA256 {
                                supports_sha256 = true;
                            }
                        }
                    }
                    (3, WireValue::Varint(max_bytes)) if max_bytes > 0 => {
                        max_batch_total_size_bytes = max_bytes;
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(ServerCapabilities {
        supports_sha256,
        max_batch_total_size_bytes,
    })
}

fn decode_find_missing_response(bytes: &[u8]) -> Result<Vec<Digest>> {
    let mut reader = ProtoReader::new(bytes);
    let mut missing = Vec::new();
    while let Some((field, value)) = reader.next_field()? {
        if field == 2
            && let WireValue::Bytes(raw) = value
        {
            missing.push(decode_digest(raw)?);
        }
    }
    Ok(missing)
}

fn verify_batch_update_response(bytes: &[u8]) -> Result<()> {
    let mut reader = ProtoReader::new(bytes);
    while let Some((field, value)) = reader.next_field()? {
        if field == 1
            && let WireValue::Bytes(item) = value
        {
            let mut item_reader = ProtoReader::new(item);
            while let Some((item_field, item_value)) = item_reader.next_field()? {
                if item_field == 2
                    && let WireValue::Bytes(status_bytes) = item_value
                {
                    let (code, message) = decode_rpc_status(status_bytes)?;
                    ensure_grpc_ok(code, &message, "BatchUpdateBlobs item")?;
                }
            }
        }
    }
    Ok(())
}

fn decode_batch_read_response(bytes: &[u8]) -> Result<Vec<(Digest, Vec<u8>, i32)>> {
    let mut reader = ProtoReader::new(bytes);
    let mut items = Vec::new();
    while let Some((field, value)) = reader.next_field()? {
        if field == 1
            && let WireValue::Bytes(raw) = value
        {
            let mut item_reader = ProtoReader::new(raw);
            let mut digest = None;
            let mut data = Vec::new();
            let mut code = GRPC_OK;
            while let Some((item_field, item_value)) = item_reader.next_field()? {
                match (item_field, item_value) {
                    (1, WireValue::Bytes(d)) => digest = Some(decode_digest(d)?),
                    (2, WireValue::Bytes(b)) => data = b.to_vec(),
                    (3, WireValue::Bytes(s)) => code = decode_rpc_status(s)?.0,
                    _ => {}
                }
            }
            if let Some(d) = digest {
                items.push((d, data, code));
            }
        }
    }
    Ok(items)
}

fn decode_bytestream_read_response(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut reader = ProtoReader::new(bytes);
    let mut data = Vec::new();
    while let Some((field, value)) = reader.next_field()? {
        if field == 10
            && let WireValue::Bytes(chunk) = value
        {
            data.extend_from_slice(chunk);
        }
    }
    Ok(data)
}

fn decode_output_file(bytes: &[u8]) -> Result<(String, Digest, bool)> {
    decode_file_node(bytes)
}

fn decode_output_directory(bytes: &[u8]) -> Result<(String, Digest)> {
    let mut reader = ProtoReader::new(bytes);
    let mut path = String::new();
    let mut tree_digest = None;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => path = String::from_utf8(raw.to_vec())?,
            (3, WireValue::Bytes(raw)) => tree_digest = Some(decode_digest(raw)?),
            _ => {}
        }
    }
    let digest =
        tree_digest.ok_or_else(|| anyhow!("OutputDirectory '{path}' missing tree_digest"))?;
    Ok((path, digest))
}

fn decode_file_node(bytes: &[u8]) -> Result<(String, Digest, bool)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut digest = None;
    let mut executable = false;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = String::from_utf8(raw.to_vec())?,
            (2, WireValue::Bytes(raw)) => digest = Some(decode_digest(raw)?),
            (4, WireValue::Varint(flag)) => executable = flag != 0,
            _ => {}
        }
    }
    let d = digest.ok_or_else(|| anyhow!("FileNode/OutputFile '{name}' missing digest"))?;
    Ok((name, d, executable))
}

fn decode_dir_node(bytes: &[u8]) -> Result<(String, Digest)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut digest = None;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = String::from_utf8(raw.to_vec())?,
            (2, WireValue::Bytes(raw)) => digest = Some(decode_digest(raw)?),
            _ => {}
        }
    }
    let d = digest.ok_or_else(|| anyhow!("DirectoryNode '{name}' missing digest"))?;
    Ok((name, d))
}

fn decode_symlink_node(bytes: &[u8]) -> Result<(String, String)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut target = String::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = String::from_utf8(raw.to_vec())?,
            (2, WireValue::Bytes(raw)) => target = String::from_utf8(raw.to_vec())?,
            _ => {}
        }
    }
    Ok((name, target))
}

pub(crate) fn decode_digest(bytes: &[u8]) -> Result<Digest> {
    let mut reader = ProtoReader::new(bytes);
    let mut sha256 = String::new();
    let mut size_bytes = 0u64;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => sha256 = String::from_utf8(raw.to_vec())?,
            (2, WireValue::Varint(size)) => size_bytes = size,
            _ => {}
        }
    }
    Ok(Digest { sha256, size_bytes })
}

fn decode_rpc_status(bytes: &[u8]) -> Result<(i32, String)> {
    let mut reader = ProtoReader::new(bytes);
    let mut code = 0i32;
    let mut message = String::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Varint(val)) => code = val as i32,
            (2, WireValue::Bytes(raw)) => message = String::from_utf8(raw.to_vec())?,
            _ => {}
        }
    }
    Ok((code, message))
}

pub(crate) fn encode_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub(crate) fn encode_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    if value == 0 {
        return;
    }
    encode_varint(out, (field as u64) << 3);
    encode_varint(out, value);
}

pub(crate) fn encode_bool_field(out: &mut Vec<u8>, field: u32, value: bool) {
    if value {
        encode_varint_field(out, field, 1);
    }
}

pub(crate) fn encode_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    encode_varint(out, ((field as u64) << 3) | 2);
    encode_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

pub(crate) fn encode_string_field(out: &mut Vec<u8>, field: u32, text: &str) {
    encode_bytes_field(out, field, text.as_bytes());
}

pub(crate) fn encode_message_field(out: &mut Vec<u8>, field: u32, msg: &[u8]) {
    encode_varint(out, ((field as u64) << 3) | 2);
    encode_varint(out, msg.len() as u64);
    out.extend_from_slice(msg);
}

pub(crate) fn encode_digest_field(out: &mut Vec<u8>, field: u32, digest: &Digest) {
    let mut msg = Vec::new();
    encode_string_field(&mut msg, 1, &digest.sha256);
    encode_varint_field(&mut msg, 2, digest.size_bytes);
    encode_message_field(out, field, &msg);
}

pub(crate) enum WireValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Skipped,
}

pub(crate) struct ProtoReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn next_field(&mut self) -> Result<Option<(u32, WireValue<'a>)>> {
        let Some(tag) = self.read_varint_opt()? else {
            return Ok(None);
        };
        let field = (tag >> 3) as u32;
        let wire_type = tag & 0x07;
        let value = match wire_type {
            0 => WireValue::Varint(self.read_varint()?),
            1 => {
                self.advance(8)?;
                WireValue::Skipped
            }
            2 => {
                let len = self.read_varint()? as usize;
                let end = self
                    .pos
                    .checked_add(len)
                    .filter(|end| *end <= self.bytes.len())
                    .ok_or_else(|| anyhow!("truncated protobuf length-delimited field"))?;
                let slice = &self.bytes[self.pos..end];
                self.pos = end;
                WireValue::Bytes(slice)
            }
            5 => {
                self.advance(4)?;
                WireValue::Skipped
            }
            other => bail!("unsupported protobuf wire type {other}"),
        };
        Ok(Some((field, value)))
    }

    pub(crate) fn read_varint_opt(&mut self) -> Result<Option<u64>> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        self.read_varint().map(Some)
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let Some(&byte) = self.bytes.get(self.pos) else {
                bail!("truncated protobuf varint");
            };
            self.pos += 1;
            value |= ((byte & 0x7f) as u64) << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift >= 64 {
                bail!("protobuf varint overflow");
            }
        }
    }

    fn advance(&mut self, len: usize) -> Result<()> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| anyhow!("truncated protobuf fixed field"))?;
        self.pos = end;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit_reapi.rs"]
mod tests;
