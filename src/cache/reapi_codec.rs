use std::collections::BTreeMap;
use std::str;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::cache::local::validate_sha256;
use crate::cache::proto::ProtoReader;
use crate::cache::proto::WireValue;
use crate::cache::proto::encode_bool_field;
use crate::cache::proto::encode_message_field;
use crate::cache::proto::encode_string_field;
use crate::cache::proto::encode_varint;
use crate::cache::proto::encode_varint_field;
use crate::cache::proto::varint_len;
use crate::fs_util::sha256_bytes;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::TreeEntry;
use crate::model::TreeManifest;
use crate::model::label::is_normalized_rel_path;
use crate::model::label::join_repo_rel;
use crate::model::label::normalize_rel_path;
use crate::model::validate_manifest_symlinks;

pub(crate) const GRPC_OK: i32 = 0;
pub(crate) const GRPC_NOT_FOUND: i32 = 5;
pub(crate) const GRPC_UNAVAILABLE: i32 = 14;
pub(crate) const DEFAULT_MAX_BATCH_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const DIGEST_FUNCTION_SHA256: u64 = 1;
const MAX_TREE_DEPTH: usize = 128;
const MAX_TREE_ENTRIES: usize = 250_000;

/// Advertised REAPI v2 server cache capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub supports_sha256: bool,
    pub max_batch_total_size_bytes: u64,
}

pub(crate) struct DecodedActionResult {
    pub(crate) files: Vec<(String, Digest, bool)>,
    pub(crate) directories: Vec<(String, Digest)>,
    pub(crate) exit_code: i32,
}

pub(crate) struct BatchReadItem {
    pub(crate) digest: Digest,
    pub(crate) data: Vec<u8>,
    pub(crate) code: i32,
    pub(crate) message: String,
}

/// Serializes a `TreeManifest` into a REAPI v2 `Tree` protobuf blob and returns its digest.
pub(crate) fn encode_reapi_tree(manifest: &TreeManifest) -> Result<(Vec<u8>, Digest)> {
    let mut root = FolderNode::default();
    for entry in manifest.entries.iter() {
        if !is_normalized_rel_path(&entry.rel_path) {
            bail!("non-canonical tree manifest entry '{}'", entry.rel_path);
        }
        root.insert(&entry.rel_path, entry);
    }
    let mut subdirs = Vec::new();
    let root_bytes = root.encode_directory(&mut subdirs);
    let mut tree_bytes = Vec::new();
    encode_message_field(&mut tree_bytes, 1, &root_bytes);
    for subdir in &subdirs {
        encode_message_field(&mut tree_bytes, 2, subdir);
    }
    let digest = digest_of_bytes(&tree_bytes);
    Ok((tree_bytes, digest))
}

/// Decodes a serialized REAPI v2 `Tree` protobuf blob back into a deterministic `TreeManifest`.
pub(crate) fn decode_reapi_tree(bytes: &[u8]) -> Result<TreeManifest> {
    let mut reader = ProtoReader::new(bytes);
    let mut root_bytes: Option<&[u8]> = None;
    let mut subdirs_by_hash: BTreeMap<String, &[u8]> = BTreeMap::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => root_bytes = Some(raw),
            (2, WireValue::Bytes(raw)) => {
                subdirs_by_hash.insert(sha256_bytes(raw), raw);
            }
            _ => {}
        }
    }
    let root = root_bytes.ok_or_else(|| anyhow!("REAPI Tree missing root Directory"))?;
    let mut entries = Vec::new();
    let mut visits = 0usize;
    collect_directory_entries(root, "", 0, &subdirs_by_hash, &mut visits, &mut entries)?;
    validate_manifest_symlinks(&entries)?;
    TreeManifest::from_entries(entries)
}

pub(crate) fn encode_action_result(
    result: &ActionResultValue,
    tree_digests: &BTreeMap<String, Digest>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    for (path, value) in &result.outputs {
        scratch.clear();
        match value {
            ArtifactValue::File { digest, executable } => {
                encode_string_field(&mut scratch, 1, path);
                encode_digest_field(&mut scratch, 2, digest);
                encode_bool_field(&mut scratch, 4, *executable);
                encode_message_field(&mut out, 2, &scratch);
            }
            ArtifactValue::Directory { .. } => {
                let tree_digest = tree_digests
                    .get(path)
                    .ok_or_else(|| anyhow!("missing tree_digest for output directory '{path}'"))?;
                encode_string_field(&mut scratch, 1, path);
                encode_digest_field(&mut scratch, 3, tree_digest);
                // REAPI v2 ActionResult.output_directories is field 3 (field 4 is exit_code).
                encode_message_field(&mut out, 3, &scratch);
            }
        }
    }
    Ok(out)
}

