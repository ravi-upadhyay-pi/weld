mod git;
mod observe;
pub mod watch;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;

use crate::cache::local::LocalCache;
use crate::changes::git::GitBaseline;
use crate::changes::git::build_baseline;
use crate::changes::git::compute_git_candidates;
use crate::changes::git::decode_git_baseline;
use crate::changes::git::encode_git_baseline;
use crate::changes::git::inspect_git;
#[cfg(test)]
use crate::changes::git::parse_porcelain_z;
use crate::changes::observe::observe_file_with_cache;
use crate::fs_util::canonicalize_clean;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::MANIFEST_FILE;
use crate::model::RepoId;
use crate::model::Stats;
use crate::model::Value;
use crate::model::label::parent_rel_dir;
use crate::store::GraphStore;

pub use crate::changes::git::filter_git_ignored;
pub use crate::changes::git::filter_git_ignored_rules;
pub use crate::changes::observe::discover_repo_packages;
pub use crate::changes::observe::is_ignored_repo_path;
pub use crate::changes::observe::observe_dir;
pub use crate::changes::observe::observe_dirs_batch;
pub use crate::changes::observe::observe_file;
pub use crate::changes::observe::observe_host_file;
pub use crate::changes::watch::WatchChangeSource;
pub use crate::model::WatcherMode;
pub use crate::model::parse_watcher_mode;
pub use crate::model::resolve_watcher_mode;

/// Result of reconciling one repository's persisted baseline against live disk state.
pub struct ReconcileOutcome {
    pub mode: &'static str,
    pub changed_keys: Vec<Vec<u8>>,
}

/// Outcome of blocking until filesystem changes occur in watch mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchWaitStatus {
    Changed,
    Timeout,
    Cancelled,
    Unsupported,
}

/// Boundary trait observing workspace files, directories, and repository deltas.
pub trait ChangeSource: Send + Sync {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome>;
    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation>;
    fn observe_dir(&self, repo_root: &Path, package: &str) -> Result<DirObservation>;
    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        packages
            .iter()
            .map(|pkg| self.observe_dir(repo_root, pkg))
            .collect()
    }
    fn discover_packages(&self, repo_root: &Path) -> Result<Vec<String>>;
    /// Returns the subset of `paths` ignored by VCS rules (even if currently tracked).
    fn filter_ignored_paths(&self, _repo_root: &Path, _paths: &[String]) -> BTreeSet<String> {
        BTreeSet::new()
    }
    /// Updates persisted baseline ignore state for newly observed source paths.
    fn record_new_sources(
        &self,
        _repo_id: &RepoId,
        _repo_root: &Path,
        _paths: &[String],
        _store: &dyn GraphStore,
    ) {
    }
    /// Marks any resident OS-watcher state as needing a full rescan on the next reconcile.
    fn invalidate_watch_state(&self) {}
    /// Returns true when this change source can block for live filesystem edits.
    fn supports_watch_wait(&self) -> bool {
        false
    }
    /// Waits until a filesystem edit settles after `debounce`, `timeout` expires, or `cancel` is set.
    fn wait_for_changes(
        &self,
        _debounce: Duration,
        _timeout: Duration,
        _cancel: &AtomicBool,
    ) -> WatchWaitStatus {
        WatchWaitStatus::Unsupported
    }
}

/// Default Git-accelerated filesystem change source with optional stat-stamp caching.
#[derive(Default, Clone)]
pub struct DefaultChangeSource {
    stamp_cache: Option<Arc<LocalCache>>,
}

impl DefaultChangeSource {
    /// Creates a change source without persistent file stat stamps.
    pub fn new() -> Self {
        Self { stamp_cache: None }
    }

    /// Creates a change source reusing `stamp_cache` to skip re-hashing unchanged non-Git files.
    pub fn with_stamp_cache(stamp_cache: Arc<LocalCache>) -> Self {
        Self {
            stamp_cache: Some(stamp_cache),
        }
    }
}

/// Reconciles changes for `repo_id` using the default Git-accelerated change source.
pub fn reconcile_repo(
    repo_id: &RepoId,
    repo_root: &Path,
    checkout_rev: Option<&str>,
    store: &dyn GraphStore,
    stats: &mut Stats,
) -> Result<ReconcileOutcome> {
    DefaultChangeSource::new().reconcile_repo(repo_id, repo_root, checkout_rev, store, stats)
}

