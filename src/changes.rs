use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use anyhow::Result;

use crate::cas::hash_file;
use crate::label::is_ignored_repo_entry;
use crate::label::normalize_rel_path;
use crate::label::parent_rel_dir;
use crate::model::Baseline;
use crate::model::DirEntryInfo;
use crate::model::DirObservation;
use crate::model::FileObservation;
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
pub fn find_repo_root(explicit: Option<&Path>, cwd: &Path) -> Result<std::path::PathBuf> {
    if let Some(path) = explicit {
        return path
            .canonicalize()
            .map_err(|err| anyhow::anyhow!("invalid --repo '{}': {err}", path.display()));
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
    anyhow::bail!("could not locate repository root (no REPO.toml or .git found above '{}'); pass --repo", cwd.display());
}

/// Reconciles changes since the saved baseline using Git delta when sound, else rehash fallback.
pub fn reconcile(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<ReconcileOutcome> {
    let repo_root_str = repo_root.to_string_lossy().to_string();
    let git_snapshot = inspect_git(repo_root);
    if store.cold_start {
        let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), BTreeSet::new());
        store.set_baseline(baseline);
        return Ok(ReconcileOutcome {
            mode: "cold",
            changed_keys: Vec::new(),
        });
    }
    let saved = store.baseline.clone();
    let candidate_paths = match git_snapshot.as_ref() {
        Some(snap) if !snap.is_shallow && !store.rehomed => {
            compute_git_candidates(repo_root, &saved, snap)?
        }
        _ => None,
    };
    let mut ignored_inputs = saved.ignored_inputs.clone();
    if let Some(mut paths) = candidate_paths {
        paths.extend(saved.ignored_inputs.iter().cloned());
        if paths.is_empty() {
            let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), ignored_inputs);
            store.set_baseline(baseline);
            return Ok(ReconcileOutcome {
                mode: "noop_clean",
                changed_keys: Vec::new(),
            });
        }
        stats.git_delta_paths = paths.len() as u64;
        stats.dirty_rechecked_paths = saved
            .dirty_paths
            .union(&saved.untracked_paths)
            .count() as u64;
        let changed = recheck_candidate_paths(repo_root, store, &paths, stats)?;
        if git_snapshot.is_some() {
            refresh_ignored_inputs(repo_root, &mut ignored_inputs);
        }
        let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), ignored_inputs);
        store.set_baseline(baseline);
        return Ok(ReconcileOutcome {
            mode: "git_delta",
            changed_keys: changed,
        });
    }
    let changed = rehash_all_observations(repo_root, store, stats)?;
    let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), ignored_inputs);
    store.set_baseline(baseline);
    Ok(ReconcileOutcome {
        mode: "rehash_fallback",
        changed_keys: changed,
    })
}

/// Observes a single repo-relative file path without mutating the graph.
pub fn observe_file(repo_root: &Path, rel_path: &str, stats: &mut Stats) -> Result<FileObservation> {
    let full = repo_root.join(rel_path);
    let Ok(meta) = fs::symlink_metadata(&full) else {
        return Ok(FileObservation::Missing);
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(&full)?;
        return Ok(FileObservation::Symlink {
            target: target.to_string_lossy().to_string(),
        });
    }
    if meta.is_dir() {
        return Ok(FileObservation::Directory);
    }
    let (sha256, executable) = hash_file(&full)?;
    stats.files_hashed += 1;
    Ok(FileObservation::File { sha256, executable })
}

/// Observes immediate entries of a package directory (excluding ignored directories).
pub fn observe_dir(repo_root: &Path, package: &str) -> Result<DirObservation> {
    let full = if package.is_empty() {
        repo_root.to_path_buf()
    } else {
        repo_root.join(package)
    };
    if !full.is_dir() {
        return Ok(DirObservation {
            exists: false,
            has_build_file: false,
            entries: Vec::new(),
        });
    }
    let mut entries = Vec::new();
    let mut has_build_file = false;
    for entry in fs::read_dir(&full)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_repo_entry(&name) {
            continue;
        }
        let is_dir = entry.file_type()?.is_dir();
        if !is_dir && name == "BUILD" {
            has_build_file = true;
        }
        entries.push(DirEntryInfo { name, is_dir });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(DirObservation {
        exists: true,
        has_build_file,
        entries,
    })
}

