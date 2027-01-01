use std::collections::BTreeSet;
use std::fs;
use std::fs::DirEntry;
use std::fs::Metadata;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::cache::local::LocalCache;
use crate::cache::observe_host_file_with_cache;
use crate::changes::git::filter_git_ignored_rules;
use crate::fs_util::is_executable;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::sha256_file;
use crate::model::DirEntryInfo;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::MANIFEST_FILE;
use crate::model::Stats;
use crate::model::label::is_ignored_repo_entry;
use crate::model::label::normalize_package;
use crate::model::label::normalize_rel_path;

/// Observes a single repo-relative file path without mutating the graph.
/// Reports `FileObservation::Symlink` for leaf or intermediate symlink components.
pub fn observe_file(
    repo_root: &Path,
    rel_path: &str,
    stats: &mut Stats,
) -> Result<FileObservation> {
    observe_file_with_cache(repo_root, rel_path, None, stats)
}

/// Observes a single repo-relative file path, reusing `cache`'s persisted stat stamps when unchanged.
/// Still walks every path component with `symlink_metadata` so symlinks are reported accurately.
pub(crate) fn observe_file_with_cache(
    repo_root: &Path,
    rel_path: &str,
    cache: Option<&LocalCache>,
    stats: &mut Stats,
) -> Result<FileObservation> {
    let norm = normalize_rel_path(rel_path)?;
    let leaf = repo_root.join(&norm);
    let obs = match walk_no_symlinks(repo_root, &norm)? {
        WalkState::Present { meta, .. } if meta.is_file() => {
            return observe_regular_file(&leaf, &meta, cache, stats);
        }
        WalkState::Present { meta, .. } if meta.is_dir() => FileObservation::Directory,
        WalkState::Symlink(path) => FileObservation::Symlink {
            target: fs::read_link(&path)?.to_string_lossy().to_string(),
        },
        WalkState::Missing | WalkState::Present { .. } => FileObservation::Missing,
    };
    if let Some(local) = cache {
        local.remove_source_stamp(&leaf);
    }
    Ok(obs)
}

/// Observes a single host file path by following symlinks so `/bin/cp` hashes its real target.
pub fn observe_host_file(path: &str, stats: &mut Stats) -> Result<FileObservation> {
    observe_host_file_with_cache(path, None, stats)
}

/// Returns true if `rel_path` falls under any built-in ignored directory (`.git`, `weld-out`, `buck-out`).
pub fn is_ignored_repo_path(rel_path: &str) -> bool {
    rel_path.split('/').any(is_ignored_repo_entry)
}

/// Observes immediate entries of a package directory (excluding built-in ignored and gitignored entries).
pub fn observe_dir(repo_root: &Path, package: &str) -> Result<DirObservation> {
    let mut results = observe_dirs_batch(repo_root, &[package.to_string()])?;
    Ok(results.pop().unwrap_or_else(missing_dir))
}

/// Discovers all packages containing a non-ignored `BUILD` file inside `repo_root`.
pub fn discover_repo_packages(repo_root: &Path) -> Result<Vec<String>> {
    let mut packages = Vec::new();
    let mut level = vec![String::new()];
    while !level.is_empty() {
        // Batch gitignore checks per tree depth rather than spawning Git once per directory.
        let observations = observe_dirs_batch_internal(repo_root, &level)?;
        let mut next_level = Vec::new();
        for (pkg, (obs, has_manifest_file)) in level.into_iter().zip(observations) {
            if !obs.exists || (!pkg.is_empty() && has_manifest_file) {
                continue;
            }
            if obs.has_build_file {
                packages.push(pkg.clone());
            }
            for entry in obs.entries {
                if entry.is_dir {
                    next_level.push(format_child_rel(&pkg, &entry.name));
                }
            }
        }
        level = next_level;
    }
    packages.sort();
    Ok(packages)
}

/// Observes multiple package directories using one batched `git check-ignore` invocation.
pub fn observe_dirs_batch(repo_root: &Path, packages: &[String]) -> Result<Vec<DirObservation>> {
    Ok(observe_dirs_batch_internal(repo_root, packages)?
        .into_iter()
        .map(|(obs, _)| obs)
        .collect())
}

struct RawEntry {
    name: String,
    rel: String,
    is_dir: bool,
    is_file: bool,
}

enum WalkState {
    Missing,
    Symlink(PathBuf),
    Present { path: PathBuf, meta: Metadata },
}

fn observe_dirs_batch_internal(
    repo_root: &Path,
    packages: &[String],
) -> Result<Vec<(DirObservation, bool)>> {
    let mut raw_dirs = Vec::with_capacity(packages.len());
    let mut check_paths = Vec::new();
    for package in packages {
        let raw = read_raw_dir(repo_root, package)?;
        if let Some(entries) = &raw {
            for entry in entries {
                check_paths.push(if entry.is_dir {
                    format!("{}/", entry.rel)
                } else {
                    entry.rel.clone()
                });
            }
        }
        raw_dirs.push(raw);
    }
    let ignored = filter_git_ignored_rules(repo_root, &check_paths);
    Ok(raw_dirs
        .into_iter()
        .map(|raw| build_dir_observation(raw, &ignored))
        .collect())
}