/// Updates `GitBaseline::ignored_inputs` incrementally for newly observed `paths` without scanning the full graph.
pub fn record_ignored_inputs_delta(
    repo_id: &RepoId,
    repo_root: &Path,
    paths: &[String],
    store: &dyn GraphStore,
) {
    if paths.is_empty() {
        return;
    }
    let Some(baseline) = store.get_baseline(repo_id) else {
        return;
    };
    let Some(mut git_state) = decode_git_baseline(&baseline) else {
        return;
    };
    if git_state.git_head.is_none() {
        return;
    }
    let ignored = filter_git_ignored(repo_root, paths);
    let mut changed = false;
    for path in paths {
        if ignored.contains(path) {
            changed |= git_state.ignored_inputs.insert(path.clone());
        } else {
            changed |= git_state.ignored_inputs.remove(path);
        }
    }
    if changed {
        store.set_baseline(
            repo_id.clone(),
            encode_git_baseline(
                &baseline.repo_root,
                baseline.checkout_rev.as_deref(),
                &git_state,
            ),
        );
    }
}

/// Refreshes `GitBaseline::ignored_inputs` from all observed `SourceFile` nodes for `repo_id`.
pub fn refresh_ignored_inputs(
    repo_id: &RepoId,
    repo_root: &Path,
    store: &dyn GraphStore,
) -> Result<()> {
    let Some(baseline) = store.get_baseline(repo_id) else {
        return Ok(());
    };
    let Some(mut git_state) = decode_git_baseline(&baseline) else {
        return Ok(());
    };
    if git_state.git_head.is_none() {
        return Ok(());
    }
    git_state.ignored_inputs = collect_ignored_source_inputs(repo_id, repo_root, store)?;
    store.set_baseline(
        repo_id.clone(),
        encode_git_baseline(
            &baseline.repo_root,
            baseline.checkout_rev.as_deref(),
            &git_state,
        ),
    );
    Ok(())
}

impl ChangeSource for DefaultChangeSource {
    fn reconcile_repo(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        checkout_rev: Option<&str>,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<ReconcileOutcome> {
        let saved = store.get_baseline(repo_id);
        if let Some(rev) = checkout_rev
            && let Some(saved_baseline) = saved.as_ref()
            && saved_baseline.checkout_rev.as_deref() == Some(rev)
            && saved_baseline.repo_root == repo_root
            && repo_root.is_dir()
        {
            return Ok(ReconcileOutcome {
                mode: "immutable_rev",
                changed_keys: Vec::new(),
            });
        }
        let git = inspect_git(repo_root);
        let (outcome, ignored) = match saved.as_ref() {
            None => (
                ReconcileOutcome {
                    mode: "cold",
                    changed_keys: Vec::new(),
                },
                if git.is_some() {
                    collect_ignored_source_inputs(repo_id, repo_root, store)?
                } else {
                    BTreeSet::new()
                },
            ),
            Some(saved_baseline) => match decode_git_baseline(saved_baseline) {
                Some(saved_git) => {
                    let candidates = match git.as_ref() {
                        Some(snap) => compute_git_candidates(repo_root, &saved_git, snap)?,
                        None => None,
                    };
                    match candidates {
                        Some(paths) => reconcile_git_delta(
                            repo_id,
                            repo_root,
                            git.is_some(),
                            saved_git,
                            paths,
                            store,
                            stats,
                        )?,
                        None => reconcile_rehash_fallback(
                            repo_id,
                            repo_root,
                            git.is_some(),
                            self.stamp_cache.as_deref(),
                            store,
                            stats,
                        )?,
                    }
                }
                None => reconcile_rehash_fallback(
                    repo_id,
                    repo_root,
                    git.is_some(),
                    self.stamp_cache.as_deref(),
                    store,
                    stats,
                )?,
            },
        };
        store.set_baseline(
            repo_id.clone(),
            build_baseline(repo_root, git.as_ref(), ignored, checkout_rev),
        );
        Ok(outcome)
    }

    fn observe_file(
        &self,
        repo_root: &Path,
        rel_path: &str,
        stats: &mut Stats,
    ) -> Result<FileObservation> {
        let canonical_root = match self.stamp_cache.as_deref() {
            Some(_) => canonicalize_clean(repo_root).unwrap_or_else(|_| repo_root.to_path_buf()),
            None => repo_root.to_path_buf(),
        };
        observe_file_with_cache(
            &canonical_root,
            rel_path,
            self.stamp_cache.as_deref(),
            stats,
        )
    }

    fn observe_dir(&self, repo_root: &Path, package: &str) -> Result<DirObservation> {
        observe::observe_dir(repo_root, package)
    }

    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        observe::observe_dirs_batch(repo_root, packages)
    }