pub(crate) fn decode_action_result(bytes: &[u8]) -> Result<DecodedActionResult> {
    let mut reader = ProtoReader::new(bytes);
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut exit_code = 0i32;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (2, WireValue::Bytes(raw)) => {
                let (path, digest, executable) = decode_file_node(raw)?;
                files.push((normalize_rel_path(&path)?, digest, executable));
            }
            (3, WireValue::Bytes(raw)) => {
                let (path, digest) = decode_named_digest(raw, 3, "OutputDirectory", "tree_digest")?;
                directories.push((normalize_rel_path(&path)?, digest));
            }
            (4, WireValue::Varint(code)) => exit_code = code as i32,
            _ => {}
        }
    }
    Ok(DecodedActionResult {
        files,
        directories,
        exit_code,
    })
}

pub(crate) fn decode_server_capabilities(bytes: &[u8]) -> Result<ServerCapabilities> {
    let mut reader = ProtoReader::new(bytes);
    let mut supports_sha256 = false;
    let mut max_batch_total_size_bytes = DEFAULT_MAX_BATCH_BYTES;
    while let Some((field, value)) = reader.next_field()? {
        if field != 1 {
            continue;
        }
        let WireValue::Bytes(cache_caps) = value else {
            continue;
        };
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
                // REAPI v2 CacheCapabilities.max_batch_total_size_bytes is field 4 (int64).
                (4, WireValue::Varint(max_bytes)) => {
                    if let Ok(positive) = i64::try_from(max_bytes)
                        && positive > 0
                    {
                        max_batch_total_size_bytes = positive as u64;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(ServerCapabilities {
        supports_sha256,
        max_batch_total_size_bytes,
    })
}

pub(crate) fn decode_find_missing_response(bytes: &[u8]) -> Result<Vec<Digest>> {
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

pub(crate) fn verify_batch_update_response(bytes: &[u8]) -> Result<()> {
    let mut reader = ProtoReader::new(bytes);
    while let Some((field, value)) = reader.next_field()? {
        if field != 1 {
            continue;
        }
        let WireValue::Bytes(item) = value else {
            continue;
        };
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
    Ok(())
}

pub(crate) fn decode_batch_read_response(bytes: &[u8]) -> Result<Vec<BatchReadItem>> {
    let mut reader = ProtoReader::new(bytes);
    let mut items = Vec::new();
    while let Some((field, value)) = reader.next_field()? {
        if field != 1 {
            continue;
        }
        let WireValue::Bytes(raw) = value else {
            continue;
        };
        let mut item_reader = ProtoReader::new(raw);
        let mut digest_raw = None;
        let mut data = Vec::new();
        let mut code = GRPC_OK;
        let mut message = String::new();
        while let Some((item_field, item_value)) = item_reader.next_field()? {
            match (item_field, item_value) {
                (1, WireValue::Bytes(d)) => digest_raw = Some(d),
                (2, WireValue::Bytes(b)) => data = b.to_vec(),
                (3, WireValue::Bytes(s)) => (code, message) = decode_rpc_status(s)?,
                _ => {}
            }
        }
        let digest = match digest_raw {
            Some(raw) if code == GRPC_OK => decode_digest(raw)?,
            Some(raw) => decode_digest(raw).unwrap_or(Digest {
                sha256: String::new(),
                size_bytes: 0,
            }),
            None => {
                ensure_grpc_ok(code, &message, "BatchReadBlobs item")?;
                bail!("BatchReadBlobs item missing digest");
            }
        };
        items.push(BatchReadItem {
            digest,
            data,
            code,
            message,
        });
    }
    Ok(items)
}

pub(crate) fn visit_bytestream_read_response(
    bytes: &[u8],
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut reader = ProtoReader::new(bytes);
    while let Some((field, value)) = reader.next_field()? {
        if field == 10
            && let WireValue::Bytes(chunk) = value
        {
            on_chunk(chunk)?;
        }
    }
    Ok(())
}

pub(crate) fn encode_digest_field(out: &mut Vec<u8>, field: u32, digest: &Digest) {
    let sha_len = digest.sha256.len();
    let msg_len = if sha_len == 0 {
        0
    } else {
        1 + varint_len(sha_len as u64) + sha_len
    } + if digest.size_bytes == 0 {
        0
    } else {
        1 + varint_len(digest.size_bytes)
    };
    encode_varint(out, ((field as u64) << 3) | 2);
    encode_varint(out, msg_len as u64);
    encode_string_field(out, 1, &digest.sha256);
    encode_varint_field(out, 2, digest.size_bytes);
}

pub(crate) fn decode_digest(bytes: &[u8]) -> Result<Digest> {
    let mut reader = ProtoReader::new(bytes);
    let mut sha256 = String::new();
    let mut size_bytes = 0u64;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => sha256 = decode_utf8(raw)?,
            (2, WireValue::Varint(size)) => {
                if size > i64::MAX as u64 {
                    bail!("REAPI Digest has negative size_bytes");
                }
                size_bytes = size;
            }
            _ => {}
        }
    }
    validate_sha256(&sha256)?;
    Ok(Digest { sha256, size_bytes })
}

pub(crate) fn ensure_grpc_ok(code: i32, message: &str, rpc: &str) -> Result<()> {
    if code == GRPC_OK {
        return Ok(());
    }
    bail!("REAPI {rpc} failed (grpc-status {code}): {message}")
}

#[derive(Default)]
struct FolderNode<'a> {
    files: BTreeMap<&'a str, (&'a Digest, bool)>,
    symlinks: BTreeMap<&'a str, &'a str>,
    dirs: BTreeMap<&'a str, FolderNode<'a>>,
}

impl<'a> FolderNode<'a> {
    fn insert(&mut self, rel: &'a str, entry: &'a TreeEntry) {
        let mut node = self;
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                node = node.dirs.entry(part).or_default();
                continue;
            }
            if let Some(target) = &entry.symlink_target {
                node.symlinks.insert(part, target.as_str());
                return;
            }
            node.files.insert(part, (&entry.digest, entry.executable));
        }
    }

    fn encode_directory(&self, subdirs: &mut Vec<Vec<u8>>) -> Vec<u8> {
        let mut dir_bytes = Vec::new();
        let mut scratch = Vec::new();
        for (name, (digest, executable)) in &self.files {
            scratch.clear();
            encode_string_field(&mut scratch, 1, name);
            encode_digest_field(&mut scratch, 2, digest);
            encode_bool_field(&mut scratch, 4, *executable);
            encode_message_field(&mut dir_bytes, 1, &scratch);
        }
        for (name, subdir) in &self.dirs {
            let subdir_bytes = subdir.encode_directory(subdirs);
            let subdir_digest = digest_of_bytes(&subdir_bytes);
            subdirs.push(subdir_bytes);
            scratch.clear();
            encode_string_field(&mut scratch, 1, name);
            encode_digest_field(&mut scratch, 2, &subdir_digest);
            encode_message_field(&mut dir_bytes, 2, &scratch);
        }
        for (name, target) in &self.symlinks {
            scratch.clear();
            encode_string_field(&mut scratch, 1, name);
            encode_string_field(&mut scratch, 2, target);
            encode_message_field(&mut dir_bytes, 3, &scratch);
        }
        dir_bytes
    }
}

