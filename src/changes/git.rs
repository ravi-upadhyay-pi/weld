use std::collections::BTreeSet;
use std::fs;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::thread;

use serde::Deserialize;
use serde::Serialize;

use crate::fs_util::FileStamp;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::non_empty_env_os;
use crate::fs_util::sha256_bytes;
use crate::model::Baseline;
use crate::model::label::BUILTIN_IGNORED_DIRS;
use crate::model::label::normalize_rel_path;

pub(crate) const VCS_KIND_GIT: &str = "git";
const GIT_ARG_BYTE_BUDGET: usize = 16 * 1024;

/// Git-specific baseline metadata persisted inside `Baseline::vcs_state`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitBaseline {
    pub(crate) git_head: Option<String>,
    pub(crate) git_prefix: String,
    pub(crate) dirty_paths: BTreeSet<String>,
    pub(crate) untracked_paths: BTreeSet<String>,
    pub(crate) ignored_inputs: BTreeSet<String>,
    pub(crate) ignore_rules_digest: Option<String>,
}

/// Decodes `GitBaseline` from a generic `Baseline`, returning `None` for non-Git or corrupt payloads.
pub(crate) fn decode_git_baseline(baseline: &Baseline) -> Option<GitBaseline> {
    if baseline.vcs_kind != VCS_KIND_GIT {
        return None;
    }
    postcard::from_bytes(&baseline.vcs_state).ok()
}

/// Wraps `GitBaseline` into a generic VCS-agnostic `Baseline`.
pub(crate) fn encode_git_baseline(
    repo_root: &Path,
    checkout_rev: Option<&str>,
    git_state: &GitBaseline,
) -> Baseline {
    Baseline {
        repo_root: repo_root.to_path_buf(),
        checkout_rev: checkout_rev.map(str::to_string),
        vcs_kind: VCS_KIND_GIT.to_string(),
        vcs_state: postcard::to_allocvec(git_state)
            .expect("git baseline serialization is infallible"),
    }
}

/// Returns the subset of `paths` ignored by Git according to `.gitignore`, info/exclude, and index state.
pub fn filter_git_ignored(repo_root: &Path, paths: &[String]) -> BTreeSet<String> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    filter_git_ignored_refs(repo_root, &refs)
}

/// Returns the subset of borrowed `paths` ignored by Git according to `.gitignore`, info/exclude, and index state.
pub(super) fn filter_git_ignored_refs(repo_root: &Path, paths: &[&str]) -> BTreeSet<String> {
    filter_git_ignored_impl(repo_root, paths, false, true)
}

/// Returns the subset of `paths` matching `.gitignore`/exclude rules even if already tracked in the index.
pub fn filter_git_ignored_rules(repo_root: &Path, paths: &[String]) -> BTreeSet<String> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    filter_git_ignored_impl(repo_root, &refs, true, true)
}

pub(super) struct ParsedPorcelain {
    dirty: BTreeSet<String>,
    untracked: BTreeSet<String>,
    gitlink_candidates: BTreeSet<String>,
}

pub(super) struct GitSnapshot {
    pub(super) head: String,
    pub(super) prefix: String,
    pub(super) dirty_paths: BTreeSet<String>,
    pub(super) untracked_paths: BTreeSet<String>,
    pub(super) ignore_rules_digest: String,
}

