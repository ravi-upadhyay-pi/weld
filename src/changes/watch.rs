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
use crate::changes::git::filter_git_ignored;
use crate::changes::git::ignore_config_stamps;
use crate::changes::recheck_candidate_paths;
use crate::changes::recheck_dirs_and_packages;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::RepoId;
use crate::model::Stats;
use crate::repo::FileStamp;
use crate::store::GraphStore;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_TRACKED_DIRTY_PATHS: usize = 512;

#[derive(Default)]
struct DirtySet {
    initialized: bool,
    overflowed: bool,
    paths: BTreeSet<String>,
}

struct RepoWatchState {
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ignore_files: Vec<(PathBuf, Option<FileStamp>)>,
    #[cfg(target_os = "linux")]
    watcher: Option<linux::InotifyWatcher>,
    #[cfg(target_os = "macos")]
    watcher: Option<macos::FSEventsWatcher>,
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn entry_for(&self, repo_id: &RepoId, repo_root: &Path) -> Arc<Mutex<RepoWatchState>> {
        self.repos
            .entry(repo_id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(RepoWatchState {
                    repo_root: repo_root.to_path_buf(),
                    dirty: Arc::new(Mutex::new(DirtySet::default())),
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    ignore_files: Vec::new(),
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    watcher: None,
                }))
            })
            .clone()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl ChangeSource for WatchChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        DefaultChangeSource.reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        DefaultChangeSource.observe_file(repo_root, rel_path, stats)
    }

    fn observe_dir(&self, repo_root: &Path, pkg: &str) -> Result<DirObservation> {
        DefaultChangeSource.observe_dir(repo_root, pkg)
    }

    fn discover_packages(&self, repo_root: &Path) -> Result<Vec<String>> {
        DefaultChangeSource.discover_packages(repo_root)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ChangeSource for WatchChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        if checkout_rev.is_some() {
            return DefaultChangeSource.reconcile_repo(
                repo_id,
                repo_root,
                checkout_rev,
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
        let ignore_changed = state
            .ignore_files
            .iter()
            .any(|(path, expected)| FileStamp::from_path(path) != *expected);
        let needs_full = {
            let dirty = state.dirty.lock();
            root_changed
                || saved.is_none()
                || !dirty.initialized
                || dirty.overflowed
                || ignore_changed
        };
        if needs_full {
            state.repo_root = repo_root.to_path_buf();
            state.ignore_files = ignore_config_stamps(repo_root);
            state.watcher = None;
            let mut dirty = state.dirty.lock();
            dirty.initialized = false;
            dirty.overflowed = false;
            dirty.paths.clear();
            drop(dirty);
            // Start watches before scanning disk to close the TOCTOU window.
            let start_result = start_platform_watcher(repo_root.to_path_buf(), &state.dirty);
            match start_result {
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
        let mut changed = match recheck_candidate_paths(repo_id, repo_root, store, &paths, stats) {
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
            match recheck_dirs_and_packages(repo_id, repo_root, store, &direct_dirs, false) {
                Ok(keys) => changed.extend(keys),
                Err(err) => {
                    state.dirty.lock().overflowed = true;
                    return Err(err);
                }
            }
        }
        // Record watcher-observed paths and ignore transitions so Git fallback stays sound.
        if let Some(mut baseline) = saved {
            let delta_list: Vec<String> = paths.iter().cloned().collect();
            let now_ignored = if baseline.git_head.is_some() {
                filter_git_ignored(repo_root, &delta_list)
            } else {
                BTreeSet::new()
            };
            for path in paths {
                if now_ignored.contains(&path) {
                    baseline.ignored_inputs.insert(path.clone());
                } else {
                    baseline.ignored_inputs.remove(&path);
                }
                baseline.dirty_paths.insert(path);
            }
            if baseline.dirty_paths.len() > MAX_TRACKED_DIRTY_PATHS {
                baseline.dirty_paths.clear();
                baseline.git_head = None;
                state.dirty.lock().overflowed = true;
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

    fn observe_dir(&self, repo_root: &Path, package: &str) -> Result<DirObservation> {
        DefaultChangeSource.observe_dir(repo_root, package)
    }

    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        DefaultChangeSource.observe_dirs_batch(repo_root, packages)
    }

    fn discover_packages(&self, repo_root: &Path) -> Result<Vec<String>> {
        DefaultChangeSource.discover_packages(repo_root)
    }

    fn invalidate_watch_state(&self) {
        for entry in self.repos.iter() {
            let state = entry.value().lock();
            state.dirty.lock().overflowed = true;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record_dirty_path(dirty: &mut DirtySet, rel_path: String) {
    if dirty.overflowed {
        return;
    }
    dirty.paths.insert(rel_path);
    if dirty.paths.len() > MAX_TRACKED_DIRTY_PATHS {
        dirty.overflowed = true;
        dirty.paths.clear();
    }
}

#[cfg(target_os = "linux")]
fn start_platform_watcher(
    repo_root: PathBuf,
    dirty: &Arc<Mutex<DirtySet>>,
) -> Result<linux::InotifyWatcher> {
    linux::InotifyWatcher::start(repo_root, Arc::clone(dirty))
}

#[cfg(target_os = "macos")]
fn start_platform_watcher(
    repo_root: PathBuf,
    dirty: &Arc<Mutex<DirtySet>>,
) -> Result<macos::FSEventsWatcher> {
    macos::FSEventsWatcher::start(repo_root, Arc::clone(dirty))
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
        pub(super) fn start(repo_root: PathBuf, dirty: Arc<Mutex<DirtySet>>) -> Result<Self> {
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
                if is_ignored_repo_path(&entry_rel) {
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
                if is_ignored_repo_path(&rel_path) {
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
            super::record_dirty_path(&mut self.dirty.lock(), rel_path.to_string());
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::ptr;
    use std::slice;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread;
    use std::thread::JoinHandle;

    use anyhow::Result;
    use anyhow::bail;
    use libc::c_char;
    use libc::c_void;
    use parking_lot::Mutex;

    use super::DirtySet;
    use crate::changes::observe::is_ignored_repo_path;

    type CFAllocatorRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFRunLoopRef = *const c_void;
    type CFRunLoopMode = CFStringRef;
    type CFIndex = isize;
    type CFTimeInterval = f64;
    type Boolean = u8;
    type FSEventStreamRef = *mut c_void;
    type ConstFSEventStreamRef = *const c_void;
    type FSEventStreamEventFlags = u32;
    type FSEventStreamEventId = u64;
    type FSEventStreamCreateFlags = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: FSEventStreamEventId = u64::MAX;
    const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: FSEventStreamCreateFlags = 0x0000_0002;
    const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x0000_0010;
    const K_FS_EVENT_STREAM_EVENT_FLAG_MUST_SCAN_SUBDIRS: FSEventStreamEventFlags = 0x0000_0001;
    const K_FS_EVENT_STREAM_EVENT_FLAG_USER_DROPPED: FSEventStreamEventFlags = 0x0000_0002;
    const K_FS_EVENT_STREAM_EVENT_FLAG_KERNEL_DROPPED: FSEventStreamEventFlags = 0x0000_0004;
    const K_FS_EVENT_STREAM_EVENT_FLAG_EVENT_IDS_WRAPPED: FSEventStreamEventFlags = 0x0000_0008;
    const K_FS_EVENT_STREAM_EVENT_FLAG_ROOT_CHANGED: FSEventStreamEventFlags = 0x0000_0020;
    const K_FS_EVENT_STREAM_EVENT_FLAG_MOUNT: FSEventStreamEventFlags = 0x0000_0040;
    const K_FS_EVENT_STREAM_EVENT_FLAG_UNMOUNT: FSEventStreamEventFlags = 0x0000_0080;
    const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_REMOVED: FSEventStreamEventFlags = 0x0000_0200;
    const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_RENAMED: FSEventStreamEventFlags = 0x0000_0800;
    const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_IS_DIR: FSEventStreamEventFlags = 0x0002_0000;
    const OVERFLOW_FLAGS: FSEventStreamEventFlags = K_FS_EVENT_STREAM_EVENT_FLAG_MUST_SCAN_SUBDIRS
        | K_FS_EVENT_STREAM_EVENT_FLAG_USER_DROPPED
        | K_FS_EVENT_STREAM_EVENT_FLAG_KERNEL_DROPPED
        | K_FS_EVENT_STREAM_EVENT_FLAG_EVENT_IDS_WRAPPED
        | K_FS_EVENT_STREAM_EVENT_FLAG_ROOT_CHANGED
        | K_FS_EVENT_STREAM_EVENT_FLAG_MOUNT
        | K_FS_EVENT_STREAM_EVENT_FLAG_UNMOUNT;
    const DIR_TREE_INVALIDATION_FLAGS: FSEventStreamEventFlags =
        K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_RENAMED | K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_REMOVED;
    const RUN_LOOP_SLICE_SECS: CFTimeInterval = 0.2;
    const LATENCY_SECS: CFTimeInterval = 0.05;

    #[repr(C)]
    struct FSEventStreamContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<extern "C" fn(*const c_void)>,
        copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    }

    type FSEventStreamCallback = extern "C" fn(
        stream_ref: ConstFSEventStreamRef,
        client_call_back_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        event_ids: *const FSEventStreamEventId,
    );

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: CFRunLoopMode;
        static kCFTypeArrayCallBacks: c_void;
        fn CFStringCreateWithCString(
            alloc: CFAllocatorRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: CFIndex,
            call_backs: *const c_void,
        ) -> CFArrayRef;
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopRunInMode(
            mode: CFRunLoopMode,
            seconds: CFTimeInterval,
            return_after_source_handled: Boolean,
        ) -> i32;
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn FSEventStreamCreate(
            allocator: CFAllocatorRef,
            callback: FSEventStreamCallback,
            context: *mut FSEventStreamContext,
            paths_to_watch: CFArrayRef,
            since_when: FSEventStreamEventId,
            latency: CFTimeInterval,
            flags: FSEventStreamCreateFlags,
        ) -> FSEventStreamRef;
        fn FSEventStreamScheduleWithRunLoop(
            stream_ref: FSEventStreamRef,
            run_loop: CFRunLoopRef,
            run_loop_mode: CFRunLoopMode,
        );
        fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> Boolean;
        fn FSEventStreamFlushSync(stream_ref: FSEventStreamRef);
        fn FSEventStreamStop(stream_ref: FSEventStreamRef);
        fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
        fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
    }

    struct CallbackContext {
        repo_root: PathBuf,
        dirty: Arc<Mutex<DirtySet>>,
    }

    pub(super) struct FSEventsWatcher {
        stream: usize,
        run_loop: usize,
        context_ptr: usize,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl FSEventsWatcher {
        pub(super) fn start(repo_root: PathBuf, dirty: Arc<Mutex<DirtySet>>) -> Result<Self> {
            let canonical_root = fs::canonicalize(&repo_root).unwrap_or(repo_root);
            let root_c = CString::new(canonical_root.as_os_str().as_bytes())?;
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(usize, usize, usize)>>(1);
            let handle = thread::spawn(move || {
                let ctx_box = Box::new(CallbackContext {
                    repo_root: canonical_root,
                    dirty,
                });
                let ctx_ptr = Box::into_raw(ctx_box);
                let mut stream_ctx = FSEventStreamContext {
                    version: 0,
                    info: ctx_ptr.cast::<c_void>(),
                    retain: None,
                    release: None,
                    copy_description: None,
                };
                // SAFETY: `root_c` is a valid NUL-terminated UTF-8 path string.
                let cf_path = unsafe {
                    CFStringCreateWithCString(
                        ptr::null(),
                        root_c.as_ptr(),
                        K_CF_STRING_ENCODING_UTF8,
                    )
                };
                if cf_path.is_null() {
                    // SAFETY: `ctx_ptr` was created via `Box::into_raw` and never handed to a stream.
                    unsafe { drop(Box::from_raw(ctx_ptr)) };
                    let _ = ready_tx.send(Err(anyhow::anyhow!("CFStringCreateWithCString failed")));
                    return;
                }
                let values = [cf_path];
                // SAFETY: `values` holds one retained `CFStringRef` and `kCFTypeArrayCallBacks` is valid.
                let cf_array = unsafe {
                    CFArrayCreate(
                        ptr::null(),
                        values.as_ptr(),
                        1,
                        ptr::addr_of!(kCFTypeArrayCallBacks),
                    )
                };
                // SAFETY: `cf_array` retains `cf_path` or we are releasing it on error.
                unsafe { CFRelease(cf_path) };
                if cf_array.is_null() {
                    // SAFETY: `ctx_ptr` was created via `Box::into_raw` and never handed to a stream.
                    unsafe { drop(Box::from_raw(ctx_ptr)) };
                    let _ = ready_tx.send(Err(anyhow::anyhow!("CFArrayCreate failed")));
                    return;
                }
                let flags = K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS
                    | K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER;
                // SAFETY: `stream_ctx`, `cf_array`, and `on_fs_event` remain valid for the stream lifetime.
                let stream = unsafe {
                    FSEventStreamCreate(
                        ptr::null(),
                        on_fs_event,
                        &mut stream_ctx,
                        cf_array,
                        K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
                        LATENCY_SECS,
                        flags,
                    )
                };
                // SAFETY: `FSEventStreamCreate` retains its own copy of the paths array.
                unsafe { CFRelease(cf_array) };
                if stream.is_null() {
                    // SAFETY: `ctx_ptr` was never registered with an active stream.
                    unsafe { drop(Box::from_raw(ctx_ptr)) };
                    let _ = ready_tx.send(Err(anyhow::anyhow!("FSEventStreamCreate failed")));
                    return;
                }
                // SAFETY: `CFRunLoopGetCurrent` returns the current thread's run loop.
                let run_loop = unsafe { CFRunLoopGetCurrent() };
                // SAFETY: `stream` and `run_loop` are valid; `kCFRunLoopDefaultMode` is a valid global.
                unsafe {
                    FSEventStreamScheduleWithRunLoop(stream, run_loop, kCFRunLoopDefaultMode);
                }
                // SAFETY: `stream` is scheduled on `run_loop`.
                let started = unsafe { FSEventStreamStart(stream) };
                if started == 0 {
                    // SAFETY: clean up the unstarted stream before dropping `ctx_ptr`.
                    unsafe {
                        FSEventStreamInvalidate(stream);
                        FSEventStreamRelease(stream);
                        drop(Box::from_raw(ctx_ptr));
                    }
                    let _ = ready_tx.send(Err(anyhow::anyhow!("FSEventStreamStart failed")));
                    return;
                }
                // SAFETY: `CFRetain` keeps `run_loop` valid across thread exit until `Drop` calls `CFRelease`.
                let retained_run_loop = unsafe { CFRetain(run_loop) };
                let _ = ready_tx.send(Ok((
                    stream as usize,
                    retained_run_loop as usize,
                    ctx_ptr as usize,
                )));
                while !thread_stop.load(Ordering::Acquire) {
                    // SAFETY: runs the dedicated thread's loop in bounded slices so `Drop` cannot deadlock on startup race.
                    unsafe {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, RUN_LOOP_SLICE_SECS, 0);
                    }
                }
            });
            match ready_rx.recv() {
                Ok(Ok((stream, run_loop, context_ptr))) => Ok(Self {
                    stream,
                    run_loop,
                    context_ptr,
                    stop,
                    thread: Some(handle),
                }),
                Ok(Err(err)) => {
                    let _ = handle.join();
                    Err(err)
                }
                Err(err) => {
                    let _ = handle.join();
                    bail!("FSEvents thread exited before startup: {err}")
                }
            }
        }

        pub(super) fn drain_pending(&self) {
            let stream = self.stream as FSEventStreamRef;
            // SAFETY: `stream` is started and alive until `Drop` stops and joins the run loop.
            unsafe { FSEventStreamFlushSync(stream) };
        }
    }

    impl Drop for FSEventsWatcher {
        fn drop(&mut self) {
            let stream = self.stream as FSEventStreamRef;
            let run_loop = self.run_loop as CFRunLoopRef;
            self.stop.store(true, Ordering::Release);
            // SAFETY: `run_loop` is retained until after join and stream teardown.
            unsafe {
                CFRunLoopStop(run_loop);
                CFRunLoopWakeUp(run_loop);
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            // SAFETY: the run loop thread has exited, so no callbacks can observe `context_ptr`.
            unsafe {
                FSEventStreamStop(stream);
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                CFRelease(run_loop);
                drop(Box::from_raw(self.context_ptr as *mut CallbackContext));
            }
        }
    }

    extern "C" fn on_fs_event(
        _stream_ref: ConstFSEventStreamRef,
        client_call_back_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        _event_ids: *const FSEventStreamEventId,
    ) {
        if client_call_back_info.is_null() || event_paths.is_null() || event_flags.is_null() {
            return;
        }
        // SAFETY: `client_call_back_info` points to `CallbackContext` alive until `Drop`.
        let ctx = unsafe { &*(client_call_back_info as *const CallbackContext) };
        // SAFETY: FSEvents passes `num_events` C string pointers and `num_events` flags.
        let paths =
            unsafe { slice::from_raw_parts(event_paths as *const *const c_char, num_events) };
        let flags = unsafe { slice::from_raw_parts(event_flags, num_events) };
        let mut dirty = ctx.dirty.lock();
        for (raw_path, flag) in paths.iter().zip(flags.iter()) {
            if flag & OVERFLOW_FLAGS != 0 {
                dirty.overflowed = true;
                dirty.paths.clear();
                continue;
            }
            if raw_path.is_null() {
                continue;
            }
            // SAFETY: FSEvents provides valid NUL-terminated UTF-8 path strings.
            let Ok(path_str) = (unsafe { CStr::from_ptr(*raw_path) }).to_str() else {
                dirty.overflowed = true;
                dirty.paths.clear();
                continue;
            };
            let event_path = Path::new(path_str);
            if event_path == ctx.repo_root {
                dirty.overflowed = true;
                dirty.paths.clear();
                continue;
            }
            let Some(rel_path) = relativize_event_path(&ctx.repo_root, event_path) else {
                continue;
            };
            if is_ignored_repo_path(&rel_path) {
                continue;
            }
            if rel_path == ".gitignore"
                || rel_path.ends_with("/.gitignore")
                || (flag & K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_IS_DIR != 0
                    && flag & DIR_TREE_INVALIDATION_FLAGS != 0)
            {
                dirty.overflowed = true;
                dirty.paths.clear();
                continue;
            }
            super::record_dirty_path(&mut dirty, rel_path);
        }
    }

    fn relativize_event_path(repo_root: &Path, event_path: &Path) -> Option<String> {
        let stripped = event_path.strip_prefix(repo_root).ok()?;
        let rel = stripped.to_string_lossy().replace('\\', "/");
        let trimmed = rel.trim_matches('/');
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}
