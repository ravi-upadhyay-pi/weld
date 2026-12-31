#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::BTreeSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::ReconcileOutcome;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::decode_git_baseline;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::encode_git_baseline;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::filter_git_ignored;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::git::ignore_config_stamps;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::recheck_candidate_paths;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::changes::recheck_dirs_and_packages;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::fs_util::FileStamp;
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
trait PlatformWatcher: Send {
    fn drain_pending(&self);
}

#[derive(Default)]
struct DirtySet {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    initialized: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    overflowed: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    paths: BTreeSet<String>,
}

struct RepoWatchState {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    repo_root: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    dirty: Arc<Mutex<DirtySet>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ignore_files: Vec<(PathBuf, Option<FileStamp>)>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    watcher: Option<Box<dyn PlatformWatcher>>,
}

/// Pluggable OS-watcher change source wrapping a fallback `ChangeSource`.
pub struct WatchChangeSource {
    fallback: Arc<dyn ChangeSource>,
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
        Self::with_fallback(Arc::new(DefaultChangeSource))
    }

    /// Creates a watcher registry delegating full reconciles, observations, and ignores to `fallback`.
    pub fn with_fallback(fallback: Arc<dyn ChangeSource>) -> Self {
        Self {
            fallback,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            repos: DashMap::new(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn entry_for(&self, repo_id: &RepoId, repo_root: &Path) -> Arc<Mutex<RepoWatchState>> {
        self.repos
            .entry(repo_id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(RepoWatchState {
                    repo_root: repo_root.to_path_buf(),
                    dirty: Arc::new(Mutex::new(DirtySet::default())),
                    ignore_files: Vec::new(),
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
        self.fallback
            .reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        self.fallback.observe_file(repo_root, rel_path, stats)
    }

    fn observe_dir(&self, repo_root: &Path, pkg: &str) -> Result<DirObservation> {
        self.fallback.observe_dir(repo_root, pkg)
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
                    state.dirty.lock().overflowed = true;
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
            return Ok(outcome);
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
        if let Some(baseline) = saved
            && let Some(mut git_state) = decode_git_baseline(&baseline)
        {
            let delta_list: Vec<String> = paths.iter().cloned().collect();
            let now_ignored = if git_state.git_head.is_some() {
                filter_git_ignored(repo_root, &delta_list)
            } else {
                BTreeSet::new()
            };
            for path in paths {
                if now_ignored.contains(&path) {
                    git_state.ignored_inputs.insert(path.clone());
                } else {
                    git_state.ignored_inputs.remove(&path);
                }
                git_state.dirty_paths.insert(path);
            }
            if git_state.dirty_paths.len() > MAX_TRACKED_DIRTY_PATHS {
                git_state.dirty_paths.clear();
                git_state.git_head = None;
                state.dirty.lock().overflowed = true;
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