pub(super) fn inspect_git(repo_root: &Path) -> Option<GitSnapshot> {
    if !has_git_context(repo_root) {
        return None;
    }
    // Batch rev-parse flags into one subprocess (Git prints flags before rev arguments).
    let rev_raw = run_git_stdout(
        repo_root,
        &[
            "rev-parse",
            "--show-prefix",
            "--git-path",
            "info/exclude",
            "--verify",
            "HEAD",
        ],
    )?;
    let lines: Vec<&str> = rev_raw.lines().collect();
    let [prefix_raw, exclude_path, head_raw] = lines.as_slice() else {
        return None;
    };
    let prefix = normalize_git_prefix(prefix_raw)?;
    let pathspecs = git_pathspecs(&prefix);
    #[cfg(unix)]
    let file_mode_arg = "core.fileMode=true";
    #[cfg(not(unix))]
    let file_mode_arg = "core.fileMode=false";
    let status_args: Vec<&str> = [
        "-c",
        file_mode_arg,
        "-c",
        "diff.ignoreSubmodules=none",
        "status",
        "--porcelain=v1",
        "-z",
        "-uall",
        "--ignore-submodules=none",
        "--",
    ]
    .into_iter()
    .chain(pathspecs.iter().map(String::as_str))
    .collect();
    let status_raw = run_git_stdout(repo_root, &status_args)?;
    let mut status = parse_porcelain_status(&status_raw, &prefix)?;
    promote_dir_and_gitlink_paths(
        repo_root,
        &mut status.dirty,
        &mut status.untracked,
        &status.gitlink_candidates,
    );
    Some(GitSnapshot {
        head: head_raw.trim().to_string(),
        prefix,
        dirty_paths: status.dirty,
        untracked_paths: status.untracked,
        ignore_rules_digest: compute_ignore_rules_digest(repo_root, exclude_path),
    })
}

/// Computes changed candidate paths via Git even across relocated or shallow checkouts,
/// falling back to `None` only when `saved_head` is unreachable or ignore/gitlink state shifts.
pub(super) fn compute_git_candidates(
    repo_root: &Path,
    saved: &GitBaseline,
    snap: &GitSnapshot,
) -> Option<BTreeSet<String>> {
    let saved_head = saved.git_head.as_deref()?;
    if saved.ignore_rules_digest.as_deref() != Some(snap.ignore_rules_digest.as_str())
        || saved.git_prefix != snap.prefix
    {
        return None;
    }
    let mut paths: BTreeSet<String> = snap
        .dirty_paths
        .iter()
        .chain(&snap.untracked_paths)
        .chain(&saved.dirty_paths)
        .chain(&saved.untracked_paths)
        .cloned()
        .collect();
    if saved_head != snap.head {
        if !commit_exists(repo_root, saved_head) {
            return None;
        }
        let pathspecs = git_pathspecs(&snap.prefix);
        let diff_args: Vec<&str> = [
            "-c",
            "diff.relative=false",
            "-c",
            "diff.ignoreSubmodules=none",
            "diff",
            "--raw",
            "--no-renames",
            "--no-relative",
            "-z",
            saved_head,
            &snap.head,
            "--",
        ]
        .into_iter()
        .chain(pathspecs.iter().map(String::as_str))
        .collect();
        let diff_raw = run_git_stdout(repo_root, &diff_args)?;
        if !collect_diff_raw_paths(&diff_raw, &snap.prefix, &mut paths) {
            return None;
        }
    }
    let needs_rehash = paths.iter().any(|path| {
        path.ends_with('/')
            || path == ".gitignore"
            || path.ends_with("/.gitignore")
            || fs::symlink_metadata(repo_root.join(path)).is_ok_and(|meta| meta.is_dir())
    });
    (!needs_rehash).then_some(paths)
}

/// Resolves and stamps `.git/info/exclude` and global `core.excludesFile` for watcher invalidation.
pub(super) fn ignore_config_stamps(repo_root: &Path) -> Vec<(PathBuf, Option<FileStamp>)> {
    if !has_git_context(repo_root) {
        return Vec::new();
    }
    let exclude_path = run_git_stdout(repo_root, &["rev-parse", "--git-path", "info/exclude"])
        .and_then(|raw| resolve_repo_path(repo_root, &raw));
    let global_path = resolve_global_excludes_path(repo_root);
    [exclude_path, global_path]
        .into_iter()
        .flatten()
        .map(|path| {
            let stamp = FileStamp::from_path(&path);
            (path, stamp)
        })
        .collect()
}