    fn discover_packages(&self, repo_root: &Path) -> Result<Vec<String>> {
        observe::discover_repo_packages(repo_root)
    }

    fn filter_ignored_paths(&self, repo_root: &Path, paths: &[String]) -> BTreeSet<String> {
        filter_git_ignored_rules(repo_root, paths)
    }

    fn record_new_sources(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        paths: &[String],
        store: &dyn GraphStore,
    ) {
        record_ignored_inputs_delta(repo_id, repo_root, paths, store);
    }
}

fn reconcile_git_delta(
    repo_id: &RepoId,
    repo_root: &Path,
    has_git: bool,
    saved: GitBaseline,
    mut paths: BTreeSet<String>,
    store: &dyn GraphStore,
    stats: &mut Stats,
) -> Result<(ReconcileOutcome, BTreeSet<String>)> {
    paths.extend(saved.ignored_inputs.iter().cloned());
    if paths.is_empty() {
        return Ok((
            ReconcileOutcome {
                mode: "noop_clean",
                changed_keys: Vec::new(),
            },
            saved.ignored_inputs,
        ));
    }
    stats.git_delta_paths += paths.len() as u64;
    stats.dirty_rechecked_paths += saved.dirty_paths.union(&saved.untracked_paths).count() as u64;
    let mut changed = recheck_candidate_paths(repo_id, repo_root, store, &paths, stats)?;
    // Ignore rules digest and `.gitignore` files are unchanged on the delta path; check only `paths`.
    let mut ignored_inputs = saved.ignored_inputs.clone();
    if has_git {
        let delta_list: Vec<String> = paths.iter().cloned().collect();
        let now_ignored = filter_git_ignored(repo_root, &delta_list);
        for path in &paths {
            if now_ignored.contains(path) {
                ignored_inputs.insert(path.clone());
            } else {
                ignored_inputs.remove(path);
            }
        }
    } else {
        ignored_inputs.clear();
    }
    if ignored_inputs != saved.ignored_inputs {
        // Tracked/ignored transitions change directory visibility without changing file bytes.
        let mut dirs = BTreeSet::new();
        let mut check_packages = false;
        for path in saved.ignored_inputs.symmetric_difference(&ignored_inputs) {
            check_packages |= affects_repo_packages(path);
            insert_ancestor_dirs(path, &mut dirs);
        }
        changed.extend(recheck_dirs_and_packages(
            repo_id,
            repo_root,
            store,
            &dirs,
            check_packages,
        )?);
    }
    Ok((
        ReconcileOutcome {
            mode: "git_delta",
            changed_keys: changed,
        },
        ignored_inputs,
    ))
}

fn reconcile_rehash_fallback(
    repo_id: &RepoId,
    repo_root: &Path,
    has_git: bool,
    stamp_cache: Option<&LocalCache>,
    store: &dyn GraphStore,
    stats: &mut Stats,
) -> Result<(ReconcileOutcome, BTreeSet<String>)> {
    let (changed, observed_files) =
        rehash_all_observations(repo_id, repo_root, stamp_cache, store, stats)?;
    let ignored_inputs = if has_git {
        filter_git_ignored(repo_root, &observed_files)
    } else {
        BTreeSet::new()
    };
    Ok((
        ReconcileOutcome {
            mode: "rehash_fallback",
            changed_keys: changed,
        },
        ignored_inputs,
    ))
}