/// Discovers all packages containing a `BUILD` file inside `repo_root`.
pub fn discover_repo_packages(repo_root: &Path) -> Result<Vec<String>> {
    let mut packages = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(pkg) = stack.pop() {
        let obs = observe_dir(repo_root, &pkg)?;
        if !obs.exists {
            continue;
        }
        if obs.has_build_file {
            packages.push(pkg.clone());
        }
        for entry in obs.entries {
            if entry.is_dir {
                let child = if pkg.is_empty() {
                    entry.name
                } else {
                    format!("{pkg}/{}", entry.name)
                };
                stack.push(child);
            }
        }
    }
    packages.sort();
    Ok(packages)
}

/// Checks whether a repo-relative file path is ignored by Git (for safe future rechecking).
pub fn is_git_ignored(repo_root: &Path, rel_path: &str) -> bool {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["check-ignore", "-q", "--"])
        .arg(rel_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    else {
        return false;
    };
    output.success()
}

struct GitSnapshot {
    head: String,
    is_shallow: bool,
    dirty_paths: BTreeSet<String>,
    untracked_paths: BTreeSet<String>,
}

fn inspect_git(repo_root: &Path) -> Option<GitSnapshot> {
    let head = run_git_stdout(repo_root, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_string();
    let shallow_raw = run_git_stdout(repo_root, &["rev-parse", "--is-shallow-repository"])?;
    let is_shallow = shallow_raw.trim() == "true";
    let status_raw = run_git_stdout(
        repo_root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--",
            ".",
            ":!weld-out",
        ],
    )?;
    let (dirty_paths, untracked_paths) = parse_porcelain_z(&status_raw)?;
    Some(GitSnapshot {
        head,
        is_shallow,
        dirty_paths,
        untracked_paths,
    })
}

fn compute_git_candidates(
    repo_root: &Path,
    saved: &Baseline,
    snap: &GitSnapshot,
) -> Result<Option<BTreeSet<String>>> {
    let Some(saved_head) = saved.git_head.as_deref() else {
        return Ok(None);
    };
    let mut paths: BTreeSet<String> = BTreeSet::new();
    paths.extend(snap.dirty_paths.iter().cloned());
    paths.extend(snap.untracked_paths.iter().cloned());
    paths.extend(saved.dirty_paths.iter().cloned());
    paths.extend(saved.untracked_paths.iter().cloned());
    if saved_head != snap.head {
        let Some(diff_raw) = run_git_stdout(
            repo_root,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                saved_head,
                &snap.head,
                "--",
                ".",
                ":!weld-out",
            ],
        ) else {
            return Ok(None);
        };
        for item in diff_raw.split('\0') {
            if item.is_empty() {
                continue;
            }
            let Ok(norm) = normalize_rel_path(item) else {
                return Ok(None);
            };
            paths.insert(norm);
        }
    }
    if paths
        .iter()
        .any(|p| p == ".gitignore" || p.ends_with("/.gitignore"))
    {
        return Ok(None);
    }
    Ok(Some(paths))
}

