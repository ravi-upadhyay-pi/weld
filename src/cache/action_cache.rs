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
use crate::model::Digest;

const AC_CACHE_VERSION: u32 = 2;

#[derive(Serialize)]
struct BorrowedActionCacheEntry<'a> {
    version: u32,
    result: &'a ActionResultValue,
}

#[derive(Deserialize)]
struct ActionCacheEntry {
    version: u32,
    result: ActionResultValue,
}

impl LocalCache {
    /// Loads a local action cache entry keyed strictly by `action_digest.sha256`.
    pub fn get_action_result(&self, action_digest: &Digest) -> Result<Option<ActionResultValue>> {
        let (_, path) = ac_entry_path(&self.ac_root, &action_digest.sha256)?;
        let Ok(mut file) = File::open(&path) else {
            return Ok(None);
        };
        let meta = file.metadata().ok();
        let capacity = meta
            .as_ref()
            .and_then(|entry_meta| usize::try_from(entry_meta.len()).ok())
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity.saturating_add(1));
        if file.read_to_end(&mut bytes).is_err() {
            return Ok(None);
        }
        drop(file);
        let Some(entry) = postcard::from_bytes::<ActionCacheEntry>(&bytes)
            .ok()
            .filter(|entry| {
                entry.version == AC_CACHE_VERSION
                    && entry.result.action_digest == action_digest.sha256
            })
        else {
            let _ = remove_if_exists(&path);
            return Ok(None);
        };
        if let Some(entry_meta) = meta {
            let _ = touch_mtime_if_stale(&path, entry_meta);
        }
        Ok(Some(entry.result))
    }

    /// Stores a self-contained binary action cache entry keyed strictly by `action_digest.sha256`.
    pub fn put_action_result(
        &self,
        action_digest: &Digest,
        result: &ActionResultValue,
    ) -> Result<()> {
        let (shard_dir, path) = ac_entry_path(&self.ac_root, &action_digest.sha256)?;
        fs::create_dir_all(&shard_dir)?;
        let bytes = postcard::to_allocvec(&BorrowedActionCacheEntry {
            version: AC_CACHE_VERSION,
            result,
        })?;
        let mut tmp = NamedTempFile::new_in(&shard_dir)?;
        tmp.write_all(&bytes)?;
        tmp.persist(&path)
            .map_err(|err| anyhow!("persist AC entry {}: {}", path.display(), err.error))?;
        Ok(())
    }
}

fn ac_entry_path(ac_root: &Path, sha256: &str) -> Result<(PathBuf, PathBuf)> {
    validate_sha256(sha256)?;
    let shard_dir = ac_root.join(&sha256[..2]);
    let path = shard_dir.join(format!("{sha256}.bin"));
    Ok((shard_dir, path))
}
