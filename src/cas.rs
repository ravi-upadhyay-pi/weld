use std::fs;
use std::io::ErrorKind;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use sha2::Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;

use crate::model::Stats;

/// Content-addressed local blob store keyed by lowercase SHA-256 hex digest.
pub struct Cas {
    root: PathBuf,
    tmp_dir: PathBuf,
}

impl Cas {
    /// Opens or creates a local CAS under `state_dir/cas`.
    pub fn open(state_dir: &Path) -> Result<Self> {
        let root = state_dir.join("cas").join("sha256");
        let tmp_dir = state_dir.join("cas").join("tmp");
        fs::create_dir_all(&root).with_context(|| format!("create CAS root {}", root.display()))?;
        fs::create_dir_all(&tmp_dir)
            .with_context(|| format!("create CAS tmp {}", tmp_dir.display()))?;
        Ok(Self { root, tmp_dir })
    }

    /// Stores `bytes` atomically and returns `(sha256_hex, size)`.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<(String, u64)> {
        let digest = sha256_hex(bytes);
        let size = bytes.len() as u64;
        let path = self.blob_path(&digest)?;
        if self.get_verified_bytes(&digest)?.is_some() {
            return Ok((digest, size));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = NamedTempFile::new_in(&self.tmp_dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)
            .map_err(|err| anyhow!("persist CAS blob {}: {}", path.display(), err.error))?;
        Ok((digest, size))
    }

    /// Reads and verifies a CAS blob by digest, deleting any corrupt entry on disk.
    pub fn get_verified_bytes(&self, digest: &str) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(digest)?;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        if !meta.is_file() {
            if meta.file_type().is_symlink() {
                remove_if_present(&path)?;
            }
            return Ok(None);
        }
        let bytes = fs::read(&path).with_context(|| format!("read CAS blob {}", path.display()))?;
        if sha256_hex(&bytes) != digest {
            remove_if_present(&path)?;
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Atomically copies a verified CAS blob to `dest` (never hardlinks) and sets mode.
    /// Returns `Ok(true)` if materialized, or `Ok(false)` if missing/corrupt in CAS.
    pub fn materialize_to(
        &self,
        digest: &str,
        dest: &Path,
        executable: bool,
        stats: &mut Stats,
    ) -> Result<bool> {
        let Some(bytes) = self.get_verified_bytes(digest)? else {
            return Ok(false);
        };
        let parent = dest
            .parent()
            .ok_or_else(|| anyhow!("destination has no parent: {}", dest.display()))?;
        fs::create_dir_all(parent)?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(&bytes)?;
        let mode = if executable { 0o755 } else { 0o644 };
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        tmp.as_file().sync_all()?;
        tmp.persist(dest)
            .map_err(|err| anyhow!("materialize {}: {}", dest.display(), err.error))?;
        stats.artifacts_materialized += 1;
        Ok(true)
    }

    /// Checks whether `dest` already exists with matching digest and executable bit.
    pub fn file_matches(dest: &Path, expected_digest: &str, expected_exec: bool) -> bool {
        let Ok(meta) = fs::symlink_metadata(dest) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let is_exec = (meta.permissions().mode() & 0o111) != 0;
        if is_exec != expected_exec {
            return false;
        }
        let Ok(bytes) = fs::read(dest) else {
            return false;
        };
        sha256_hex(&bytes) == expected_digest
    }

    /// A cached result is usable only if every output still has its recorded bytes.
    pub fn contains_all(&self, outputs: &[crate::model::Artifact]) -> Result<bool> {
        for output in outputs {
            if self
                .get_verified_bytes(&output.sha256)?
                .is_none_or(|bytes| bytes.len() as u64 != output.size)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn blob_path(&self, digest: &str) -> Result<PathBuf> {
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid sha256 digest '{digest}'");
        }
        Ok(self.root.join(&digest[..2]).join(digest))
    }
}

/// Computes the lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Computes `(sha256_hex, executable)` for a regular file on disk.
pub fn hash_file(path: &Path) -> Result<(String, bool)> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let executable = (meta.permissions().mode() & 0o111) != 0;
    Ok((sha256_hex(&bytes), executable))
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove corrupt CAS blob {}", path.display())),
    }
}

#[cfg(test)]
#[path = "../tests/unit_cas.rs"]
mod tests;
