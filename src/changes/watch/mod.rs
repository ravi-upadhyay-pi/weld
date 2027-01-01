#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::BTreeSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::mem;
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;

use anyhow::Result;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dashmap::DashMap;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use parking_lot::Condvar;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use parking_lot::Mutex;

use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::ReconcileOutcome;
use crate::changes::WatchWaitStatus;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::decode_git_baseline;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::encode_git_baseline;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::ignore_config_stamps;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::recheck_candidate_paths;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::recheck_dirs_and_packages;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::update_ignored_inputs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::fs_util::FileStamp;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::model::Baseline;
use crate::model::DirObservation;
use crate::model::FileObservation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::model::Key;
use crate::model::RepoId;
use crate::model::Stats;
use crate::store::GraphStore;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_TRACKED_DIRTY_PATHS: usize = 512;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const WAIT_POLL_SLICE: Duration = Duration::from_millis(200);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);

/// Pluggable OS-watcher change source wrapping a fallback `ChangeSource`.
pub struct WatchChangeSource {
    fallback: Arc<dyn ChangeSource>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    notifier: Arc<ChangeNotifier>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    repos: DashMap<RepoId, Arc<Mutex<RepoWatchState>>>,
}

impl Default for WatchChangeSource {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchChangeSource {
    /// Creates a watcher registry falling back to `DefaultChangeSource`.
    pub fn new() -> Self {
        Self::with_fallback(Arc::new(DefaultChangeSource::new()))
    }