fn recheck_candidate_paths(
    repo_root: &Path,
    store: &mut GraphStore,
    paths: &BTreeSet<String>,
    stats: &mut Stats,
) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    let mut dirs_to_check = BTreeSet::new();
    let mut check_repo_packages = false;
    for path in paths {
        let key = Key::SourceFile { path: path.clone() }.encode();
        let is_build = path == "BUILD" || path.ends_with("/BUILD");
        if is_build {
            check_repo_packages = true;
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
        let Some(existing) = store.get_node(&key, stats)? else {
            insert_ancestor_dirs(path, &mut dirs_to_check);
            continue;
        };
        let obs = observe_file(repo_root, path, stats)?;
        let new_value = Value::SourceFile(obs.clone());
        let same = existing.value.as_ref().is_some_and(|v| v.semantic_eq(&new_value));
        if !same {
            let rev = store.alloc_rev();
            store.put_node(
                NodeRecord {
                    key: key.clone(),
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
            changed.push(key);
            insert_ancestor_dirs(path, &mut dirs_to_check);
        }
    }
    for dir in dirs_to_check {
        if recheck_dir(repo_root, store, &dir, stats)? {
            changed.push(Key::PackageDir { package: dir }.encode());
        }
    }
    if check_repo_packages && recheck_repo_packages(repo_root, store, stats)? {
        changed.push(Key::RepoPackages.encode());
    }
    Ok(changed)
}

fn rehash_all_observations(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    let file_keys = store.list_keys_by_kind("source_file", stats)?;
    for key in file_keys {
        let Some(Key::SourceFile { path }) = Key::decode(&key) else {
            continue;
        };
        let Some(existing) = store.get_node(&key, stats)? else {
            continue;
        };
        let new_value = Value::SourceFile(observe_file(repo_root, &path, stats)?);
        let same = existing.value.as_ref().is_some_and(|v| v.semantic_eq(&new_value));
        if !same {
            let rev = store.alloc_rev();
            store.put_node(
                NodeRecord {
                    key: key.clone(),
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
            changed.push(key);
        }
    }
    let dir_keys = store.list_keys_by_kind("package_dir", stats)?;
    for key in dir_keys {
        let Some(Key::PackageDir { package }) = Key::decode(&key) else {
            continue;
        };
        if recheck_dir(repo_root, store, &package, stats)? {
            changed.push(key);
        }
    }
    if recheck_repo_packages(repo_root, store, stats)? {
        changed.push(Key::RepoPackages.encode());
    }
    Ok(changed)
}

fn recheck_dir(
    repo_root: &Path,
    store: &mut GraphStore,
    package: &str,
    stats: &mut Stats,
) -> Result<bool> {
    let key = Key::PackageDir {
        package: package.to_string(),
    }
    .encode();
    let Some(existing) = store.get_node(&key, stats)? else {
        return Ok(false);
    };
    let new_value = Value::PackageDir(observe_dir(repo_root, package)?);
    let same = existing.value.as_ref().is_some_and(|v| v.semantic_eq(&new_value));
    if same {
        return Ok(false);
    }
    let rev = store.alloc_rev();
    store.put_node(
        NodeRecord {
            key,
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

fn recheck_repo_packages(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<bool> {
    let key = Key::RepoPackages.encode();
    let Some(existing) = store.get_node(&key, stats)? else {
        return Ok(false);
    };
    let new_value = Value::RepoPackages {
        packages: discover_repo_packages(repo_root)?,
    };
    let same = existing.value.as_ref().is_some_and(|v| v.semantic_eq(&new_value));
    if same {
        return Ok(false);
    }
    let rev = store.alloc_rev();
    store.put_node(
        NodeRecord {
            key,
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

fn refresh_ignored_inputs(repo_root: &Path, ignored: &mut BTreeSet<String>) {
    ignored.retain(|path| is_git_ignored(repo_root, path));
}

fn build_baseline(
    repo_root: &str,
    git: Option<&GitSnapshot>,
    ignored_inputs: BTreeSet<String>,
) -> Baseline {
    match git {
        Some(snap) => Baseline {
            repo_root: repo_root.to_string(),
            git_head: Some(snap.head.clone()),
            is_shallow: snap.is_shallow,
            dirty_paths: snap.dirty_paths.clone(),
            untracked_paths: snap.untracked_paths.clone(),
            ignored_inputs,
        },
        None => Baseline {
            repo_root: repo_root.to_string(),
            git_head: None,
            is_shallow: false,
            dirty_paths: BTreeSet::new(),
            untracked_paths: BTreeSet::new(),
            ignored_inputs,
        },
    }
}

fn run_git_stdout(repo_root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).args(args);
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn insert_ancestor_dirs(path: &str, dirs: &mut BTreeSet<String>) {
    let mut current = parent_rel_dir(path);
    loop {
        if !dirs.insert(current.clone()) {
            break;
        }
        if current.is_empty() {
            break;
        }
        current = parent_rel_dir(&current);
    }
}

fn parse_porcelain_z(raw: &str) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    let mut dirty = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    let mut iter = raw.split('\0');
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        if entry.len() < 4 {
            return None;
        }
        let code = &entry[..2];
        let path = &entry[3..];
        let target = if code == "??" {
            &mut untracked
        } else {
            &mut dirty
        };
        let norm = normalize_rel_path(path).ok()?;
        target.insert(norm);
        if code.starts_with('R') || code.starts_with('C') {
            let orig = iter.next()?;
            dirty.insert(normalize_rel_path(orig).ok()?);
        }
    }
    Some((dirty, untracked))
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "../tests/unit_changes.rs"]
mod tests;
