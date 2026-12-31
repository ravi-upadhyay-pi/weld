use std::fs;
use std::path::Path;

use anyhow::Result;

use super::git::filter_git_ignored;
use crate::cas::hash_file;
use crate::label::is_ignored_repo_entry;
use crate::model::DirEntryInfo;
use crate::model::DirObservation;
use crate::model::FileObservation;
use crate::model::Stats;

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
    let mut results = observe_dirs_batch(repo_root, &[package.to_string()])?;
    Ok(results.pop().unwrap_or_else(missing_dir))
}

/// Observes multiple package directories using one batched `git check-ignore` call.
pub(super) fn observe_dirs_batch(
    repo_root: &Path,
    packages: &[String],
) -> Result<Vec<DirObservation>> {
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
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        observations.push(DirObservation {
            exists: true,
            has_build_file,
            entries,
        });
    }
    Ok(observations)
}

/// Discovers all packages containing a `BUILD` file inside `repo_root`.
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
            if obs.has_build_file {
                packages.push(pkg.clone());
            }
            for entry in obs.entries {
                if entry.is_dir {
                    next_level.push(join_rel(&pkg, &entry.name));
                }
            }
        }
        level = next_level;
    }
    packages.sort();
    Ok(packages)
}

fn read_raw_dir(repo_root: &Path, package: &str) -> Result<Option<Vec<RawEntry>>> {
    if !package.is_empty() && has_symlink_component(repo_root, package) {
        return Ok(None);
    }
    let full = if package.is_empty() {
        repo_root.to_path_buf()
    } else {
        repo_root.join(package)
    };
    if !full.is_dir() {
        return Ok(None);
    }
    let mut raw_entries = Vec::new();
    for entry in fs::read_dir(&full)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_repo_entry(&name) {
            continue;
        }
        let file_type = entry.file_type()?;
        let rel = join_rel(package, &name);
        raw_entries.push(RawEntry {
            name,
            rel,
            is_dir: file_type.is_dir(),
            is_file: file_type.is_file(),
        });
    }
    Ok(Some(raw_entries))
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

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn missing_dir() -> DirObservation {
    DirObservation {
        exists: false,
        has_build_file: false,
        entries: Vec::new(),
    }
}