pub(crate) fn recheck_candidate_paths(
    repo_id: &RepoId,
    repo_root: &Path,
    store: &dyn GraphStore,
    paths: &BTreeSet<String>,
    stats: &mut Stats,
) -> Result<Vec<Vec<u8>>> {
    let mut changed = Vec::new();
    let mut dirs_to_check = BTreeSet::new();
    let mut check_repo_packages = false;
    for path in paths {
        let key = Key::SourceFile {
            repo: repo_id.clone(),
            path: path.clone(),
        };
        let encoded = key.encode();
        let has_node = store.get_node_state(&encoded)?.is_some();
        if !has_node && is_ignored_repo_path(path) {
            continue;
        }
        if affects_repo_packages(path) {
            check_repo_packages = true;
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
        if !has_node {
            insert_ancestor_dirs(path, &mut dirs_to_check);
            continue;
        }
        let value = Value::SourceFile(observe_file(repo_root, path, stats)?);
        if store.update_observation_if_changed(&key, value)?.is_some() {
            changed.push(encoded);
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
    }
    changed.extend(recheck_dirs_and_packages(
        repo_id,
        repo_root,
        store,
        &dirs_to_check,
        check_repo_packages,
    )?);
    Ok(changed)
}

fn rehash_all_observations(
    repo_id: &RepoId,
    repo_root: &Path,
    stamp_cache: Option<&LocalCache>,
    store: &dyn GraphStore,
    stats: &mut Stats,
) -> Result<(Vec<Vec<u8>>, Vec<String>)> {
    let canonical_root = match stamp_cache {
        Some(_) => canonicalize_clean(repo_root).unwrap_or_else(|_| repo_root.to_path_buf()),
        None => repo_root.to_path_buf(),
    };
    let mut changed = Vec::new();
    let mut observed_files = Vec::new();
    for encoded in store.list_keys_by_kind(KeyKind::SourceFile)? {
        let Ok(Key::SourceFile { repo, path }) = Key::decode(&encoded) else {
            continue;
        };
        if repo != *repo_id {
            continue;
        }
        observed_files.push(path.clone());
        let key = Key::SourceFile {
            repo,
            path: path.clone(),
        };
        let value = Value::SourceFile(observe_file_with_cache(
            &canonical_root,
            &path,
            stamp_cache,
            stats,
        )?);
        if store.update_observation_if_changed(&key, value)?.is_some() {
            changed.push(encoded);
        }
    }
    let mut dirs = BTreeSet::new();
    for encoded in store.list_keys_by_kind(KeyKind::PackageDir)? {
        if let Ok(Key::PackageDir { repo, pkg }) = Key::decode(&encoded)
            && repo == *repo_id
        {
            dirs.insert(pkg);
        }
    }
    changed.extend(recheck_dirs_and_packages(
        repo_id, repo_root, store, &dirs, true,
    )?);
    Ok((changed, observed_files))
}

pub(crate) fn recheck_dirs_and_packages(
    repo_id: &RepoId,
    repo_root: &Path,
    store: &dyn GraphStore,
    dirs: &BTreeSet<String>,
    check_repo_packages: bool,
) -> Result<Vec<Vec<u8>>> {
    let mut existing_dirs = Vec::new();
    let mut packages = Vec::new();
    for dir in dirs {
        let key = Key::PackageDir {
            repo: repo_id.clone(),
            pkg: dir.clone(),
        };
        let encoded = key.encode();
        if store.get_node_state(&encoded)?.is_some() {
            existing_dirs.push((key, encoded));
            packages.push(dir.clone());
        }
    }
    let mut changed = Vec::new();
    if !packages.is_empty() {
        for ((key, encoded), obs) in existing_dirs
            .into_iter()
            .zip(observe_dirs_batch(repo_root, &packages)?)
        {
            if store
                .update_observation_if_changed(&key, Value::PackageDir(obs))?
                .is_some()
            {
                changed.push(encoded);
            }
        }
    }
    if check_repo_packages {
        let pkg_key = Key::RepoPackages {
            repo: repo_id.clone(),
        };
        let encoded = pkg_key.encode();
        if store.get_node_state(&encoded)?.is_some() {
            let value = Value::RepoPackages {
                packages: discover_repo_packages(repo_root)?,
            };
            if store
                .update_observation_if_changed(&pkg_key, value)?
                .is_some()
            {
                changed.push(encoded);
            }
        }
    }
    Ok(changed)
}

fn collect_ignored_source_inputs(
    repo_id: &RepoId,
    repo_root: &Path,
    store: &dyn GraphStore,
) -> Result<BTreeSet<String>> {
    let mut observed_paths = Vec::new();
    for encoded in store.list_keys_by_kind(KeyKind::SourceFile)? {
        if let Ok(Key::SourceFile { repo, path }) = Key::decode(&encoded)
            && repo == *repo_id
        {
            observed_paths.push(path);
        }
    }
    Ok(filter_git_ignored(repo_root, &observed_paths))
}

fn affects_repo_packages(path: &str) -> bool {
    path == "BUILD"
        || path.ends_with("/BUILD")
        || path == MANIFEST_FILE
        || path
            .rsplit_once('/')
            .is_some_and(|(_, name)| name == MANIFEST_FILE)
}

pub(crate) fn insert_ancestor_dirs(path: &str, dirs: &mut BTreeSet<String>) {
    let mut current = parent_rel_dir(path);
    while dirs.insert(current.clone()) && !current.is_empty() {
        current = parent_rel_dir(&current);
    }
}

#[cfg(test)]
#[path = "../../tests/unit_changes.rs"]
mod tests;
