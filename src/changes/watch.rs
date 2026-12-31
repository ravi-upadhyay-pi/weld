use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::ReconcileOutcome;
use crate::changes::recheck_candidate_paths;
use crate::changes::recheck_dirs_and_packages;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::RepoId;
use crate::model::Stats;
use crate::store::GraphStore;

#[derive(Default)]
struct DirtySet {
    initialized: bool,
    overflowed: bool,
    ignore: Vec<String>,
    paths: BTreeSet<String>,
}

struct RepoWatchState {
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    #[cfg(target_os = "linux")]
    watcher: Option<linux::InotifyWatcher>,
}

/// Pluggable OS-watcher change source falling back cleanly to `DefaultChangeSource`.
#[derive(Default)]
pub struct WatchChangeSource {
    repos: DashMap<RepoId, Arc<Mutex<RepoWatchState>>>,
}

impl WatchChangeSource {
    /// Creates an empty watcher registry that attaches watches lazily per mutable local repo.
    pub fn new() -> Self {
        Self::default()
    }

    fn entry_for(&self, repo_id: &RepoId, repo_root: &Path) -> Arc<Mutex<RepoWatchState>> {
        self.repos
            .entry(repo_id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(RepoWatchState {
                    repo_root: repo_root.to_path_buf(),
                    dirty: Arc::new(Mutex::new(DirtySet::default())),
                    #[cfg(target_os = "linux")]
                    watcher: None,
                }))
            })
            .clone()
    }
}

#[cfg(not(target_os = "linux"))]
impl ChangeSource for WatchChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        ignore: &[String],
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        DefaultChangeSource.reconcile_repo(repo_id, repo_root, checkout_rev, ignore, store, stats)
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        DefaultChangeSource.observe_file(repo_root, rel_path, stats)
    }

    fn observe_dir(
        &self,
        repo_root: &Path,
        pkg: &str,
        ignore: &[String],
    ) -> Result<DirObservation> {
        DefaultChangeSource.observe_dir(repo_root, pkg, ignore)
    }
}

