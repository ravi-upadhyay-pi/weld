use std::fs;
use std::fs::Metadata;
use std::io::ErrorKind;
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

const STAMP_CACHE_VERSION: u32 = 3;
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
pub(super) struct CachedFileStamp {
    stamp: BlobStamp,
    sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedStamps {
    version: u32,
    entries: Vec<(String, BlobStamp)>,
    host_entries: Vec<(String, CachedFileStamp)>,
    source_entries: Vec<(String, CachedFileStamp)>,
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
    /// Atomically persists newly verified CAS and host file stamps when modified.
    pub fn flush_stamps(&self) -> Result<()> {
        if self.force_verify {
            return Ok(());
        }
        let _guard = self.stamps_flush_lock.lock();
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
        let host_entries = sorted_file_stamps(&tables.host_stamps);
        let source_entries = sorted_file_stamps(&tables.source_stamps);
        let payload = postcard::to_allocvec(&PersistedStamps {
            version: STAMP_CACHE_VERSION,
            entries,
            host_entries,
            source_entries,
        })
        .context("serialize CAS stamp cache")
        .inspect_err(|_| self.stamps_dirty.store(true, Ordering::Release))?;
        atomic_write_bytes(&self.stamps_path, &payload, false)
            .inspect_err(|_| self.stamps_dirty.store(true, Ordering::Release))
    }

    /// Observes a host file by following symlinks, reusing persisted stat stamps when unchanged.
    pub fn observe_host_file(&self, path: &str, stats: &mut Stats) -> Result<FileObservation> {
        observe_host_file_with_cache(path, Some(self), stats)
    }

    pub(crate) fn lookup_source_stamp(
        &self,
        canonical_path: &Path,
        meta: &Metadata,
    ) -> Option<FileObservation> {
        if self.force_verify {
            return None;
        }
        let key = canonical_path.to_string_lossy();
        self.lookup_cached_stamp(
            &self.stamp_tables().source_stamps,
            &key,
            BlobStamp::from_meta(meta),
        )
    }

    pub(crate) fn record_source_stamp(&self, canonical_path: &Path, meta: &Metadata, sha256: &str) {
        if self.force_verify {
            return;
        }
        let key = canonical_path.to_string_lossy();
        self.record_cached_file(
            &self.stamp_tables().source_stamps,
            &key,
            BlobStamp::from_meta(meta),
            sha256,
        );
    }

    pub(crate) fn remove_source_stamp(&self, canonical_path: &Path) {
        if self.force_verify || (self.stamps.get().is_none() && !self.stamps_path.is_file()) {
            return;
        }
        let key = canonical_path.to_string_lossy();
        self.remove_cached_file(|tables| &tables.source_stamps, key.as_ref());
    }

    pub(super) fn stamp_tables(&self) -> &StampTables {
        self.stamps.get_or_init(|| {
            let (verified_blobs, host_stamps, source_stamps) = if self.force_verify {
                (DashMap::new(), DashMap::new(), DashMap::new())
            } else {
                load_verified_stamps(&self.cas_dir, &self.stamps_path)
            };
            StampTables {
                verified_blobs,
                host_stamps,
                source_stamps,
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn verified_stamp_count(&self) -> usize {
        self.stamp_tables().verified_blobs.len()
    }

    fn lookup_cached_stamp(
        &self,
        table: &DashMap<String, CachedFileStamp>,
        key: &str,
        stamp: BlobStamp,
    ) -> Option<FileObservation> {
        if self.force_verify || stamp.mtime.is_none() {
            return None;
        }
        let cached = table.get(key)?;
        if cached.stamp != stamp {
            return None;
        }
        Some(FileObservation::File {
            sha256: cached.sha256.clone(),
            executable: cached.stamp.executable,
        })
    }

    fn record_cached_file(
        &self,
        table: &DashMap<String, CachedFileStamp>,
        key: &str,
        stamp: BlobStamp,
        sha256: &str,
    ) {
        if self.force_verify {
            return;
        }
        table.insert(
            key.to_string(),
            CachedFileStamp {
                stamp,
                sha256: sha256.to_string(),
            },
        );
        self.stamps_dirty.store(true, Ordering::Release);
    }

    fn remove_cached_file(
        &self,
        select: fn(&StampTables) -> &DashMap<String, CachedFileStamp>,
        key: &str,
    ) {
        if self.force_verify || (self.stamps.get().is_none() && !self.stamps_path.is_file()) {
            return;
        }
        if select(self.stamp_tables()).remove(key).is_some() {
            self.stamps_dirty.store(true, Ordering::Release);
        }
    }
}

/// Observes a host file by following symlinks, reusing `cache`'s persisted stat stamps when provided.
pub fn observe_host_file_with_cache(
    path: &str,
    cache: Option<&LocalCache>,
    stats: &mut Stats,
) -> Result<FileObservation> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            if let Some(local) = cache {
                local.remove_cached_file(|tables| &tables.host_stamps, path);
            }
            return Ok(FileObservation::Missing);
        }
        Err(err) => return Err(err).with_context(|| format!("stat {path}")),
    };
    if !meta.is_file() {
        if let Some(local) = cache {
            local.remove_cached_file(|tables| &tables.host_stamps, path);
        }
        return Ok(if meta.is_dir() {
            FileObservation::Directory
        } else {
            FileObservation::Missing
        });
    }
    let stamp = BlobStamp::from_meta(&meta);
    if let Some(local) = cache
        && !local.force_verify
        && let Some(obs) = local.lookup_cached_stamp(&local.stamp_tables().host_stamps, path, stamp)
    {
        return Ok(obs);
    }
    let (sha256, _size) = sha256_file(Path::new(path))?;
    stats.files_hashed += 1;
    let executable = stamp.executable;
    if let Some(local) = cache
        && !local.force_verify
    {
        local.record_cached_file(&local.stamp_tables().host_stamps, path, stamp, &sha256);
    }
    Ok(FileObservation::File { sha256, executable })
}

fn sorted_file_stamps(table: &DashMap<String, CachedFileStamp>) -> Vec<(String, CachedFileStamp)> {
    let mut entries: Vec<(String, CachedFileStamp)> = table
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn load_verified_stamps(
    cas_dir: &Path,
    stamps_path: &Path,
) -> (
    DashMap<PathBuf, BlobStamp>,
    DashMap<String, CachedFileStamp>,
    DashMap<String, CachedFileStamp>,
) {
    let Ok(bytes) = fs::read(stamps_path) else {
        return (DashMap::new(), DashMap::new(), DashMap::new());
    };
    let Ok(persisted) = postcard::from_bytes::<PersistedStamps>(&bytes) else {
        return (DashMap::new(), DashMap::new(), DashMap::new());
    };
    if persisted.version != STAMP_CACHE_VERSION {
        return (DashMap::new(), DashMap::new(), DashMap::new());
    }
    let blobs = DashMap::with_capacity(persisted.entries.len());
    let hosts = DashMap::with_capacity(persisted.host_entries.len());
    let sources = DashMap::with_capacity(persisted.source_entries.len());
    for (rel, stamp) in persisted.entries {
        let Ok(norm) = normalize_rel_path(&rel) else {
            continue;
        };
        let full_path = norm
            .split('/')
            .fold(cas_dir.to_path_buf(), |path, part| path.join(part));
        blobs.insert(full_path, stamp);
    }
    for (path, entry) in persisted.host_entries {
        hosts.insert(path, entry);
    }
    for (path, entry) in persisted.source_entries {
        sources.insert(path, entry);
    }
    (blobs, hosts, sources)
}
