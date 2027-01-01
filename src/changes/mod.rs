mod git;
mod observe;
pub mod watch;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use dashmap::DashMap;

use crate::cache::local::LocalCache;
use crate::changes::git::GitBaseline;
use crate::changes::git::build_baseline;
use crate::changes::git::compute_git_candidates;
use crate::changes::git::decode_git_baseline;
use crate::changes::git::encode_git_baseline;
use crate::changes::git::filter_git_ignored_refs;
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
    canonical_roots: Arc<DashMap<PathBuf, PathBuf>>,
}

impl DefaultChangeSource {
    /// Creates a change source without persistent file stat stamps.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a change source reusing `stamp_cache` to skip re-hashing unchanged files.
    pub fn with_stamp_cache(stamp_cache: Arc<LocalCache>) -> Self {
        Self {
            stamp_cache: Some(stamp_cache),
            canonical_roots: Arc::new(DashMap::new()),
        }
    }

    fn canonical_root_for(&self, repo_root: &Path) -> PathBuf {
        if self.stamp_cache.is_none() {
            return repo_root.to_path_buf();
        }
        if let Some(cached) = self.canonical_roots.get(repo_root) {
            return cached.value().clone();
        }
        let resolved = canonicalize_clean(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        self.canonical_roots
            .insert(repo_root.to_path_buf(), resolved.clone());
        resolved
    }

    fn reconcile_rehash_fallback(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        has_git: bool,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<(ReconcileOutcome, BTreeSet<String>)> {
        let (changed, observed_files) =
            self.rehash_all_observations(repo_id, repo_root, store, stats)?;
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

    fn rehash_all_observations(
        &self,
        repo_id: &RepoId,
        repo_root: &Path,
        store: &dyn GraphStore,
        stats: &mut Stats,
    ) -> Result<(Vec<Vec<u8>>, Vec<String>)> {
        let canonical_root = self.canonical_root_for(repo_root);
        let mut changed = Vec::new();
        let mut observed_files = Vec::new();
        for (path, encoded) in list_repo_source_files(repo_id, store)? {
            let value = Value::SourceFile(observe_file_with_cache(
                &canonical_root,
                &path,
                self.stamp_cache.as_deref(),
                stats,
            )?);
            observed_files.push(path.clone());
            let key = Key::SourceFile {
                repo: repo_id.clone(),
                path,
            };
            if store.update_observation_if_changed(&key, value)?.is_some() {
                changed.push(encoded);
            }
        }
        let mut existing_dirs = Vec::new();
        for encoded in store.list_keys_by_kind(KeyKind::PackageDir)? {
            if let Ok(Key::PackageDir { repo, pkg }) = Key::decode(&encoded)
                && repo == *repo_id
            {
                existing_dirs.push((pkg, encoded));
            }
        }
        changed.extend(recheck_existing_dirs_and_packages(
            repo_id,
            repo_root,
            self,
            store,
            existing_dirs,
            true,
        )?);
        Ok((changed, observed_files))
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
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    if update_ignored_inputs(&mut git_state.ignored_inputs, repo_root, &path_refs) {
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
        let (outcome, ignored) = if saved.is_none() {
            if has_repo_observations(repo_id, store)? {
                self.reconcile_rehash_fallback(repo_id, repo_root, git.is_some(), store, stats)?
            } else {
                (
                    ReconcileOutcome {
                        mode: "cold",
                        changed_keys: Vec::new(),
                    },
                    BTreeSet::new(),
                )
            }
        } else {
            let saved_git = saved.as_ref().and_then(decode_git_baseline);
            let candidates = match (saved_git.as_ref(), git.as_ref()) {
                (Some(baseline_git), Some(snap)) => {
                    compute_git_candidates(repo_root, baseline_git, snap)
                }
                _ => None,
            };
            match (saved_git, candidates) {
                (Some(baseline_git), Some(paths)) => reconcile_git_delta(
                    repo_id,
                    repo_root,
                    self,
                    baseline_git,
                    paths,
                    store,
                    stats,
                )?,
                _ => {
                    self.reconcile_rehash_fallback(repo_id, repo_root, git.is_some(), store, stats)?
                }
            }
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
        let canonical_root = self.canonical_root_for(repo_root);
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
        discover_repo_packages(repo_root)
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

pub(crate) fn update_ignored_inputs(
    ignored_inputs: &mut BTreeSet<String>,
    repo_root: &Path,
    paths: &[&str],
) -> bool {
    let ignored = filter_git_ignored_refs(repo_root, paths);
    let mut changed = false;
    for &path in paths {
        if ignored.contains(path) {
            changed |= ignored_inputs.insert(path.to_string());
        } else {
            changed |= ignored_inputs.remove(path);
        }
    }
    changed
}

pub(crate) fn recheck_candidate_paths(
    repo_id: &RepoId,
    repo_root: &Path,
    change_source: &dyn ChangeSource,
    store: &dyn GraphStore,
    paths: &BTreeSet<String>,
    include_paths_as_dirs: bool,
    stats: &mut Stats,
) -> Result<Vec<Vec<u8>>> {
    let mut changed = Vec::new();
    let mut dirs_to_check = BTreeSet::new();
    let mut check_repo_packages = false;
    if include_paths_as_dirs {
        dirs_to_check.extend(paths.iter().cloned());
    }
    for path in paths {
        let key = Key::SourceFile {
            repo: repo_id.clone(),
            path: path.clone(),
        };
        let encoded = key.encode();
        let has_node = store.get_node_state(&encoded)?.is_some();
        if !has_node {
            if !is_ignored_repo_path(path) {
                check_repo_packages |= affects_repo_packages(path);
                insert_ancestor_dirs(path, &mut dirs_to_check);
            }
            continue;
        }
        let value = Value::SourceFile(change_source.observe_file(repo_root, path, stats)?);
        if store.update_observation_if_changed(&key, value)?.is_some() {
            changed.push(encoded);
            check_repo_packages |= affects_repo_packages(path);
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
    }
    changed.extend(recheck_dirs_and_packages(
        repo_id,
        repo_root,
        change_source,
        store,
        &dirs_to_check,
        check_repo_packages,
    )?);
    Ok(changed)
}

fn recheck_dirs_and_packages(
    repo_id: &RepoId,
    repo_root: &Path,
    change_source: &dyn ChangeSource,
    store: &dyn GraphStore,
    dirs: &BTreeSet<String>,
    check_repo_packages: bool,
) -> Result<Vec<Vec<u8>>> {
    let mut existing_dirs = Vec::new();
    for dir in dirs {
        let encoded = Key::PackageDir {
            repo: repo_id.clone(),
            pkg: dir.clone(),
        }
        .encode();
        if store.get_node_state(&encoded)?.is_some() {
            existing_dirs.push((dir.clone(), encoded));
        }
    }
    recheck_existing_dirs_and_packages(
        repo_id,
        repo_root,
        change_source,
        store,
        existing_dirs,
        check_repo_packages,
    )
}

fn reconcile_git_delta(
    repo_id: &RepoId,
    repo_root: &Path,
    change_source: &dyn ChangeSource,
    saved: GitBaseline,
    mut paths: BTreeSet<String>,
    store: &dyn GraphStore,
    stats: &mut Stats,
) -> Result<(ReconcileOutcome, BTreeSet<String>)> {
    let mut active_ignored = BTreeSet::new();
    for path in saved.ignored_inputs {
        let encoded = Key::SourceFile {
            repo: repo_id.clone(),
            path: path.clone(),
        }
        .encode();
        if store.get_node_state(&encoded)?.is_some() {
            active_ignored.insert(path);
        }
    }
    paths.extend(active_ignored.iter().cloned());
    if paths.is_empty() {
        return Ok((
            ReconcileOutcome {
                mode: "noop_clean",
                changed_keys: Vec::new(),
            },
            active_ignored,
        ));
    }
    stats.git_delta_paths += paths.len() as u64;
    stats.dirty_rechecked_paths += saved.dirty_paths.union(&saved.untracked_paths).count() as u64;
    let changed = recheck_candidate_paths(
        repo_id,
        repo_root,
        change_source,
        store,
        &paths,
        false,
        stats,
    )?;
    // Ignore rules digest and `.gitignore` files are unchanged on the delta path; check only `paths`.
    // Directory observations evaluate `.gitignore` with `--no-index`, so index-only changes cannot affect them.
    let delta_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    update_ignored_inputs(&mut active_ignored, repo_root, &delta_refs);
    Ok((
        ReconcileOutcome {
            mode: "git_delta",
            changed_keys: changed,
        },
        active_ignored,
    ))
}

fn recheck_existing_dirs_and_packages(
    repo_id: &RepoId,
    repo_root: &Path,
    change_source: &dyn ChangeSource,
    store: &dyn GraphStore,
    existing_dirs: Vec<(String, Vec<u8>)>,
    check_repo_packages: bool,
) -> Result<Vec<Vec<u8>>> {
    let mut changed = Vec::new();
    if !existing_dirs.is_empty() {
        let packages: Vec<String> = existing_dirs.iter().map(|(pkg, _)| pkg.clone()).collect();
        for ((pkg, encoded), obs) in existing_dirs
            .into_iter()
            .zip(change_source.observe_dirs_batch(repo_root, &packages)?)
        {
            let key = Key::PackageDir {
                repo: repo_id.clone(),
                pkg,
            };
            if store
                .update_observation_if_changed(&key, Value::PackageDir(obs))?
                .is_some()
            {
                changed.push(encoded);
            }
        }
    }
    if !check_repo_packages {
        return Ok(changed);
    }
    let pkg_key = Key::RepoPackages {
        repo: repo_id.clone(),
    };
    let encoded = pkg_key.encode();
    if store.get_node_state(&encoded)?.is_none() {
        return Ok(changed);
    }
    let value = Value::RepoPackages {
        packages: change_source.discover_packages(repo_root)?,
    };
    if store
        .update_observation_if_changed(&pkg_key, value)?
        .is_some()
    {
        changed.push(encoded);
    }
    Ok(changed)
}

fn list_repo_source_files(
    repo_id: &RepoId,
    store: &dyn GraphStore,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    for encoded in store.list_keys_by_kind(KeyKind::SourceFile)? {
        if let Ok(Key::SourceFile { repo, path }) = Key::decode(&encoded)
            && repo == *repo_id
        {
            entries.push((path, encoded));
        }
    }
    Ok(entries)
}

fn has_repo_observations(repo_id: &RepoId, store: &dyn GraphStore) -> Result<bool> {
    let pkg_key = Key::RepoPackages {
        repo: repo_id.clone(),
    }
    .encode();
    if store.get_node_state(&pkg_key)?.is_some() {
        return Ok(true);
    }
    for kind in [KeyKind::SourceFile, KeyKind::PackageDir] {
        for encoded in store.list_keys_by_kind(kind)? {
            let matches = match Key::decode(&encoded) {
                Ok(Key::SourceFile { repo, .. } | Key::PackageDir { repo, .. }) => repo == *repo_id,
                _ => false,
            };
            if matches {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn insert_ancestor_dirs(path: &str, dirs: &mut BTreeSet<String>) {
    let mut current = parent_rel_dir(path);
    while dirs.insert(current.clone()) && !current.is_empty() {
        current = parent_rel_dir(&current);
    }
}

fn affects_repo_packages(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, base)| base);
    name == "BUILD" || name == MANIFEST_FILE
}

#[cfg(test)]
#[path = "../../tests/unit_changes.rs"]
mod tests;
