use std::fs;
use std::fs::Metadata;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Result;

use crate::cache::local::LocalCache;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::remove_if_exists;
use crate::store::LiveCasRefs;

/// Minimum age before a cache hit refreshes an entry's mtime to limit metadata writes.
pub const MTIME_TOUCH_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// Retention age for stray `cas/tmp` files during `weld clean --stale 0`.
pub const TMP_STALE_ZERO_AGE: Duration = Duration::from_secs(3600);

/// Retention age for stray `cas/tmp` files during time-based stale sweeps.
const TMP_STALE_DEFAULT_AGE: Duration = Duration::from_secs(24 * 3600);

/// Reclaimed entry and byte counts returned by CAS pruning and stale sweeps.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepStats {
    pub entries_removed: u64,
    pub bytes_removed: u64,
}

impl LocalCache {
    /// Removes entries in `cas/sha256`, `cas/exec`, `trees`, and `ac/sha256` absent from
    /// `live_refs` without touching `cas/tmp`, updating and flushing verification stamps.
    pub fn prune_unreferenced(&self, live_refs: &LiveCasRefs) -> Result<SweepStats> {
        let mut stats = SweepStats::default();
        self.sweep_sharded_dir(
            &self.cas_root,
            &mut stats,
            &|| false,
            true,
            |path, _meta| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                !live_refs.blobs.contains(name.as_ref())
            },
        );
        #[cfg(unix)]
        self.sweep_sharded_dir(
            &self.exec_cas_root,
            &mut stats,
            &|| false,
            true,
            |path, _meta| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                !live_refs.blobs.contains(name.as_ref())
            },
        );
        self.sweep_flat_dir(
            &self.trees_root,
            &mut stats,
            &|| false,
            false,
            |path, _meta| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                !live_refs.trees.contains(name.as_ref())
            },
        );
        self.sweep_sharded_dir(
            &self.ac_root,
            &mut stats,
            &|| false,
            false,
            |path, _meta| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.strip_suffix(".bin")
                    .is_none_or(|sha| !live_refs.actions.contains(sha))
            },
        );
        self.flush_stamps()?;
        Ok(stats)
    }

    /// Removes cache entries whose mtime age is at least `max_age` (and `cas/tmp` entries older
    /// than 1 day), aborting early when `cancel()` returns true.
    pub fn sweep_stale(&self, max_age: Duration, cancel: &dyn Fn() -> bool) -> Result<SweepStats> {
        let now = SystemTime::now();
        let mut stats = SweepStats::default();
        self.sweep_sharded_dir(&self.cas_root, &mut stats, cancel, true, |_path, meta| {
            is_older_than(meta, now, max_age)
        });
        #[cfg(unix)]
        self.sweep_sharded_dir(
            &self.exec_cas_root,
            &mut stats,
            cancel,
            true,
            |_path, meta| is_older_than(meta, now, max_age),
        );
        self.sweep_flat_dir(
            &self.trees_root,
            &mut stats,
            cancel,
            false,
            |_path, meta| is_older_than(meta, now, max_age),
        );
        self.sweep_sharded_dir(&self.ac_root, &mut stats, cancel, false, |_path, meta| {
            is_older_than(meta, now, max_age)
        });
        self.sweep_flat_dir(&self.tmp_dir, &mut stats, cancel, false, |_path, meta| {
            is_older_than(meta, now, TMP_STALE_DEFAULT_AGE)
        });
        self.flush_stamps()?;
        Ok(stats)
    }

    /// Removes stray entries under `cas/tmp` whose mtime age is at least `max_age`.
    pub fn sweep_tmp_older_than(&self, max_age: Duration) -> Result<SweepStats> {
        let now = SystemTime::now();
        let mut stats = SweepStats::default();
        self.sweep_flat_dir(
            &self.tmp_dir,
            &mut stats,
            &|| false,
            false,
            |_path, meta| is_older_than(meta, now, max_age),
        );
        Ok(stats)
    }

    fn sweep_sharded_dir(
        &self,
        root: &Path,
        stats: &mut SweepStats,
        cancel: &dyn Fn() -> bool,
        clear_stamps: bool,
        mut should_remove: impl FnMut(&Path, &Metadata) -> bool,
    ) {
        if cancel() {
            return;
        }
        let Ok(shards) = fs::read_dir(root) else {
            return;
        };
        for shard in shards.flatten() {
            if cancel() {
                return;
            }
            let shard_path = shard.path();
            let Ok(shard_meta) = fs::symlink_metadata(&shard_path) else {
                continue;
            };
            if is_symlink_or_reparse(&shard_meta) || !shard_meta.is_dir() {
                continue;
            }
            self.sweep_flat_dir(&shard_path, stats, cancel, clear_stamps, &mut should_remove);
        }
    }

    fn sweep_flat_dir(
        &self,
        dir: &Path,
        stats: &mut SweepStats,
        cancel: &dyn Fn() -> bool,
        clear_stamps: bool,
        mut should_remove: impl FnMut(&Path, &Metadata) -> bool,
    ) {
        if cancel() {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if cancel() {
                return;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !should_remove(&path, &meta) {
                continue;
            }
            let bytes = entry_size_bytes(&path, &meta);
            if remove_if_exists(&path).is_ok() {
                if clear_stamps {
                    self.remove_verified_stamp_for_gc(&path);
                }
                stats.entries_removed += 1;
                stats.bytes_removed += bytes;
            }
        }
    }
}

/// Refreshes `path`'s mtime if `meta.modified()` is at least `MTIME_TOUCH_INTERVAL` old,
/// returning the updated metadata and whether a touch succeeded.
pub(super) fn touch_mtime_if_stale(path: &Path, meta: Metadata) -> (Metadata, bool) {
    if !is_older_than(&meta, SystemTime::now(), MTIME_TOUCH_INTERVAL) {
        return (meta, false);
    }
    if !touch_mtime_now(path, &meta) {
        return (meta, false);
    }
    match fs::symlink_metadata(path) {
        Ok(fresh) if fresh.is_file() == meta.is_file() => (fresh, true),
        _ => (meta, false),
    }
}

/// Refreshes `path`'s mtime to now without mutating file mode bits on Unix or Windows.
fn touch_mtime_now(path: &Path, meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::ptr;
        let _ = meta;
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                ptr::null(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        if is_symlink_or_reparse(meta) || (!meta.is_file() && !meta.is_dir()) {
            return false;
        }
        OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok()
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (path, meta);
        false
    }
}

fn is_older_than(meta: &Metadata, now: SystemTime, max_age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= max_age)
}

fn entry_size_bytes(path: &Path, meta: &Metadata) -> u64 {
    if meta.is_dir() && !is_symlink_or_reparse(meta) {
        dir_size_bytes(path)
    } else {
        meta.len()
    }
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}
