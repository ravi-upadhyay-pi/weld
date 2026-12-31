mod git;
mod observe;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use git::build_baseline;
use git::compute_git_candidates;
use git::filter_git_ignored;
use git::inspect_git;
#[cfg(test)]
use git::parse_porcelain_z;
use observe::observe_dirs_batch;

pub use git::is_git_ignored;
pub use observe::discover_repo_packages;
pub use observe::observe_dir;
pub use observe::observe_file;

use crate::label::parent_rel_dir;
use crate::model::Baseline;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::Stats;
use crate::model::Value;
use crate::store::GraphStore;

/// Result of reconciling persisted baseline observations against the live repository.
pub struct ReconcileOutcome {
    pub mode: &'static str,
    pub changed_keys: Vec<String>,
}

/// Discovers the repository root from explicit override or walking up for `REPO.toml` or `.git`.
pub fn find_repo_root(explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return path
            .canonicalize()
            .map_err(|err| anyhow!("invalid --repo '{}': {err}", path.display()));
    }
    let mut cursor = cwd;
    loop {
        if cursor.join("REPO.toml").exists() || cursor.join(".git").exists() {
            return cursor.canonicalize().map_err(Into::into);
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
    bail!(
        "could not locate repository root (no REPO.toml or .git found above '{}'); pass --repo",
        cwd.display()
    );
}

/// Reconciles changes since the saved baseline using Git delta when sound, else rehash fallback.
pub fn reconcile(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<ReconcileOutcome> {
    let repo_root_str = repo_root.to_string_lossy().to_string();
    let git = inspect_git(repo_root);
    let (outcome, ignored) = if store.cold_start {
        (
            ReconcileOutcome {
                mode: "cold",
                changed_keys: Vec::new(),
            },
            BTreeSet::new(),
        )
    } else {
        let saved = store.baseline.clone();
        let candidates = match git.as_ref() {
            Some(snap) if !snap.is_shallow && !store.rehomed => {
                compute_git_candidates(repo_root, &saved, snap)?
            }
            _ => None,
        };
        match candidates {
            Some(paths) => {
                reconcile_git_delta(repo_root, git.is_some(), saved, paths, store, stats)?
            }
            None => reconcile_rehash_fallback(repo_root, git.is_some(), store, stats)?,
        }
    };
    store.set_baseline(build_baseline(&repo_root_str, git.as_ref(), ignored));
    Ok(outcome)
}

fn reconcile_git_delta(
    repo_root: &Path,
    has_git: bool,
    saved: Baseline,
    mut paths: BTreeSet<String>,
    store: &mut GraphStore,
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
    stats.git_delta_paths = paths.len() as u64;
    stats.dirty_rechecked_paths = saved.dirty_paths.union(&saved.untracked_paths).count() as u64;
    let (mut changed, checked_files) = recheck_candidate_paths(repo_root, store, &paths, stats)?;
    let ignored_inputs = if has_git {
        let mut candidates: Vec<String> = saved.ignored_inputs.iter().cloned().collect();
        candidates.extend(checked_files);
        filter_git_ignored(repo_root, &candidates)
    } else {
        BTreeSet::new()
    };
    if ignored_inputs != saved.ignored_inputs {
        // Tracked/ignored transitions (e.g. `git rm --cached`) change directory visibility without changing file bytes.
        let mut dirs = BTreeSet::new();
        let mut check_packages = false;
        for path in saved.ignored_inputs.symmetric_difference(&ignored_inputs) {
            check_packages |= is_build_path(path);
            insert_ancestor_dirs(path, &mut dirs);
        }
        changed.extend(recheck_dirs_and_packages(
            repo_root,
            store,
            &dirs,
            check_packages,
            stats,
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
    repo_root: &Path,
    has_git: bool,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<(ReconcileOutcome, BTreeSet<String>)> {
    let (changed, observed_files) = rehash_all_observations(repo_root, store, stats)?;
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

fn recheck_candidate_paths(
    repo_root: &Path,
    store: &mut GraphStore,
    paths: &BTreeSet<String>,
    stats: &mut Stats,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut changed = Vec::new();
    let mut checked_files = Vec::new();
    let mut dirs_to_check = BTreeSet::new();
    let mut check_repo_packages = false;
    for path in paths {
        let key = Key::SourceFile { path: path.clone() }.encode();
        if is_build_path(path) {
            check_repo_packages = true;
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
        let Some(existing) = store.get_node(&key, stats)? else {
            insert_ancestor_dirs(path, &mut dirs_to_check);
            continue;
        };
        checked_files.push(path.clone());
        let new_value = Value::SourceFile(observe_file(repo_root, path, stats)?);
        if update_observation(store, existing, new_value, stats)? {
            changed.push(key);
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
    }
    changed.extend(recheck_dirs_and_packages(
        repo_root,
        store,
        &dirs_to_check,
        check_repo_packages,
        stats,
    )?);
    Ok((changed, checked_files))
}

fn rehash_all_observations(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut changed = Vec::new();
    let mut observed_files = Vec::new();
    for key in store.list_keys_by_kind("source_file", stats)? {
        let Some(Key::SourceFile { path }) = Key::decode(&key) else {
            continue;
        };
        let Some(existing) = store.get_node(&key, stats)? else {
            continue;
        };
        observed_files.push(path.clone());
        let new_value = Value::SourceFile(observe_file(repo_root, &path, stats)?);
        if update_observation(store, existing, new_value, stats)? {
            changed.push(key);
        }
    }
    let dirs: BTreeSet<String> = store
        .list_keys_by_kind("package_dir", stats)?
        .into_iter()
        .filter_map(|key| match Key::decode(&key) {
            Some(Key::PackageDir { package }) => Some(package),
            _ => None,
        })
        .collect();
    changed.extend(recheck_dirs_and_packages(
        repo_root, store, &dirs, true, stats,
    )?);
    Ok((changed, observed_files))
}

fn recheck_dirs_and_packages(
    repo_root: &Path,
    store: &mut GraphStore,
    dirs: &BTreeSet<String>,
    check_repo_packages: bool,
    stats: &mut Stats,
) -> Result<Vec<String>> {
    let mut existing_dirs = Vec::new();
    let mut packages = Vec::new();
    for dir in dirs {
        let key = Key::PackageDir {
            package: dir.clone(),
        }
        .encode();
        if let Some(existing) = store.get_node(&key, stats)? {
            existing_dirs.push((key, existing));
            packages.push(dir.clone());
        }
    }
    let mut changed = Vec::new();
    if !packages.is_empty() {
        for ((key, existing), obs) in existing_dirs
            .into_iter()
            .zip(observe_dirs_batch(repo_root, &packages)?)
        {
            if update_observation(store, existing, Value::PackageDir(obs), stats)? {
                changed.push(key);
            }
        }
    }
    if check_repo_packages
        && let Some(existing) = store.get_node(&Key::RepoPackages.encode(), stats)?
    {
        let new_value = Value::RepoPackages {
            packages: discover_repo_packages(repo_root)?,
        };
        if update_observation(store, existing, new_value, stats)? {
            changed.push(Key::RepoPackages.encode());
        }
    }
    Ok(changed)
}

fn update_observation(
    store: &mut GraphStore,
    existing: NodeRecord,
    new_value: Value,
    stats: &mut Stats,
) -> Result<bool> {
    if existing
        .value
        .as_ref()
        .is_some_and(|prev| prev.semantic_eq(&new_value))
    {
        return Ok(false);
    }
    let rev = store.alloc_rev();
    store.put_node(
        NodeRecord {
            key: existing.key,
            kind: existing.kind,
            state: NodeState::Valid,
            value_rev: rev,
            value: Some(new_value),
            error: None,
            updated_run_id: store.run_id,
        },
        Some(Vec::new()),
        stats,
    )?;
    Ok(true)
}

fn is_build_path(path: &str) -> bool {
    path == "BUILD" || path.ends_with("/BUILD")
}

fn insert_ancestor_dirs(path: &str, dirs: &mut BTreeSet<String>) {
    let mut current = parent_rel_dir(path);
    while dirs.insert(current.clone()) && !current.is_empty() {
        current = parent_rel_dir(&current);
    }
}

#[cfg(test)]
#[path = "../tests/unit_changes.rs"]
mod tests;