    /// Creates a watcher registry delegating full reconciles, observations, and ignores to `fallback`.
    pub fn with_fallback(fallback: Arc<dyn ChangeSource>) -> Self {
        Self {
            fallback,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            notifier: Arc::new(ChangeNotifier::new()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            repos: DashMap::new(),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn reconcile_repo_impl(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        self.fallback
            .reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn reconcile_repo_impl(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        if checkout_rev.is_some() {
            return self
                .fallback
                .reconcile_repo(repo_id, repo_root, checkout_rev, store, stats);
        }
        let entry = self.entry_for(repo_id, repo_root);
        let mut state = entry.lock();
        let saved = store.get_baseline(repo_id);
        let root_changed = state.repo_root != repo_root
            || saved.as_ref().is_some_and(|b| b.repo_root != repo_root)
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
            return self.reconcile_full_rescan(
                &mut state,
                repo_id,
                repo_root,
                checkout_rev,
                store,
                stats,
            );
        }
        let paths = {
            let mut dirty = state.dirty.lock();
            mem::take(&mut dirty.paths)
        };
        if paths.is_empty() {
            return Ok(ReconcileOutcome {
                mode: "watcher_clean",
                changed_keys: Vec::new(),
            });
        }
        let changed = match recheck_watcher_delta(
            repo_id,
            repo_root,
            self.fallback.as_ref(),
            store,
            &paths,
            stats,
        ) {
            Ok(keys) => keys,
            Err(err) => {
                mark_dirty_overflow(&mut state.dirty.lock());
                return Err(err);
            }
        };
        record_watcher_git_delta(repo_id, repo_root, saved, paths, store);
        Ok(ReconcileOutcome {
            mode: "watcher_delta",
            changed_keys: changed,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn reconcile_full_rescan(
        &self,
        state: &mut RepoWatchState,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        state.repo_root = repo_root.to_path_buf();
        state.ignore_files = ignore_config_stamps(repo_root);
        state.watcher = None;
        let mut dirty = state.dirty.lock();
        dirty.initialized = false;
        dirty.overflowed = false;
        dirty.paths.clear();
        drop(dirty);
        // Start watches before scanning disk to close the TOCTOU window.
        match start_platform_watcher(repo_root.to_path_buf(), &state.dirty) {
            Ok(watcher) => {
                state.watcher = Some(watcher);
            }
            Err(_) => {
                mark_dirty_overflow(&mut state.dirty.lock());
            }
        }
        let outcome =
            self.fallback
                .reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)?;
        if state.watcher.is_some() {
            let mut dirty = state.dirty.lock();
            if !dirty.overflowed {
                dirty.initialized = true;
            }
        }
        Ok(outcome)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn invalidate_watch_state_impl(&self) {}

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn invalidate_watch_state_impl(&self) {
        for entry in self.repos.iter() {
            let state = entry.value().lock();
            mark_dirty_overflow(&mut state.dirty.lock());
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn supports_watch_wait_impl(&self) -> bool {
        false
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn supports_watch_wait_impl(&self) -> bool {
        self.has_active_watcher()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn wait_for_changes_impl(
        &self,
        _debounce: Duration,
        _timeout: Duration,
        _cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        WatchWaitStatus::Unsupported
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wait_for_changes_impl(
        &self,
        debounce: Duration,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        if !self.has_active_watcher() {
            return WatchWaitStatus::Unsupported;
        }
        let deadline = Instant::now() + timeout;
        let observed_seq = self.notifier.current_seq();
        if self.has_pending_dirty() {
            return self.debounce_changes(debounce, deadline, cancel);
        }
        loop {
            if cancel.load(Ordering::Acquire) {
                return WatchWaitStatus::Cancelled;
            }
            let now = Instant::now();
            if now >= deadline {
                return WatchWaitStatus::Timeout;
            }
            let slice = deadline.saturating_duration_since(now).min(WAIT_POLL_SLICE);
            let changed = {
                let mut seq = self.notifier.seq.lock();
                if *seq == observed_seq {
                    let _ = self.notifier.ready.wait_for(&mut seq, slice);
                }
                *seq != observed_seq
            };
            if changed || self.has_pending_dirty() {
                return self.debounce_changes(debounce, deadline, cancel);
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn entry_for(&self, repo_id: &RepoId, repo_root: &Path) -> Arc<Mutex<RepoWatchState>> {
        self.repos
            .entry(repo_id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(RepoWatchState {
                    repo_root: repo_root.to_path_buf(),
                    dirty: Arc::new(Mutex::new(DirtySet::new(Arc::clone(&self.notifier)))),
                    ignore_files: Vec::new(),
                    watcher: None,
                }))
            })
            .clone()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn has_active_watcher(&self) -> bool {
        self.repos
            .iter()
            .any(|entry| entry.value().lock().watcher.is_some())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn has_pending_dirty(&self) -> bool {
        self.repos.iter().any(|entry| {
            let state = entry.value().lock();
            if state.watcher.is_none() {
                return false;
            }
            let dirty = state.dirty.lock();
            dirty.overflowed || !dirty.paths.is_empty()
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn debounce_changes(
        &self,
        debounce: Duration,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        if debounce.is_zero() {
            return WatchWaitStatus::Changed;
        }
        let started = Instant::now();
        let max_until = (started + MAX_DEBOUNCE_WINDOW.max(debounce)).min(deadline);
        let mut quiet_until = (started + debounce).min(max_until);
        let mut seen_seq = self.notifier.current_seq();
        loop {
            if cancel.load(Ordering::Acquire) {
                return WatchWaitStatus::Cancelled;
            }
            let now = Instant::now();
            if now >= quiet_until || now >= max_until {
                return WatchWaitStatus::Changed;
            }
            let wait_time = quiet_until
                .saturating_duration_since(now)
                .min(WAIT_POLL_SLICE);
            let mut seq = self.notifier.seq.lock();
            if *seq == seen_seq {
                let _ = self.notifier.ready.wait_for(&mut seq, wait_time);
            }
            if *seq != seen_seq {
                seen_seq = *seq;
                quiet_until = (Instant::now() + debounce).min(max_until);
            }
        }
    }
}

impl ChangeSource for WatchChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        self.reconcile_repo_impl(repo_id, repo_root, checkout_rev, store, stats)
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        self.fallback.observe_file(repo_root, rel_path, stats)
    }

    fn observe_dir(&self, repo_root: &Path, package: &str) -> Result<DirObservation> {
        self.fallback.observe_dir(repo_root, package)
    }

    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        self.fallback.observe_dirs_batch(repo_root, packages)
    }

    fn discover_packages(&self, repo_root: &Path) -> Result<Vec<String>> {
        self.fallback.discover_packages(repo_root)
    }

    fn filter_ignored_paths(&self, repo_root: &Path, paths: &[String]) -> BTreeSet<String> {
        self.fallback.filter_ignored_paths(repo_root, paths)
    }

    fn record_new_sources(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        paths: &[String],
        store: &dyn GraphStore,
    ) {
        self.fallback
            .record_new_sources(repo_id, repo_root, paths, store);
    }

    fn invalidate_watch_state(&self) {
        self.invalidate_watch_state_impl();
    }

    fn supports_watch_wait(&self) -> bool {
        self.supports_watch_wait_impl()
    }

    fn wait_for_changes(
        &self,
        debounce: Duration,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        self.wait_for_changes_impl(debounce, timeout, cancel)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
trait PlatformWatcher: Send {
    fn drain_pending(&self);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct ChangeNotifier {
    seq: Mutex<u64>,
    ready: Condvar,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ChangeNotifier {
    fn new() -> Self {
        Self {
            seq: Mutex::new(0),
            ready: Condvar::new(),
        }
    }

    fn current_seq(&self) -> u64 {
        *self.seq.lock()
    }

    fn notify(&self) {
        let mut seq = self.seq.lock();
        *seq = seq.wrapping_add(1);
        self.ready.notify_all();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct DirtySet {
    initialized: bool,
    overflowed: bool,
    paths: BTreeSet<String>,
    // Lock order invariant: always acquire `DirtySet` before `ChangeNotifier::seq`.
    notifier: Arc<ChangeNotifier>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl DirtySet {
    fn new(notifier: Arc<ChangeNotifier>) -> Self {
        Self {
            initialized: false,
            overflowed: false,
            paths: BTreeSet::new(),
            notifier,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct RepoWatchState {
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    ignore_files: Vec<(PathBuf, Option<FileStamp>)>,
    watcher: Option<Box<dyn PlatformWatcher>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn recheck_watcher_delta(
    repo_id: &RepoId,
    repo_root: &Path,
    change_source: &dyn ChangeSource,
    store: &dyn GraphStore,
    paths: &BTreeSet<String>,
    stats: &mut Stats,
) -> Result<Vec<Vec<u8>>> {
    let mut changed =
        recheck_candidate_paths(repo_id, repo_root, change_source, store, paths, stats)?;
    let mut direct_dirs = BTreeSet::new();
    for path in paths {
        let key = Key::PackageDir {
            repo: repo_id.clone(),
            pkg: path.clone(),
        }
        .encode();
        if store.get_node_state(&key)?.is_some() {
            direct_dirs.insert(path.clone());
        }
    }
    if !direct_dirs.is_empty() {
        changed.extend(recheck_dirs_and_packages(
            repo_id,
            repo_root,
            store,
            &direct_dirs,
            false,
        )?);
    }
    Ok(changed)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record_watcher_git_delta(
    repo_id: &RepoId,
    repo_root: &Path,
    saved: Option<Baseline>,
    paths: BTreeSet<String>,
    store: &dyn GraphStore,
) {
    let Some(baseline) = saved else {
        return;
    };
    let Some(mut git_state) = decode_git_baseline(&baseline) else {
        return;
    };
    if git_state.git_head.is_none() {
        return;
    }
    // Record watcher-observed paths and ignore transitions so Git fallback stays sound.
    let delta_list: Vec<String> = paths.iter().cloned().collect();
    update_ignored_inputs(&mut git_state.ignored_inputs, repo_root, &delta_list);
    git_state.dirty_paths.extend(paths);
    if git_state.dirty_paths.len() > MAX_TRACKED_DIRTY_PATHS {
        git_state.dirty_paths.clear();
        git_state.git_head = None;
    }
    store.set_baseline(
        repo_id.clone(),
        encode_git_baseline(
            &baseline.repo_root,
            baseline.checkout_rev.as_deref(),
            &git_state,
        ),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mark_dirty_overflow(dirty: &mut DirtySet) {
    dirty.overflowed = true;
    dirty.paths.clear();
    dirty.notifier.notify();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn record_dirty_path(dirty: &mut DirtySet, rel_path: String) {
    if dirty.overflowed {
        dirty.notifier.notify();
        return;
    }
    dirty.paths.insert(rel_path);
    if dirty.paths.len() > MAX_TRACKED_DIRTY_PATHS {
        mark_dirty_overflow(dirty);
        return;
    }
    dirty.notifier.notify();
}

#[cfg(target_os = "linux")]
fn start_platform_watcher(
    repo_root: PathBuf,
    dirty: &Arc<Mutex<DirtySet>>,
) -> Result<Box<dyn PlatformWatcher>> {
    Ok(Box::new(linux::InotifyWatcher::start(
        repo_root,
        Arc::clone(dirty),
    )?))
}

#[cfg(target_os = "macos")]
fn start_platform_watcher(
    repo_root: PathBuf,
    dirty: &Arc<Mutex<DirtySet>>,
) -> Result<Box<dyn PlatformWatcher>> {
    Ok(Box::new(macos::FSEventsWatcher::start(
        repo_root,
        Arc::clone(dirty),
    )?))
}
