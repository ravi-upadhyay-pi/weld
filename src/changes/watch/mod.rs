#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;

use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::ReconcileOutcome;
use crate::changes::WatchWaitStatus;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::RepoId;
use crate::model::Stats;
use crate::store::GraphStore;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use active::DirtySet;
#[cfg(target_os = "linux")]
use active::MAX_TRACKED_DIRTY_PATHS;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use active::PlatformWatcher;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use active::mark_dirty_overflow;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use active::record_dirty_path;

/// Pluggable OS-watcher change source wrapping a fallback `ChangeSource`.
pub struct WatchChangeSource {
    fallback: Arc<dyn ChangeSource>,
    state: active::WatchState,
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
            state: active::WatchState::new(),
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
        self.state.reconcile_repo(
            self.fallback.as_ref(),
            repo_id,
            repo_root,
            checkout_rev,
            store,
            stats,
        )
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
        self.state.invalidate_watch_state();
    }

    fn supports_watch_wait(&self) -> bool {
        self.state.supports_watch_wait()
    }

    fn wait_for_changes(
        &self,
        debounce: Duration,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        self.state.wait_for_changes(debounce, timeout, cancel)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod active {
    use std::collections::BTreeSet;
    use std::mem;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use anyhow::Result;
    use dashmap::DashMap;
    use parking_lot::Condvar;
    use parking_lot::Mutex;

    use crate::changes::ChangeSource;
    use crate::changes::ReconcileOutcome;
    use crate::changes::WatchWaitStatus;
    use crate::changes::git::decode_git_baseline;
    use crate::changes::git::encode_git_baseline;
    use crate::changes::git::ignore_config_stamps;
    use crate::changes::recheck_candidate_paths;
    use crate::changes::update_ignored_inputs;
    use crate::fs_util::FileStamp;
    use crate::model::Baseline;
    use crate::model::RepoId;
    use crate::model::Stats;
    use crate::store::GraphStore;

    pub(super) const MAX_TRACKED_DIRTY_PATHS: usize = 512;
    const WAIT_POLL_SLICE: Duration = Duration::from_millis(200);
    const MAX_DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);

    pub(super) struct WatchState {
        notifier: Arc<ChangeNotifier>,
        repos: DashMap<RepoId, Arc<Mutex<RepoWatchState>>>,
    }

    pub(super) trait PlatformWatcher: Send {
        fn drain_pending(&self);
    }

    struct ChangeNotifier {
        seq: Mutex<u64>,
        ready: Condvar,
    }

    pub(super) struct DirtySet {
        pub(super) initialized: bool,
        pub(super) overflowed: bool,
        pub(super) paths: BTreeSet<String>,
        // Lock order invariant: always acquire `DirtySet` before `ChangeNotifier::seq`.
        notifier: Arc<ChangeNotifier>,
    }

    struct RepoWatchState {
        repo_root: PathBuf,
        dirty: Arc<Mutex<DirtySet>>,
        ignore_files: Vec<(PathBuf, Option<FileStamp>)>,
        watcher: Option<Box<dyn PlatformWatcher>>,
    }

    impl WatchState {
        pub(super) fn new() -> Self {
            Self {
                notifier: Arc::new(ChangeNotifier::new()),
                repos: DashMap::new(),
            }
        }

        pub(super) fn reconcile_repo(
            &self,
            fallback: &dyn ChangeSource,
            repo_id: &RepoId,
            repo_root: &Path,
            checkout_rev: Option<&str>,
            store: &dyn GraphStore,
            stats: &mut Stats,
        ) -> Result<ReconcileOutcome> {
            if checkout_rev.is_some() {
                self.repos.remove(repo_id);
                return fallback.reconcile_repo(repo_id, repo_root, checkout_rev, store, stats);
            }
            let entry = self.entry_for(repo_id, repo_root);
            let mut state = entry.lock();
            let saved = store.get_baseline(repo_id);
            let root_changed = state.repo_root != repo_root
                || saved
                    .as_ref()
                    .is_some_and(|b| b.repo_root != repo_root || b.checkout_rev.is_some())
                || !repo_root.is_dir();
            let ignore_changed = state
                .ignore_files
                .iter()
                .any(|(path, expected)| FileStamp::from_path(path) != *expected);
            let needs_full = root_changed || saved.is_none() || ignore_changed || {
                let dirty = state.dirty.lock();
                !dirty.initialized || dirty.overflowed
            };
            let paths = if needs_full {
                None
            } else {
                if let Some(watcher) = &state.watcher {
                    watcher.drain_pending();
                }
                let mut dirty = state.dirty.lock();
                (!dirty.overflowed).then(|| mem::take(&mut dirty.paths))
            };
            let Some(paths) = paths else {
                return reconcile_full_rescan(
                    fallback,
                    &mut state,
                    repo_id,
                    repo_root,
                    checkout_rev,
                    store,
                    stats,
                );
            };
            if paths.is_empty() {
                return Ok(ReconcileOutcome {
                    mode: "watcher_clean",
                    changed_keys: Vec::new(),
                });
            }
            let changed =
                recheck_candidate_paths(repo_id, repo_root, fallback, store, &paths, true, stats)
                    .inspect_err(|_| mark_dirty_overflow(&mut state.dirty.lock()))?;
            record_watcher_git_delta(repo_id, repo_root, saved, paths, store);
            Ok(ReconcileOutcome {
                mode: "watcher_delta",
                changed_keys: changed,
            })
        }

        pub(super) fn invalidate_watch_state(&self) {
            for entry in self.repo_states() {
                let state = entry.lock();
                if state.watcher.is_some() {
                    mark_dirty_overflow(&mut state.dirty.lock());
                }
            }
        }

        pub(super) fn supports_watch_wait(&self) -> bool {
            self.has_active_watcher()
        }

        pub(super) fn wait_for_changes(
            &self,
            debounce: Duration,
            timeout: Duration,
            cancel: &AtomicBool,
        ) -> WatchWaitStatus {
            if !self.has_active_watcher() {
                return WatchWaitStatus::Unsupported;
            }
            if cancel.load(Ordering::Acquire) {
                return WatchWaitStatus::Cancelled;
            }
            let deadline = Instant::now().checked_add(timeout);
            let observed_seq = self.notifier.current_seq();
            if self.has_pending_dirty() {
                return self.debounce_changes(debounce, deadline, cancel);
            }
            loop {
                if cancel.load(Ordering::Acquire) {
                    return WatchWaitStatus::Cancelled;
                }
                let now = Instant::now();
                if deadline.is_some_and(|limit| now >= limit) {
                    return WatchWaitStatus::Timeout;
                }
                let slice = deadline.map_or(WAIT_POLL_SLICE, |limit| {
                    limit.saturating_duration_since(now).min(WAIT_POLL_SLICE)
                });
                let next_seq = self.notifier.wait_for_change(observed_seq, slice);
                if next_seq != observed_seq || self.has_pending_dirty() {
                    return self.debounce_changes(debounce, deadline, cancel);
                }
            }
        }

        fn repo_states(&self) -> Vec<Arc<Mutex<RepoWatchState>>> {
            self.repos
                .iter()
                .map(|entry| Arc::clone(entry.value()))
                .collect()
        }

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

        fn has_active_watcher(&self) -> bool {
            self.repo_states()
                .into_iter()
                .any(|entry| entry.lock().watcher.is_some())
        }

        fn has_pending_dirty(&self) -> bool {
            self.repo_states().into_iter().any(|entry| {
                let state = entry.lock();
                if state.watcher.is_none() {
                    return false;
                }
                let dirty = state.dirty.lock();
                dirty.overflowed || !dirty.paths.is_empty()
            })
        }

        fn debounce_changes(
            &self,
            debounce: Duration,
            deadline: Option<Instant>,
            cancel: &AtomicBool,
        ) -> WatchWaitStatus {
            if cancel.load(Ordering::Acquire) {
                return WatchWaitStatus::Cancelled;
            }
            if debounce.is_zero() {
                return WatchWaitStatus::Changed;
            }
            let started = Instant::now();
            let max_until = cap_deadline(
                started.checked_add(MAX_DEBOUNCE_WINDOW.max(debounce)),
                deadline,
            );
            let mut quiet_until = cap_deadline(started.checked_add(debounce), max_until);
            let mut seen_seq = self.notifier.current_seq();
            loop {
                if cancel.load(Ordering::Acquire) {
                    return WatchWaitStatus::Cancelled;
                }
                let now = Instant::now();
                if quiet_until.is_some_and(|limit| now >= limit)
                    || max_until.is_some_and(|limit| now >= limit)
                {
                    return WatchWaitStatus::Changed;
                }
                let wait_time = quiet_until.map_or(WAIT_POLL_SLICE, |limit| {
                    limit.saturating_duration_since(now).min(WAIT_POLL_SLICE)
                });
                let next_seq = self.notifier.wait_for_change(seen_seq, wait_time);
                if next_seq != seen_seq {
                    seen_seq = next_seq;
                    quiet_until = cap_deadline(Instant::now().checked_add(debounce), max_until);
                }
            }
        }
    }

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

        fn wait_for_change(&self, expected_seq: u64, timeout: Duration) -> u64 {
            let mut seq = self.seq.lock();
            if *seq == expected_seq {
                let _ = self.ready.wait_for(&mut seq, timeout);
            }
            *seq
        }
    }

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

    fn reconcile_full_rescan(
        fallback: &dyn ChangeSource,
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
        state.watcher = start_platform_watcher(repo_root.to_path_buf(), &state.dirty).ok();
        let outcome = fallback.reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)?;
        if state.watcher.is_some() {
            let mut dirty = state.dirty.lock();
            if !dirty.overflowed {
                dirty.initialized = true;
            }
        }
        Ok(outcome)
    }

    fn cap_deadline(base: Option<Instant>, limit: Option<Instant>) -> Option<Instant> {
        match (base, limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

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
        let delta_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let mut mutated =
            update_ignored_inputs(&mut git_state.ignored_inputs, repo_root, &delta_refs);
        for path in paths {
            mutated |= git_state.dirty_paths.insert(path);
        }
        if git_state.dirty_paths.len() > MAX_TRACKED_DIRTY_PATHS {
            git_state.dirty_paths.clear();
            git_state.git_head = None;
            mutated = true;
        }
        if !mutated {
            return;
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

    pub(super) fn mark_dirty_overflow(dirty: &mut DirtySet) {
        dirty.overflowed = true;
        dirty.paths.clear();
        dirty.notifier.notify();
    }

    pub(super) fn record_dirty_path(dirty: &mut DirtySet, rel_path: String) {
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
        Ok(Box::new(super::linux::InotifyWatcher::start(
            repo_root,
            Arc::clone(dirty),
        )?))
    }

    #[cfg(target_os = "macos")]
    fn start_platform_watcher(
        repo_root: PathBuf,
        dirty: &Arc<Mutex<DirtySet>>,
    ) -> Result<Box<dyn PlatformWatcher>> {
        Ok(Box::new(super::macos::FSEventsWatcher::start(
            repo_root,
            Arc::clone(dirty),
        )?))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod active {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use anyhow::Result;

    use crate::changes::ChangeSource;
    use crate::changes::ReconcileOutcome;
    use crate::changes::WatchWaitStatus;
    use crate::model::RepoId;
    use crate::model::Stats;
    use crate::store::GraphStore;

    pub(super) struct WatchState;

    impl WatchState {
        pub(super) fn new() -> Self {
            Self
        }

        pub(super) fn reconcile_repo(
            &self,
            fallback: &dyn ChangeSource,
            repo_id: &RepoId,
            repo_root: &Path,
            checkout_rev: Option<&str>,
            store: &dyn GraphStore,
            stats: &mut Stats,
        ) -> Result<ReconcileOutcome> {
            fallback.reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)
        }

        pub(super) fn invalidate_watch_state(&self) {}

        pub(super) fn supports_watch_wait(&self) -> bool {
            false
        }

        pub(super) fn wait_for_changes(
            &self,
            _debounce: Duration,
            _timeout: Duration,
            _cancel: &AtomicBool,
        ) -> WatchWaitStatus {
            WatchWaitStatus::Unsupported
        }
    }
}
