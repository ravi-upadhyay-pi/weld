use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::changes::git::filter_git_ignored;
use crate::exec::builtin_ops::glob_matches;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::is_executable;
use crate::fs_util::sha256_file;
use crate::model::DirEntryInfo;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::Stats;
use crate::model::label::is_ignored_repo_entry;
use crate::model::label::join_repo_rel;
use crate::model::label::normalize_rel_path;
use crate::repo::manifest::REPO_MANIFEST_FILE;

struct RawEntry {
    name: String,
    rel: String,
    is_dir: bool,
    is_file: bool,
}

/// Observes a single repo-relative file path without mutating the graph.
/// Reports `FileObservation::Symlink` for leaf or intermediate symlink components.
pub fn observe_file(
    repo_root: &Path,
    rel_path: &str,
    stats: &mut Stats,
) -> Result<FileObservation> {
    let norm = normalize_rel_path(rel_path)?;
    let mut cursor = repo_root.to_path_buf();
    let mut last_meta = None;
    for part in norm.split('/') {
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
    if !meta.is_file() {
        return Ok(FileObservation::Missing);
    }
    let (sha256, _size) = sha256_file(&cursor)?;
    stats.files_hashed += 1;
    Ok(FileObservation::File {
        sha256,
        executable: is_executable(&meta),
    })
}

/// Observes a single host file path by following symlinks so `/bin/cp` hashes its real target.
pub fn observe_host_file(path: &str, stats: &mut Stats) -> Result<FileObservation> {
    let Ok(meta) = fs::metadata(path) else {
        return Ok(FileObservation::Missing);
    };
    if meta.is_dir() {
        return Ok(FileObservation::Directory);
    }
    if !meta.is_file() {
        return Ok(FileObservation::Missing);
    }
    let (sha256, _size) = sha256_file(Path::new(path))?;
    stats.files_hashed += 1;
    Ok(FileObservation::File {
        sha256,
        executable: is_executable(&meta),
    })
}

/// Returns true if `rel_path` (with basename `name`) matches built-in or configured `ignore` rules.
pub fn is_ignored_repo_path(rel_path: &str, name: &str, ignore: &[String]) -> bool {
    if is_ignored_repo_entry(name) || rel_path.split('/').any(is_ignored_repo_entry) {
        return true;
    }
    ignore.iter().any(|raw| {
        let pattern = raw.trim_matches('/');
        if pattern.is_empty() {
            return false;
        }
        if !pattern.contains('/') {
            return name == pattern || glob_matches(pattern, name);
        }
        rel_path == pattern
            || rel_path
                .strip_prefix(pattern)
                .is_some_and(|rest| rest.starts_with('/'))
            || glob_matches(pattern, rel_path)
    })
}

/// Observes immediate entries of a package directory (excluding default ignored and gitignored entries).
pub fn observe_dir(repo_root: &Path, package: &str) -> Result<DirObservation> {
    observe_dir_with_ignore(repo_root, package, &[])
}

/// Observes immediate entries of a package directory using configured `ignore` patterns.
pub fn observe_dir_with_ignore(
    repo_root: &Path,
    package: &str,
    ignore: &[String],
) -> Result<DirObservation> {
    let mut results = observe_dirs_batch_with_ignore(repo_root, &[package.to_string()], ignore)?;
    Ok(results.pop().unwrap_or_else(missing_dir))
}

/// Discovers all packages containing a non-ignored `BUILD` file inside `repo_root`.
pub fn discover_repo_packages(repo_root: &Path) -> Result<Vec<String>> {
    discover_repo_packages_with_ignore(repo_root, &[])
}

/// Discovers all non-ignored packages containing a `BUILD` file using configured `ignore` patterns.
pub fn discover_repo_packages_with_ignore(
    repo_root: &Path,
    ignore: &[String],
) -> Result<Vec<String>> {
    let mut packages = Vec::new();
    let mut level = vec![String::new()];
    while !level.is_empty() {
        // Batch gitignore checks per tree depth rather than spawning Git once per directory.
        let observations = observe_dirs_batch_with_ignore(repo_root, &level, ignore)?;
        let mut next_level = Vec::new();
        for (pkg, obs) in level.into_iter().zip(observations) {
            if !obs.exists {
                continue;
            }
            if !pkg.is_empty() && repo_root.join(&pkg).join(REPO_MANIFEST_FILE).exists() {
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
    observe_dirs_batch_with_ignore(repo_root, packages, &[])
}

/// Observes multiple package directories using configured `ignore` patterns and one `git check-ignore`.
pub fn observe_dirs_batch_with_ignore(
    repo_root: &Path,
    packages: &[String],
    ignore: &[String],
) -> Result<Vec<DirObservation>> {
    let mut raw_dirs = Vec::with_capacity(packages.len());
    let mut check_paths = Vec::new();
    for package in packages {
        let raw = read_raw_dir(repo_root, package, ignore)?;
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
    let ignored = filter_git_ignored(repo_root, &check_paths);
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

fn read_raw_dir(
    repo_root: &Path,
    package: &str,
    ignore: &[String],
) -> Result<Option<Vec<RawEntry>>> {
    let full = if package.is_empty() {
        repo_root.to_path_buf()
    } else {
        let Ok(safe_dir) = check_no_symlinks(repo_root, package) else {
            return Ok(None);
        };
        safe_dir
    };
    if !full.is_dir() {
        return Ok(None);
    }
    let mut raw_entries = Vec::new();
    for entry in fs::read_dir(&full)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = join_repo_rel(package, &name)?;
        if is_ignored_repo_path(&rel, &name, ignore) {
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

fn missing_dir() -> DirObservation {
    DirObservation {
        exists: false,
        has_build_file: false,
        entries: Vec::new(),
    }
}