pub(super) fn build_baseline(
    repo_root: &Path,
    git: Option<&GitSnapshot>,
    ignored_inputs: BTreeSet<String>,
    checkout_rev: Option<&str>,
) -> Baseline {
    let git_state = match git {
        Some(snap) => GitBaseline {
            git_head: Some(snap.head.clone()),
            git_prefix: snap.prefix.clone(),
            dirty_paths: snap.dirty_paths.clone(),
            untracked_paths: snap.untracked_paths.clone(),
            ignored_inputs,
            ignore_rules_digest: Some(snap.ignore_rules_digest.clone()),
        },
        None => GitBaseline {
            ignored_inputs,
            ..GitBaseline::default()
        },
    };
    encode_git_baseline(repo_root, checkout_rev, &git_state)
}

#[cfg(test)]
pub(super) fn parse_porcelain_z(
    raw: &str,
    prefix: &str,
) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    parse_porcelain_status(raw, prefix).map(|status| (status.dirty, status.untracked))
}

fn parse_porcelain_status(raw: &str, prefix: &str) -> Option<ParsedPorcelain> {
    let mut dirty = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    let mut gitlink_candidates = BTreeSet::new();
    let mut iter = raw.split('\0');
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        if entry.len() < 4
            || entry.as_bytes().get(2) != Some(&b' ')
            || !entry.as_bytes()[..2].is_ascii()
        {
            return None;
        }
        let code = &entry[..2];
        match map_git_path(&entry[3..], prefix, false) {
            MappedGitPath::InRepo(rel) if code == "??" => {
                untracked.insert(rel);
            }
            MappedGitPath::InRepo(rel) => {
                if code.contains('T') || code.contains('D') {
                    gitlink_candidates.insert(rel.clone());
                }
                dirty.insert(rel);
            }
            MappedGitPath::Outside => {}
            MappedGitPath::Invalid => return None,
        }
        if code.starts_with('R') || code.starts_with('C') {
            insert_mapped_path(iter.next()?, prefix, false, &mut dirty)?;
        }
    }
    Some(ParsedPorcelain {
        dirty,
        untracked,
        gitlink_candidates,
    })
}

enum MappedGitPath {
    InRepo(String),
    Outside,
    Invalid,
}

fn filter_git_ignored_impl(
    repo_root: &Path,
    paths: &[&str],
    no_index: bool,
    allow_symlink_retry: bool,
) -> BTreeSet<String> {
    if paths.is_empty() || !has_git_context(repo_root) {
        return BTreeSet::new();
    }
    let args: &[&str] = if no_index {
        &["check-ignore", "--no-index", "-z", "--stdin"]
    } else {
        &["check-ignore", "-z", "--stdin"]
    };
    let Ok(mut child) = git_cmd(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return BTreeSet::new();
    };
    let Some(stdin) = child.stdin.take() else {
        return BTreeSet::new();
    };
    let output = thread::scope(|scope| {
        scope.spawn(move || {
            let mut writer = BufWriter::new(stdin);
            for path in paths {
                if writer.write_all(path.as_bytes()).is_err() || writer.write_all(b"\0").is_err() {
                    break;
                }
            }
            let _ = writer.flush();
        });
        child.wait_with_output().ok()
    });
    let Some(output) = output else {
        return BTreeSet::new();
    };
    match output.status.code() {
        Some(0) => String::from_utf8(output.stdout)
            .map(|stdout| {
                stdout
                    .split('\0')
                    .filter(|entry| !entry.is_empty())
                    .filter_map(|entry| normalize_rel_path(entry).ok())
                    .collect()
            })
            .unwrap_or_default(),
        Some(1) => BTreeSet::new(),
        _ if allow_symlink_retry => {
            let filtered: Vec<&str> = paths
                .iter()
                .copied()
                .filter(|path| !has_symlink_ancestor(repo_root, path))
                .collect();
            if filtered.len() < paths.len() {
                filter_git_ignored_impl(repo_root, &filtered, no_index, false)
            } else {
                BTreeSet::new()
            }
        }
        _ => BTreeSet::new(),
    }
}

