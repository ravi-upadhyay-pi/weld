use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::thread;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::cas::hash_file;
use crate::cas::sha256_hex;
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
    if let Some(mut paths) = candidate_paths {
        paths.extend(saved.ignored_inputs.iter().cloned());
        if paths.is_empty() {
            let baseline =
                build_baseline(&repo_root_str, git_snapshot.as_ref(), saved.ignored_inputs);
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
        let (mut changed, checked_files) =
            recheck_candidate_paths(repo_root, store, &paths, stats)?;
        let ignored_inputs = if git_snapshot.is_some() {
            let mut ignore_candidates: Vec<String> = saved.ignored_inputs.iter().cloned().collect();
            ignore_candidates.extend(checked_files);
            filter_git_ignored(repo_root, &ignore_candidates)
        } else {
            BTreeSet::new()
        };
        if ignored_inputs != saved.ignored_inputs {
            // Tracked/ignored transitions (e.g. `git rm --cached`) change directory visibility without changing file bytes.
            let flipped: Vec<String> = saved
                .ignored_inputs
                .symmetric_difference(&ignored_inputs)
                .cloned()
                .collect();
            changed.extend(recheck_dirs_for_paths(repo_root, store, &flipped, stats)?);
        }
        let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), ignored_inputs);
        store.set_baseline(baseline);
        return Ok(ReconcileOutcome {
            mode: "git_delta",
            changed_keys: changed,
        });
    }
    let (changed, observed_files) = rehash_all_observations(repo_root, store, stats)?;
    let ignored_inputs = if git_snapshot.is_some() {
        filter_git_ignored(repo_root, &observed_files)
    } else {
        BTreeSet::new()
    };
    let baseline = build_baseline(&repo_root_str, git_snapshot.as_ref(), ignored_inputs);
    store.set_baseline(baseline);
    Ok(ReconcileOutcome {
        mode: "rehash_fallback",
        changed_keys: changed,
    })
}

/// Observes a single repo-relative file path without mutating the graph.
/// Reports `FileObservation::Symlink` for leaf or intermediate symlink components.
pub fn observe_file(repo_root: &Path, rel_path: &str, stats: &mut Stats) -> Result<FileObservation> {
    let mut cursor = repo_root.to_path_buf();
    let mut last_meta = None;
    for part in rel_path.split('/') {
        cursor.push(part);
        let Ok(meta) = fs::symlink_metadata(&cursor) else {
            return Ok(FileObservation::Missing);
        };
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&cursor)?;
            return Ok(FileObservation::Symlink {
                target: target.to_string_lossy().to_string(),
            });
        }
        last_meta = Some(meta);
    }
    let Some(meta) = last_meta else {
        return Ok(FileObservation::Missing);
    };
    if meta.is_dir() {
        return Ok(FileObservation::Directory);
    }
    let (sha256, executable) = hash_file(&cursor)?;
    stats.files_hashed += 1;
    Ok(FileObservation::File { sha256, executable })
}