fn build_dir_observation(
    raw: Option<Vec<RawEntry>>,
    ignored: &BTreeSet<String>,
) -> (DirObservation, bool) {
    let Some(raw_entries) = raw else {
        return (missing_dir(), false);
    };
    let mut entries = Vec::new();
    let mut has_build_file = false;
    let mut has_manifest_file = false;
    for entry in raw_entries {
        if entry.is_file && entry.name == MANIFEST_FILE {
            has_manifest_file = true;
        }
        if ignored.contains(&entry.rel) {
            continue;
        }
        if entry.is_file && entry.name == "BUILD" {
            has_build_file = true;
        }
        entries.push(DirEntryInfo {
            name: entry.name,
            is_dir: entry.is_dir,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    (
        DirObservation {
            exists: true,
            has_build_file,
            entries,
        },
        has_manifest_file,
    )
}

fn observe_regular_file(
    path: &Path,
    meta: &Metadata,
    cache: Option<&LocalCache>,
    stats: &mut Stats,
) -> Result<FileObservation> {
    if let Some(local) = cache
        && let Some(obs) = local.lookup_source_stamp(path, meta)
    {
        return Ok(obs);
    }
    let (sha256, _size) = sha256_file(path)?;
    stats.files_hashed += 1;
    let executable = is_executable(meta);
    if let Some(local) = cache {
        local.record_source_stamp(path, meta, &sha256);
    }
    Ok(FileObservation::File { sha256, executable })
}

fn read_raw_dir(repo_root: &Path, package: &str) -> Result<Option<Vec<RawEntry>>> {
    let norm_package = normalize_package(package)?;
    let Some(full) = check_dir_no_symlinks(repo_root, &norm_package)? else {
        return Ok(None);
    };
    if is_ignored_repo_path(&norm_package) {
        return Ok(Some(Vec::new()));
    }
    let entries = match fs::read_dir(&full) {
        Ok(entries) => entries,
        Err(err) if is_missing_error(&err) => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read_dir {}", full.display())),
    };
    let mut raw_entries = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_repo_entry(&name) {
            continue;
        }
        let Some((is_dir, is_file)) = entry_kind(&entry)? else {
            continue;
        };
        if name.contains('\\') {
            bail!("invalid relative path '{name}'");
        }
        let rel = format_child_rel(&norm_package, &name);
        raw_entries.push(RawEntry {
            rel,
            name,
            is_dir,
            is_file,
        });
    }
    Ok(Some(raw_entries))
}

fn entry_kind(entry: &DirEntry) -> Result<Option<(bool, bool)>> {
    let file_type = match entry.file_type() {
        Ok(file_type) => file_type,
        Err(err) if is_missing_error(&err) => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("file_type {}", entry.path().display()));
        }
    };
    #[cfg(windows)]
    if file_type.is_dir() || file_type.is_file() {
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(meta) => meta,
            Err(err) if is_missing_error(&err) => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("stat {}", entry.path().display()));
            }
        };
        if is_symlink_or_reparse(&meta) {
            return Ok(Some((false, false)));
        }
    }
    Ok(Some((file_type.is_dir(), file_type.is_file())))
}

fn format_child_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        return name.to_string();
    }
    format!("{parent}/{name}")
}

fn walk_no_symlinks(repo_root: &Path, norm_rel: &str) -> Result<WalkState> {
    let mut cursor = repo_root.to_path_buf();
    let mut last_meta = None;
    for part in norm_rel.split('/') {
        cursor.push(part);
        let meta = match fs::symlink_metadata(&cursor) {
            Ok(meta) => meta,
            Err(err) if is_missing_error(&err) => return Ok(WalkState::Missing),
            Err(err) => return Err(err).with_context(|| format!("stat {}", cursor.display())),
        };
        if is_symlink_or_reparse(&meta) {
            return Ok(WalkState::Symlink(cursor));
        }
        last_meta = Some(meta);
    }
    Ok(match last_meta {
        Some(meta) => WalkState::Present { path: cursor, meta },
        None => WalkState::Missing,
    })
}

fn check_dir_no_symlinks(repo_root: &Path, norm_package: &str) -> Result<Option<PathBuf>> {
    if norm_package.is_empty() {
        return match fs::metadata(repo_root) {
            Ok(meta) if meta.is_dir() => Ok(Some(repo_root.to_path_buf())),
            Ok(_) => Ok(None),
            Err(err) if is_missing_error(&err) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("stat {}", repo_root.display())),
        };
    }
    Ok(match walk_no_symlinks(repo_root, norm_package)? {
        WalkState::Present { path, meta } if meta.is_dir() => Some(path),
        _ => None,
    })
}

fn is_missing_error(err: &IoError) -> bool {
    matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn missing_dir() -> DirObservation {
    DirObservation {
        exists: false,
        has_build_file: false,
        entries: Vec::new(),
    }
}
