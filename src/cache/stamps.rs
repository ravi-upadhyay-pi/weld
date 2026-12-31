use std::fs;
use std::fs::Metadata;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use dashmap::DashMap;
use serde::Deserialize;
use serde::Serialize;

use crate::cache::local::LocalCache;
use crate::cache::local::StampTables;
use crate::fs_util::atomic_write_bytes;
use crate::fs_util::is_executable;
use crate::fs_util::sha256_file;
use crate::model::FileObservation;
use crate::model::Stats;
use crate::model::label::normalize_rel_path;

pub(super) const STAMP_CACHE_VERSION: u32 = 1;
pub(super) const STAMP_CACHE_FILE: &str = "verified_stamps.bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BlobStamp {
    pub(super) size: u64,
    pub(super) mtime: Option<SystemTime>,
    #[cfg(unix)]
    ctime: (i64, i64),
    pub(super) dev_ino: (u64, u64),
    pub(super) executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HostFileStamp {
    stamp: BlobStamp,
    sha256: String,
    executable: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PersistedStamps {
    version: u32,
    entries: Vec<(String, BlobStamp)>,
    host_entries: Vec<(String, HostFileStamp)>,
}

impl BlobStamp {
    pub(super) fn from_meta(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let dev_ino = (meta.dev(), meta.ino());
        #[cfg(unix)]
        let ctime = (meta.ctime(), meta.ctime_nsec());
        #[cfg(not(unix))]
        let dev_ino = (0, 0);
        Self {
            size: meta.len(),
            mtime: meta.modified().ok(),
            #[cfg(unix)]
            ctime,
            dev_ino,
            executable: is_executable(meta),
        }
    }
}

impl LocalCache {
    pub(super) fn stamp_tables(&self) -> &StampTables {
        self.stamps.get_or_init(|| {
            let (verified_blobs, host_stamps) = if self.force_verify {
                (DashMap::new(), DashMap::new())
            } else {
                load_verified_stamps(&self.cas_dir, &self.stamps_path)
            };
            StampTables {
                verified_blobs,
                host_stamps,
            }
        })
    }

    /// Atomically persists newly verified CAS and host file stamps when modified.
    pub fn flush_stamps(&self) -> Result<()> {
        if !self.stamps_dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let Some(tables) = self.stamps.get() else {
            return Ok(());
        };
        let mut entries = Vec::with_capacity(tables.verified_blobs.len());
        for entry in tables.verified_blobs.iter() {
            if let Ok(rel) = entry.key().strip_prefix(&self.cas_dir) {
                entries.push((rel.to_string_lossy().replace('\\', "/"), *entry.value()));
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut host_entries: Vec<(String, HostFileStamp)> = tables
            .host_stamps
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        host_entries.sort_by(|left, right| left.0.cmp(&right.0));
        let payload = postcard::to_allocvec(&PersistedStamps {
            version: STAMP_CACHE_VERSION,
            entries,
            host_entries,
        })
        .context("serialize CAS stamp cache")?;
        if let Err(err) = atomic_write_bytes(&self.stamps_path, &payload, false) {
            self.stamps_dirty.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }

    /// Observes a host file by following symlinks, reusing persisted stat stamps when unchanged.
    pub fn observe_host_file(&self, path: &str, stats: &mut Stats) -> Result<FileObservation> {
        let Ok(meta) = fs::metadata(path) else {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Missing);
        };
        if meta.is_dir() {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Directory);
        }
        if !meta.is_file() {
            self.remove_host_stamp(path);
            return Ok(FileObservation::Missing);
        }
        let stamp = BlobStamp::from_meta(&meta);
        if !self.force_verify
            && stamp.mtime.is_some()
            && let Some(cached) = self.stamp_tables().host_stamps.get(path)
            && cached.stamp == stamp
        {
            return Ok(FileObservation::File {
                sha256: cached.sha256.clone(),
                executable: cached.executable,
            });
        }
        let (sha256, _size) = sha256_file(Path::new(path))?;
        stats.files_hashed += 1;
        let executable = is_executable(&meta);
        self.stamp_tables().host_stamps.insert(
            path.to_string(),
            HostFileStamp {
                stamp,
                sha256: sha256.clone(),
                executable,
            },
        );
        self.stamps_dirty.store(true, Ordering::Release);
        Ok(FileObservation::File { sha256, executable })
    }

    fn remove_host_stamp(&self, path: &str) {
        if let Some(tables) = self.stamps.get()
            && tables.host_stamps.remove(path).is_some()
        {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(crate) fn verified_stamp_count(&self) -> usize {
        self.stamp_tables().verified_blobs.len()
    }
}

pub(super) fn load_verified_stamps(
    cas_dir: &Path,
    stamps_path: &Path,
) -> (DashMap<PathBuf, BlobStamp>, DashMap<String, HostFileStamp>) {
    let blobs = DashMap::new();
    let hosts = DashMap::new();
    let Ok(bytes) = fs::read(stamps_path) else {
        return (blobs, hosts);
    };
    let Ok(persisted) = postcard::from_bytes::<PersistedStamps>(&bytes) else {
        return (blobs, hosts);
    };
    if persisted.version != STAMP_CACHE_VERSION {
        return (blobs, hosts);
    }
    for (rel, stamp) in persisted.entries {
        if normalize_rel_path(&rel).is_ok() {
            blobs.insert(cas_dir.join(rel), stamp);
        }
    }
    for (path, entry) in persisted.host_entries {
        hosts.insert(path, entry);
    }
    (blobs, hosts)
}
