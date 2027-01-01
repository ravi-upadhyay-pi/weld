use std::fs;
use std::fs::Metadata;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;

use crate::cache::local::LocalCache;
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
use crate::model::label::join_repo_rel;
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
    let mut cursor = repo_root.to_path_buf();
    let mut last_meta = None;
    for part in norm.split('/') {
        cursor.push(part);
        let meta = match fs::symlink_metadata(&cursor) {
            Ok(meta) => meta,
            Err(err) if is_missing_error(&err) => {
                if let Some(local) = cache {
                    local.remove_source_stamp(&leaf);
                }
                return Ok(FileObservation::Missing);
            }
            Err(err) => return Err(err).with_context(|| format!("stat {}", cursor.display())),
        };
        if is_symlink_or_reparse(&meta) {
            if let Some(local) = cache {
                local.remove_source_stamp(&leaf);
            }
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
    if !meta.is_file() {
        if let Some(local) = cache {
            local.remove_source_stamp(&leaf);
        }
        return Ok(if meta.is_dir() {
            FileObservation::Directory
        } else {
            FileObservation::Missing
        });
    }
    observe_regular_file(&leaf, &meta, cache, stats)
}

/// Observes a single host file path by following symlinks so `/bin/cp` hashes its real target.
pub fn observe_host_file(path: &str, stats: &mut Stats) -> Result<FileObservation> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if is_missing_error(&err) => return Ok(FileObservation::Missing),
        Err(err) => return Err(err).with_context(|| format!("stat {path}")),
    };
    if meta.is_dir() {
        return Ok(FileObservation::Directory);
    }
    if !meta.is_file() {
        return Ok(FileObservation::Missing);
    }
    observe_regular_file(Path::new(path), &meta, None, stats)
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
        let observations = observe_dirs_batch(repo_root, &level)?;
        let mut next_level = Vec::new();
        for (pkg, obs) in level.into_iter().zip(observations) {
            if !obs.exists {
                continue;
            }
            if !pkg.is_empty() && repo_root.join(&pkg).join(MANIFEST_FILE).exists() {
                continue;
            }
            if obs.has_build_file {
                packages.push(pkg.clone());
            }
            for entry in obs.entries {
                if entry.is_dir {
                    next_level.push(join_repo_rel(&pkg, &entry.name)?);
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
    let mut observations = Vec::with_capacity(raw_dirs.len());
    for raw in raw_dirs {
        let Some(raw_entries) = raw else {
            observations.push(missing_dir());
            continue;
        };
        let mut entries = Vec::new();
        let mut has_build_file = false;
        for entry in raw_entries {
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
        observations.push(DirObservation {
            exists: true,
            has_build_file,
            entries,
        });
    }
    Ok(observations)
}

struct RawEntry {
    name: String,
    rel: String,
    is_dir: bool,
    is_file: bool,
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
        local.record_source_stamp(path, meta, &sha256, executable);
    }
    Ok(FileObservation::File { sha256, executable })
}

fn read_raw_dir(repo_root: &Path, package: &str) -> Result<Option<Vec<RawEntry>>> {
    let norm_package = normalize_package(package)?;
    let Some(full) = check_dir_no_symlinks(repo_root, &norm_package)? else {
        return Ok(None);
    };
    let entries = match fs::read_dir(&full) {
        Ok(entries) => entries,
        Err(err) if is_missing_error(&err) => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read_dir {}", full.display())),
    };
    let mut raw_entries = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = join_repo_rel(&norm_package, &name)?;
        if is_ignored_repo_path(&rel) {
            continue;
        }
        let file_type = entry.file_type()?;
        raw_entries.push(RawEntry {
            rel,
            name,
            is_dir: file_type.is_dir(),
            is_file: file_type.is_file(),
        });
    }
    Ok(Some(raw_entries))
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
    let mut cursor = repo_root.to_path_buf();
    let mut last_meta = None;
    for part in norm_package.split('/') {
        cursor.push(part);
        let meta = match fs::symlink_metadata(&cursor) {
            Ok(meta) => meta,
            Err(err) if is_missing_error(&err) => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("stat {}", cursor.display())),
        };
        if is_symlink_or_reparse(&meta) {
            return Ok(None);
        }
        last_meta = Some(meta);
    }
    Ok(last_meta
        .is_some_and(|meta| meta.is_dir())
        .then_some(cursor))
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