fn digest_of_bytes(bytes: &[u8]) -> Digest {
    Digest {
        sha256: sha256_bytes(bytes),
        size_bytes: bytes.len() as u64,
    }
}

fn collect_directory_entries(
    dir_bytes: &[u8],
    prefix: &str,
    depth: usize,
    subdirs: &BTreeMap<String, &[u8]>,
    visits: &mut usize,
    out: &mut Vec<TreeEntry>,
) -> Result<()> {
    if depth > MAX_TREE_DEPTH {
        bail!("REAPI Tree exceeds maximum nesting depth ({MAX_TREE_DEPTH})");
    }
    *visits += 1;
    if *visits > MAX_TREE_ENTRIES {
        bail!("REAPI Tree exceeds maximum entry count ({MAX_TREE_ENTRIES})");
    }
    let mut reader = ProtoReader::new(dir_bytes);
    while let Some((field, value)) = reader.next_field()? {
        let WireValue::Bytes(raw) = value else {
            continue;
        };
        match field {
            1 => {
                if out.len() >= MAX_TREE_ENTRIES {
                    bail!("REAPI Tree exceeds maximum entry count ({MAX_TREE_ENTRIES})");
                }
                let (name, digest, executable) = decode_file_node(raw)?;
                validate_node_name(&name)?;
                out.push(TreeEntry {
                    rel_path: join_repo_rel(prefix, &name)?,
                    digest,
                    executable,
                    symlink_target: None,
                });
            }
            2 => {
                let (name, digest) = decode_named_digest(raw, 2, "DirectoryNode", "digest")?;
                validate_node_name(&name)?;
                let subdir = subdirs.get(&digest.sha256).ok_or_else(|| {
                    anyhow!("REAPI Tree missing subdirectory '{}'", digest.sha256)
                })?;
                if subdir.len() as u64 != digest.size_bytes {
                    bail!(
                        "REAPI Tree subdirectory '{}' size mismatch (expected {} bytes, got {} bytes)",
                        digest.sha256,
                        digest.size_bytes,
                        subdir.len()
                    );
                }
                let next_prefix = join_repo_rel(prefix, &name)?;
                collect_directory_entries(subdir, &next_prefix, depth + 1, subdirs, visits, out)?;
            }
            3 => {
                if out.len() >= MAX_TREE_ENTRIES {
                    bail!("REAPI Tree exceeds maximum entry count ({MAX_TREE_ENTRIES})");
                }
                let (name, target) = decode_symlink_node(raw)?;
                validate_node_name(&name)?;
                out.push(TreeEntry {
                    rel_path: join_repo_rel(prefix, &name)?,
                    digest: digest_of_bytes(target.as_bytes()),
                    executable: false,
                    symlink_target: Some(target),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_node_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        bail!("invalid REAPI Tree node name '{name}'");
    }
    Ok(())
}

fn decode_utf8(raw: &[u8]) -> Result<String> {
    Ok(str::from_utf8(raw)?.to_owned())
}

fn decode_named_digest(
    bytes: &[u8],
    digest_field: u32,
    kind: &str,
    digest_label: &str,
) -> Result<(String, Digest)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut digest = None;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = decode_utf8(raw)?,
            (field_num, WireValue::Bytes(raw)) if field_num == digest_field => {
                digest = Some(decode_digest(raw)?);
            }
            _ => {}
        }
    }
    let decoded = digest.ok_or_else(|| anyhow!("{kind} '{name}' missing {digest_label}"))?;
    Ok((name, decoded))
}

fn decode_file_node(bytes: &[u8]) -> Result<(String, Digest, bool)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut digest = None;
    let mut executable = false;
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = decode_utf8(raw)?,
            (2, WireValue::Bytes(raw)) => digest = Some(decode_digest(raw)?),
            (4, WireValue::Varint(flag)) => executable = flag != 0,
            _ => {}
        }
    }
    let d = digest.ok_or_else(|| anyhow!("FileNode/OutputFile '{name}' missing digest"))?;
    Ok((name, d, executable))
}

fn decode_symlink_node(bytes: &[u8]) -> Result<(String, String)> {
    let mut reader = ProtoReader::new(bytes);
    let mut name = String::new();
    let mut target = String::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Bytes(raw)) => name = decode_utf8(raw)?,
            (2, WireValue::Bytes(raw)) => target = decode_utf8(raw)?,
            _ => {}
        }
    }
    Ok((name, target))
}

fn decode_rpc_status(bytes: &[u8]) -> Result<(i32, String)> {
    let mut reader = ProtoReader::new(bytes);
    let mut code = 0i32;
    let mut message = String::new();
    while let Some((field, value)) = reader.next_field()? {
        match (field, value) {
            (1, WireValue::Varint(val)) => code = val as i32,
            (2, WireValue::Bytes(raw)) => message = decode_utf8(raw)?,
            _ => {}
        }
    }
    Ok((code, message))
}
