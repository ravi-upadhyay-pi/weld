use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use anyhow::anyhow;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;

use crate::cache::gc::touch_mtime_if_stale;
use crate::cache::local::LocalCache;
use crate::cache::local::validate_sha256;
use crate::fs_util::remove_if_exists;
use crate::model::ActionResultValue;
use crate::model::ArtifactValue;
use crate::model::Digest;
use crate::model::TreeManifest;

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

/// Loads a local action cache entry keyed strictly by `action_digest.sha256`.
pub(crate) fn read_action_result(
    ac_root: &Path,
    action_digest: &Digest,
) -> Result<Option<ActionResultValue>> {
    let path = ac_entry_path(ac_root, &action_digest.sha256)?;
    let Ok(mut file) = File::open(&path) else {
        return Ok(None);
    };
    let meta = file.metadata().ok();
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Ok(None);
    }
    drop(file);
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
    if let Some(entry_meta) = meta {
        let _ = touch_mtime_if_stale(&path, entry_meta);
    }
    Ok(Some(ActionResultValue {
        action_digest: entry.action_digest,
        outputs,
        duration_ms: entry.duration_ms,
    }))
}

/// Stores a self-contained binary action cache entry keyed strictly by `action_digest.sha256`.
pub(crate) fn write_action_result(
    ac_root: &Path,
    action_digest: &Digest,
    result: &ActionResultValue,
) -> Result<()> {
    let path = ac_entry_path(ac_root, &action_digest.sha256)?;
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

fn ac_entry_path(ac_root: &Path, sha256: &str) -> Result<PathBuf> {
    validate_sha256(sha256)?;
    Ok(ac_root.join(&sha256[..2]).join(format!("{sha256}.bin")))
}

impl LocalCache {
    /// Loads a local action cache entry keyed strictly by `action_digest.sha256`.
    pub fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        read_action_result(&self.ac_root, action_digest)
    }

    /// Stores a self-contained binary action cache entry keyed strictly by `action_digest.sha256`.
    pub fn put_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
    ) -> Result<()> {
        write_action_result(&self.ac_root, action_digest, result)
    }
}