fn has_symlink_ancestor(repo_root: &Path, path: &str) -> bool {
    let Some((parent, _)) = path.trim_end_matches('/').rsplit_once('/') else {
        return false;
    };
    let mut cursor = repo_root.to_path_buf();
    for part in parent.split('/') {
        cursor.push(part);
        if fs::symlink_metadata(&cursor).is_ok_and(|meta| is_symlink_or_reparse(&meta)) {
            return true;
        }
    }
    false
}

fn commit_exists(repo_root: &Path, rev: &str) -> bool {
    let rev_spec = format!("{rev}^{{commit}}");
    run_git_ok(repo_root, &["cat-file", "-e", &rev_spec])
}

fn collect_diff_raw_paths(raw: &str, prefix: &str, out: &mut BTreeSet<String>) -> bool {
    let mut iter = raw.split('\0');
    while let Some(meta) = iter.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(path) = iter.next() else {
            return false;
        };
        let is_gitlink = meta.starts_with(":160000 ") || meta.contains(" 160000 ");
        if insert_mapped_path(path, prefix, is_gitlink, out).is_none() {
            return false;
        }
    }
    true
}

fn promote_dir_and_gitlink_paths(
    repo_root: &Path,
    dirty: &mut BTreeSet<String>,
    untracked: &mut BTreeSet<String>,
    gitlink_candidates: &BTreeSet<String>,
) {
    let mut query_paths = Vec::new();
    let mut dirs = BTreeSet::new();
    for (is_dirty, path) in dirty
        .iter()
        .map(|p| (true, p))
        .chain(untracked.iter().map(|p| (false, p)))
    {
        if path.ends_with('/') {
            continue;
        }
        match fs::symlink_metadata(repo_root.join(path)) {
            Ok(meta) if meta.is_dir() => {
                dirs.insert(path.clone());
            }
            Ok(_) if is_dirty && gitlink_candidates.contains(path) => {
                query_paths.push(path.as_str());
            }
            Ok(_) => {}
            Err(_) if is_dirty => query_paths.push(path.as_str()),
            Err(_) => {}
        }
    }
    let gitlinks = if query_paths.is_empty() {
        BTreeSet::new()
    } else {
        find_gitlink_paths(repo_root, &query_paths)
    };
    if dirs.is_empty() && gitlinks.is_empty() {
        return;
    }
    for set in [dirty, untracked] {
        *set = set
            .iter()
            .map(|path| {
                if !path.ends_with('/') && (dirs.contains(path) || gitlinks.contains(path)) {
                    format!("{path}/")
                } else {
                    path.clone()
                }
            })
            .collect();
    }
}

fn find_gitlink_paths(repo_root: &Path, candidates: &[&str]) -> BTreeSet<String> {
    let mut gitlinks = BTreeSet::new();
    let mut start = 0;
    while start < candidates.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < candidates.len() {
            let cost = candidates[end].len() + 1;
            if end > start && bytes + cost > GIT_ARG_BYTE_BUDGET {
                break;
            }
            bytes += cost;
            end += 1;
        }
        let chunk = &candidates[start..end];
        start = end;
        for base_args in [
            &["--literal-pathspecs", "ls-tree", "-r", "-z", "HEAD", "--"][..],
            &["--literal-pathspecs", "ls-files", "--stage", "-z", "--"][..],
        ] {
            let args: Vec<&str> = base_args
                .iter()
                .copied()
                .chain(chunk.iter().copied())
                .collect();
            let Some(raw) = run_git_stdout(repo_root, &args) else {
                continue;
            };
            for entry in raw.split('\0').filter(|item| item.starts_with("160000 ")) {
                if let Some((_, path)) = entry.split_once('\t')
                    && let Ok(norm) = normalize_rel_path(path)
                {
                    gitlinks.insert(norm);
                }
            }
        }
    }
    gitlinks
}