/// Observes immediate entries of a package directory (excluding ignored and gitignored entries).
pub fn observe_dir(repo_root: &Path, package: &str) -> Result<DirObservation> {
    if !package.is_empty() && has_symlink_component(repo_root, package) {
        return Ok(DirObservation {
            exists: false,
            has_build_file: false,
            entries: Vec::new(),
        });
    }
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
    let mut raw_entries = Vec::new();
    for entry in fs::read_dir(&full)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_repo_entry(&name) {
            continue;
        }
        let file_type = entry.file_type()?;
        raw_entries.push((name, file_type.is_dir(), file_type.is_file()));
    }
    let check_paths: Vec<String> = raw_entries
        .iter()
        .map(|(name, is_dir, _)| {
            let rel = if package.is_empty() {
                name.clone()
            } else {
                format!("{package}/{name}")
            };
            if *is_dir { format!("{rel}/") } else { rel }
        })
        .collect();
    let ignored = filter_git_ignored(repo_root, &check_paths);
    let mut entries = Vec::new();
    let mut has_build_file = false;
    for (name, is_dir, is_file) in raw_entries {
        let rel = if package.is_empty() {
            name.clone()
        } else {
            format!("{package}/{name}")
        };
        if ignored.contains(&rel) {
            continue;
        }
        if is_file && name == "BUILD" {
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
    prefix: String,
    dirty_paths: BTreeSet<String>,
    untracked_paths: BTreeSet<String>,
    ignore_rules_digest: Option<String>,
}

enum MappedGitPath {
    InRepo(String),
    Outside,
    Invalid,
}

fn inspect_git(repo_root: &Path) -> Option<GitSnapshot> {
    let head = run_git_stdout(repo_root, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_string();
    let shallow_raw = run_git_stdout(repo_root, &["rev-parse", "--is-shallow-repository"])?;
    let is_shallow = shallow_raw.trim() == "true";
    let raw_prefix = run_git_stdout(repo_root, &["rev-parse", "--show-prefix"])?;
    let prefix = normalize_git_prefix(&raw_prefix)?;
    let pathspecs = git_pathspecs(&prefix);
    let mut status_args = vec![
        "-c",
        "core.fileMode=true",
        "status",
        "--porcelain=v1",
        "-z",
        "-uall",
        "--",
    ];
    status_args.extend(pathspecs.iter().map(String::as_str));
    let status_raw = run_git_stdout(repo_root, &status_args)?;
    let (dirty_paths, untracked_paths) = parse_porcelain_z(&status_raw, &prefix)?;
    let ignore_rules_digest = compute_ignore_rules_digest(repo_root);
    Some(GitSnapshot {
        head,
        is_shallow,
        prefix,
        dirty_paths,
        untracked_paths,
        ignore_rules_digest,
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
    if saved.ignore_rules_digest != snap.ignore_rules_digest {
        return Ok(None);
    }
    let mut paths: BTreeSet<String> = BTreeSet::new();
    paths.extend(snap.dirty_paths.iter().cloned());
    paths.extend(snap.untracked_paths.iter().cloned());
    paths.extend(saved.dirty_paths.iter().cloned());
    paths.extend(saved.untracked_paths.iter().cloned());
    if saved_head != snap.head {
        let pathspecs = git_pathspecs(&snap.prefix);
        let mut diff_args = vec![
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            saved_head,
            &snap.head,
            "--",
        ];
        diff_args.extend(pathspecs.iter().map(String::as_str));
        let Some(diff_raw) = run_git_stdout(repo_root, &diff_args) else {
            return Ok(None);
        };
        for item in diff_raw.split('\0') {
            if item.is_empty() {
                continue;
            }
            match map_git_path(item, &snap.prefix) {
                MappedGitPath::InRepo(rel) => {
                    paths.insert(rel);
                }
                MappedGitPath::Outside => {}
                MappedGitPath::Invalid => return Ok(None),
            }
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
) -> Result<(Vec<String>, Vec<String>)> {
    let mut changed = Vec::new();
    let mut checked_files = Vec::new();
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
        checked_files.push(path.clone());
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
    Ok((changed, checked_files))
}

fn rehash_all_observations(
    repo_root: &Path,
    store: &mut GraphStore,
    stats: &mut Stats,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut changed = Vec::new();
    let mut observed_files = Vec::new();
    let file_keys = store.list_keys_by_kind("source_file", stats)?;
    for key in file_keys {
        let Some(Key::SourceFile { path }) = Key::decode(&key) else {
            continue;
        };
        let Some(existing) = store.get_node(&key, stats)? else {
            continue;
        };
        observed_files.push(path.clone());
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
    Ok((changed, observed_files))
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

fn filter_git_ignored(repo_root: &Path, paths: &[String]) -> BTreeSet<String> {
    if paths.is_empty() {
        return BTreeSet::new();
    }
    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return BTreeSet::new();
    };
    let Some(mut stdin) = child.stdin.take() else {
        return BTreeSet::new();
    };
    let output = thread::scope(|scope| {
        scope.spawn(move || {
            for path in paths {
                if stdin.write_all(path.as_bytes()).is_err() || stdin.write_all(b"\0").is_err() {
                    break;
                }
            }
        });
        child.wait_with_output().ok()
    });
    let Some(output) = output else {
        return BTreeSet::new();
    };
    if !output.status.success() {
        return BTreeSet::new();
    }
    let Ok(stdout) = String::from_utf8(output.stdout) else {
        return BTreeSet::new();
    };
    stdout
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| normalize_rel_path(entry).ok())
        .collect()
}

fn has_symlink_component(repo_root: &Path, rel_path: &str) -> bool {
    let mut cursor = repo_root.to_path_buf();
    for part in rel_path.split('/').filter(|part| !part.is_empty()) {
        cursor.push(part);
        let Ok(meta) = fs::symlink_metadata(&cursor) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            return true;
        }
    }
    false
}

fn normalize_git_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let norm = normalize_rel_path(trimmed.trim_end_matches('/')).ok()?;
    Some(format!("{norm}/"))
}

fn git_pathspecs(prefix: &str) -> Vec<String> {
    let mut specs = vec![".".to_string(), ":!weld-out".to_string()];
    if prefix.is_empty() {
        return specs;
    }
    specs.push(":(top).gitignore".to_string());
    let parts: Vec<&str> = prefix.trim_end_matches('/').split('/').collect();
    let mut ancestor = String::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        if !ancestor.is_empty() {
            ancestor.push('/');
        }
        ancestor.push_str(part);
        specs.push(format!(":(top){ancestor}/.gitignore"));
    }
    specs
}

fn map_git_path(raw: &str, prefix: &str) -> MappedGitPath {
    let Ok(norm) = normalize_rel_path(raw) else {
        return MappedGitPath::Invalid;
    };
    if prefix.is_empty() {
        return MappedGitPath::InRepo(norm);
    }
    if let Some(rel) = norm.strip_prefix(prefix) {
        if rel.is_empty() {
            return MappedGitPath::Outside;
        }
        return MappedGitPath::InRepo(rel.to_string());
    }
    if is_ancestor_gitignore(&norm, prefix) {
        return MappedGitPath::InRepo(".gitignore".to_string());
    }
    MappedGitPath::Outside
}

fn is_ancestor_gitignore(norm: &str, prefix: &str) -> bool {
    if norm == ".gitignore" {
        return true;
    }
    let Some(dir) = norm.strip_suffix("/.gitignore") else {
        return false;
    };
    prefix.starts_with(&format!("{dir}/")) && prefix.len() > dir.len() + 1
}

fn recheck_dirs_for_paths(
    repo_root: &Path,
    store: &mut GraphStore,
    paths: &[String],
    stats: &mut Stats,
) -> Result<Vec<String>> {
    let mut dirs_to_check = BTreeSet::new();
    let mut check_repo_packages = false;
    for path in paths {
        if path == "BUILD" || path.ends_with("/BUILD") {
            check_repo_packages = true;
        }
        insert_ancestor_dirs(path, &mut dirs_to_check);
    }
    let mut changed = Vec::new();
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

fn compute_ignore_rules_digest(repo_root: &Path) -> Option<String> {
    let mut paths = Vec::new();
    if let Some(raw_exclude) =
        run_git_stdout(repo_root, &["rev-parse", "--git-path", "info/exclude"])
    {
        let trimmed = raw_exclude.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            paths.push(if path.is_absolute() {
                path
            } else {
                repo_root.join(path)
            });
        }
    }
    if let Some(raw_global) = run_git_stdout(
        repo_root,
        &["config", "--path", "--get", "core.excludesFile"],
    ) {
        let trimmed = raw_global.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            paths.push(if path.is_absolute() {
                path
            } else {
                repo_root.join(path)
            });
        }
    } else if let Some(default_global) = default_global_excludes_path() {
        paths.push(default_global);
    }
    let mut payload = Vec::new();
    for path in paths {
        payload.extend_from_slice(path.to_string_lossy().as_bytes());
        payload.push(0);
        match fs::read(&path) {
            Ok(bytes) => {
                payload.push(1);
                payload.extend_from_slice(&bytes);
            }
            Err(_) => payload.push(0),
        }
        payload.push(0);
    }
    Some(sha256_hex(&payload))
}

fn default_global_excludes_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("git/ignore"));
    }
    let home = env::var("HOME").ok()?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config/git/ignore"))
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
            ignore_rules_digest: snap.ignore_rules_digest.clone(),
        },
        None => Baseline {
            repo_root: repo_root.to_string(),
            git_head: None,
            is_shallow: false,
            dirty_paths: BTreeSet::new(),
            untracked_paths: BTreeSet::new(),
            ignored_inputs,
            ignore_rules_digest: None,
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

fn parse_porcelain_z(raw: &str, prefix: &str) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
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
        match map_git_path(path, prefix) {
            MappedGitPath::InRepo(rel) => {
                target.insert(rel);
            }
            MappedGitPath::Outside => {}
            MappedGitPath::Invalid => return None,
        }
        if code.starts_with('R') || code.starts_with('C') {
            let orig = iter.next()?;
            match map_git_path(orig, prefix) {
                MappedGitPath::InRepo(rel) => {
                    dirty.insert(rel);
                }
                MappedGitPath::Outside => {}
                MappedGitPath::Invalid => return None,
            }
        }
    }
    Some((dirty, untracked))
}

#[cfg(test)]
#[path = "../tests/unit_changes.rs"]
mod tests;