#[cfg(target_os = "linux")]
impl ChangeSource for WatchChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        ignore: &[String],
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        if checkout_rev.is_some() {
            return DefaultChangeSource.reconcile_repo(
                repo_id,
                repo_root,
                checkout_rev,
                ignore,
                store,
                stats,
            );
        }
        let entry = self.entry_for(repo_id, repo_root);
        let mut state = entry.lock();
        let repo_root_str = repo_root.to_string_lossy().to_string();
        let saved = store.get_baseline(repo_id);
        let root_changed = state.repo_root != repo_root
            || saved.as_ref().is_some_and(|b| b.repo_root != repo_root_str)
            || !repo_root.is_dir();
        if let Some(watcher) = &state.watcher {
            watcher.drain_pending();
        }
        let needs_full = {
            let dirty = state.dirty.lock();
            root_changed
                || saved.is_none()
                || !dirty.initialized
                || dirty.overflowed
                || dirty.ignore != ignore
        };
        if needs_full {
            state.repo_root = repo_root.to_path_buf();
            state.watcher = None;
            let mut dirty = state.dirty.lock();
            dirty.initialized = false;
            dirty.overflowed = false;
            dirty.ignore = ignore.to_vec();
            dirty.paths.clear();
            drop(dirty);
            // Start watches before scanning disk to close the TOCTOU window.
            match linux::InotifyWatcher::start(
                repo_root.to_path_buf(),
                ignore.to_vec(),
                Arc::clone(&state.dirty),
            ) {
                Ok(watcher) => {
                    state.watcher = Some(watcher);
                }
                Err(_) => {
                    state.dirty.lock().overflowed = true;
                }
            }
            let outcome = DefaultChangeSource.reconcile_repo(
                repo_id,
                repo_root,
                checkout_rev,
                ignore,
                store,
                stats,
            )?;
            if state.watcher.is_some() {
                let mut dirty = state.dirty.lock();
                if !dirty.overflowed {
                    dirty.initialized = true;
                }
            }
            return Ok(outcome);
        }
        let paths = {
            let mut dirty = state.dirty.lock();
            std::mem::take(&mut dirty.paths)
        };
        if paths.is_empty() {
            return Ok(ReconcileOutcome {
                mode: "watcher_clean",
                changed_keys: Vec::new(),
            });
        }
        let mut changed =
            match recheck_candidate_paths(repo_id, repo_root, ignore, store, &paths, stats) {
                Ok(keys) => keys,
                Err(err) => {
                    state.dirty.lock().overflowed = true;
                    return Err(err);
                }
            };
        let mut direct_dirs = BTreeSet::new();
        for path in &paths {
            let key = Key::PackageDir {
                repo: repo_id.clone(),
                pkg: path.clone(),
            }
            .encode();
            match store.get_node_state(&key) {
                Ok(Some(_)) => {
                    direct_dirs.insert(path.clone());
                }
                Ok(None) => {}
                Err(err) => {
                    state.dirty.lock().overflowed = true;
                    return Err(err);
                }
            }
        }
        if !direct_dirs.is_empty() {
            match recheck_dirs_and_packages(repo_id, repo_root, ignore, store, &direct_dirs, false)
            {
                Ok(keys) => changed.extend(keys),
                Err(err) => {
                    state.dirty.lock().overflowed = true;
                    return Err(err);
                }
            }
        }
        // Record watcher-observed paths into baseline dirty_paths so one-shot Git fallback stays sound.
        if let Some(mut baseline) = saved {
            for path in paths {
                baseline.dirty_paths.insert(path);
            }
            store.set_baseline(repo_id.clone(), baseline);
        }
        Ok(ReconcileOutcome {
            mode: "watcher_delta",
            changed_keys: changed,
        })
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        DefaultChangeSource.observe_file(repo_root, rel_path, stats)
    }

    fn observe_dir(
        &self,
        repo_root: &Path,
        package: &str,
        ignore: &[String],
    ) -> Result<DirObservation> {
        DefaultChangeSource.observe_dir(repo_root, package, ignore)
    }

    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
        ignore: &[String],
    ) -> Result<Vec<DirObservation>> {
        DefaultChangeSource.observe_dirs_batch(repo_root, packages, ignore)
    }

    fn discover_packages(&self, repo_root: &Path, ignore: &[String]) -> Result<Vec<String>> {
        DefaultChangeSource.discover_packages(repo_root, ignore)
    }

    fn invalidate_watch_state(&self) {
        for entry in self.repos.iter() {
            let state = entry.value().lock();
            state.dirty.lock().overflowed = true;
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::fs;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::thread::JoinHandle;

    use anyhow::Result;
    use anyhow::bail;
    use libc::IN_ATTRIB;
    use libc::IN_CLOEXEC;
    use libc::IN_CLOSE_WRITE;
    use libc::IN_CREATE;
    use libc::IN_DELETE;
    use libc::IN_DELETE_SELF;
    use libc::IN_IGNORED;
    use libc::IN_ISDIR;
    use libc::IN_MODIFY;
    use libc::IN_MOVE_SELF;
    use libc::IN_MOVED_FROM;
    use libc::IN_MOVED_TO;
    use libc::IN_NONBLOCK;
    use libc::IN_Q_OVERFLOW;
    use libc::O_CLOEXEC;
    use libc::O_NONBLOCK;
    use libc::POLLIN;
    use libc::c_int;
    use libc::c_void;
    use libc::inotify_event;
    use libc::pollfd;
    use parking_lot::Mutex;

    use super::DirtySet;
    use crate::changes::observe::is_ignored_repo_path;
    use crate::model::label::join_repo_rel;

    const WATCH_MASK: u32 = IN_MODIFY
        | IN_CLOSE_WRITE
        | IN_ATTRIB
        | IN_MOVED_FROM
        | IN_MOVED_TO
        | IN_CREATE
        | IN_DELETE
        | IN_DELETE_SELF
        | IN_MOVE_SELF;
    const EVENT_BUF_LEN: usize = 64 * 1024;

    struct WatcherCore {
        fd: c_int,
        repo_root: PathBuf,
        ignore: Vec<String>,
        wd_to_rel: HashMap<c_int, String>,
        rel_to_wd: HashMap<String, c_int>,
        dirty: Arc<Mutex<DirtySet>>,
        event_buf: Vec<u8>,
    }

    pub(super) struct InotifyWatcher {
        core: Arc<Mutex<WatcherCore>>,
        wake_write_fd: c_int,
        stop: Arc<AtomicBool>,
        reader: Option<JoinHandle<()>>,
    }

    impl InotifyWatcher {
        pub(super) fn start(
            repo_root: PathBuf,
            ignore: Vec<String>,
            dirty: Arc<Mutex<DirtySet>>,
        ) -> Result<Self> {
            let fd = unsafe { libc::inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
            if fd < 0 {
                bail!("inotify_init1 failed: {}", std::io::Error::last_os_error());
            }
            let mut fds = [0 as c_int; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC) } != 0 {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                bail!("pipe2 failed: {err}");
            }
            let (wake_read_fd, wake_write_fd) = (fds[0], fds[1]);
            let mut core = WatcherCore {
                fd,
                repo_root: repo_root.clone(),
                ignore,
                wd_to_rel: HashMap::new(),
                rel_to_wd: HashMap::new(),
                dirty,
                event_buf: vec![0u8; EVENT_BUF_LEN],
            };
            if let Err(err) = core.register_tree(&repo_root, "", false) {
                unsafe {
                    libc::close(fd);
                    libc::close(wake_read_fd);
                    libc::close(wake_write_fd);
                }
                return Err(err);
            }
            let shared = Arc::new(Mutex::new(core));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_core = Arc::clone(&shared);
            let thread_stop = Arc::clone(&stop);
            let reader = thread::spawn(move || {
                let mut pfds = [
                    pollfd {
                        fd,
                        events: POLLIN,
                        revents: 0,
                    },
                    pollfd {
                        fd: wake_read_fd,
                        events: POLLIN,
                        revents: 0,
                    },
                ];
                while !thread_stop.load(Ordering::Acquire) {
                    let ready = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, -1) };
                    if ready <= 0 {
                        continue;
                    }
                    if pfds[1].revents & POLLIN != 0 {
                        break;
                    }
                    if pfds[0].revents & POLLIN != 0 {
                        thread_core.lock().drain_events();
                    }
                }
                unsafe {
                    libc::close(wake_read_fd);
                }
            });
            Ok(Self {
                core: shared,
                wake_write_fd,
                stop,
                reader: Some(reader),
            })
        }

        pub(super) fn drain_pending(&self) {
            self.core.lock().drain_events();
        }
    }

    impl Drop for InotifyWatcher {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let byte = [1u8; 1];
            unsafe {
                libc::write(self.wake_write_fd, byte.as_ptr().cast::<c_void>(), 1);
            }
            if let Some(handle) = self.reader.take() {
                let _ = handle.join();
            }
            let fd = self.core.lock().fd;
            unsafe {
                libc::close(self.wake_write_fd);
                libc::close(fd);
            }
        }
    }

    impl WatcherCore {
        fn register_tree(&mut self, dir: &Path, rel: &str, record_entries: bool) -> Result<()> {
            if self.rel_to_wd.contains_key(rel) {
                return Ok(());
            }
            let c_path = CString::new(dir.as_os_str().as_bytes())?;
            let wd = unsafe { libc::inotify_add_watch(self.fd, c_path.as_ptr(), WATCH_MASK) };
            if wd < 0 {
                bail!(
                    "inotify_add_watch failed on {}: {}",
                    dir.display(),
                    std::io::Error::last_os_error()
                );
            }
            self.wd_to_rel.insert(wd, rel.to_string());
            self.rel_to_wd.insert(rel.to_string(), wd);
            let Ok(entries) = fs::read_dir(dir) else {
                return Ok(());
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == ".gitignore" {
                    self.dirty.lock().overflowed = true;
                }
                let Ok(entry_rel) = join_repo_rel(rel, &name) else {
                    continue;
                };
                if is_ignored_repo_path(&entry_rel, &name, &self.ignore) {
                    continue;
                }
                if record_entries {
                    self.record_path(&entry_rel);
                }
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    self.register_tree(&entry.path(), &entry_rel, record_entries)?;
                }
            }
            Ok(())
        }

        fn drain_events(&mut self) {
            let mut buffer = mem::take(&mut self.event_buf);
            loop {
                let read = unsafe {
                    libc::read(self.fd, buffer.as_mut_ptr().cast::<c_void>(), buffer.len())
                };
                if read <= 0 {
                    break;
                }
                self.process_buffer(&buffer[..read as usize]);
            }
            self.event_buf = buffer;
        }

        fn process_buffer(&mut self, bytes: &[u8]) {
            let header_size = mem::size_of::<inotify_event>();
            let mut offset = 0usize;
            while offset + header_size <= bytes.len() {
                let header = unsafe {
                    (bytes.as_ptr().add(offset) as *const inotify_event).read_unaligned()
                };
                offset += header_size;
                let name_len = header.len as usize;
                let name_end = (offset + name_len).min(bytes.len());
                let name_bytes = &bytes[offset..name_end];
                offset = name_end;
                if header.mask & IN_Q_OVERFLOW != 0 {
                    self.dirty.lock().overflowed = true;
                    continue;
                }
                let Some(dir_rel) = self.wd_to_rel.get(&header.wd).cloned() else {
                    continue;
                };
                let entry_name = CStr::from_bytes_until_nul(name_bytes)
                    .ok()
                    .and_then(|c| c.to_str().ok())
                    .filter(|s| !s.is_empty());
                if header.mask & IN_DELETE_SELF != 0 {
                    self.wd_to_rel.remove(&header.wd);
                    if self.rel_to_wd.get(&dir_rel) == Some(&header.wd) {
                        self.rel_to_wd.remove(&dir_rel);
                    }
                    if dir_rel.is_empty() {
                        self.dirty.lock().overflowed = true;
                    } else {
                        self.record_path(&dir_rel);
                    }
                    continue;
                }
                if header.mask & (IN_MOVE_SELF | IN_IGNORED) != 0 {
                    self.wd_to_rel.remove(&header.wd);
                    if self.rel_to_wd.get(&dir_rel) == Some(&header.wd) {
                        self.rel_to_wd.remove(&dir_rel);
                    }
                    self.dirty.lock().overflowed = true;
                    continue;
                }
                let Some(name) = entry_name else {
                    continue;
                };
                let Ok(rel_path) = join_repo_rel(&dir_rel, name) else {
                    continue;
                };
                if is_ignored_repo_path(&rel_path, name, &self.ignore) {
                    continue;
                }
                if name == ".gitignore" {
                    self.dirty.lock().overflowed = true;
                    continue;
                }
                self.record_path(&rel_path);
                if header.mask & IN_ISDIR != 0 {
                    if header.mask & (IN_MOVED_FROM | IN_MOVED_TO | IN_DELETE) != 0 {
                        self.dirty.lock().overflowed = true;
                    }
                    if header.mask & IN_CREATE != 0 {
                        if let Some(old_wd) = self.rel_to_wd.remove(&rel_path) {
                            self.wd_to_rel.remove(&old_wd);
                        }
                        let full = self.repo_root.join(&rel_path);
                        if self.register_tree(&full, &rel_path, true).is_err() {
                            self.dirty.lock().overflowed = true;
                        }
                    }
                }
            }
        }

        fn record_path(&self, rel_path: &str) {
            self.dirty.lock().paths.insert(rel_path.to_string());
        }
    }
}