fn has_git_context(repo_root: &Path) -> bool {
    if non_empty_env_os("GIT_DIR").is_some() {
        return true;
    }
    let mut cursor = Some(repo_root);
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            if dir == repo_root {
                return true;
            }
            return !is_repo_root_ignored_by_ancestor(dir, repo_root);
        }
        cursor = dir.parent();
    }
    false
}

fn is_repo_root_ignored_by_ancestor(git_dir: &Path, repo_root: &Path) -> bool {
    let Ok(rel) = repo_root.strip_prefix(git_dir) else {
        return false;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        return false;
    }
    run_git_ok(git_dir, &["check-ignore", "-q", "--", &rel_str])
}

fn insert_mapped_path(
    raw: &str,
    prefix: &str,
    force_dir: bool,
    out: &mut BTreeSet<String>,
) -> Option<()> {
    match map_git_path(raw, prefix, force_dir) {
        MappedGitPath::InRepo(rel) => {
            out.insert(rel);
            Some(())
        }
        MappedGitPath::Outside => Some(()),
        MappedGitPath::Invalid => None,
    }
}

fn resolve_global_excludes_path(repo_root: &Path) -> Option<PathBuf> {
    run_git_stdout(
        repo_root,
        &["config", "--path", "--get", "core.excludesFile"],
    )
    .map(|raw| resolve_repo_path(repo_root, &raw))
    .unwrap_or_else(default_global_excludes_path)
}

fn compute_ignore_rules_digest(repo_root: &Path, exclude_path: &str) -> String {
    let mut payload = Vec::new();
    let slots = [
        (
            b"info/exclude".as_slice(),
            resolve_repo_path(repo_root, exclude_path),
        ),
        (
            b"global_excludes".as_slice(),
            resolve_global_excludes_path(repo_root),
        ),
    ];
    for (slot, path) in slots {
        payload.extend_from_slice(slot);
        payload.push(0);
        match path.and_then(|file_path| fs::read(file_path).ok()) {
            Some(bytes) => {
                payload.push(1);
                payload.extend_from_slice(&bytes);
            }
            None => payload.push(0),
        }
        payload.push(0);
    }
    sha256_bytes(&payload)
}

fn resolve_repo_path(repo_root: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    Some(if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    })
}

fn default_global_excludes_path() -> Option<PathBuf> {
    if let Some(xdg) = non_empty_env_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("git/ignore"));
    }
    non_empty_env_os("HOME")
        .or_else(|| non_empty_env_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".config/git/ignore"))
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
    let mut specs = vec![".".to_string()];
    for dir in BUILTIN_IGNORED_DIRS {
        if *dir != ".git" {
            specs.push(format!(":!{dir}"));
        }
    }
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

fn map_git_path(raw: &str, prefix: &str, force_dir: bool) -> MappedGitPath {
    let is_dir = force_dir || raw.ends_with('/');
    let Ok(norm) = normalize_rel_path(raw) else {
        return MappedGitPath::Invalid;
    };
    let rel = if prefix.is_empty() {
        norm
    } else if let Some(stripped) = norm.strip_prefix(prefix) {
        if stripped.is_empty() {
            return MappedGitPath::Outside;
        }
        stripped.to_string()
    } else if is_ancestor_gitignore(&norm, prefix) {
        return MappedGitPath::InRepo(".gitignore".to_string());
    } else {
        return MappedGitPath::Outside;
    };
    MappedGitPath::InRepo(if is_dir { format!("{rel}/") } else { rel })
}

fn is_ancestor_gitignore(norm: &str, prefix: &str) -> bool {
    if norm == ".gitignore" {
        return true;
    }
    norm.strip_suffix("/.gitignore")
        .is_some_and(|dir| prefix.starts_with(&format!("{dir}/")) && prefix.len() > dir.len() + 1)
}

fn git_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_root)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn run_git_ok(repo_root: &Path, args: &[&str]) -> bool {
    git_cmd(repo_root)
        .args(args)
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run_git_stdout(repo_root: &Path, args: &[&str]) -> Option<String> {
    let output = git_cmd(repo_root).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}
