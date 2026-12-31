use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;

use crate::changes::observe_dirs_batch_with_ignore;
use crate::exec::builtin_ops::glob_matches;
use crate::model::DirObservation;
use crate::model::label::join_repo_rel;

/// Output of a package-boundary-aware glob evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobResult {
    pub files: Vec<String>,
    pub observed_dirs: Vec<String>,
}

/// Evaluates `include` and `exclude` patterns under `package`, skipping subpackages and ignored entries.
pub fn run_glob(
    repo_root: &Path,
    package: &str,
    include: &[String],
    exclude: &[String],
    ignore: &[String],
) -> Result<GlobResult> {
    run_glob_with_observer(repo_root, package, include, exclude, &|root, dirs| {
        observe_dirs_batch_with_ignore(root, dirs, ignore)
    })
}

/// Evaluates `include` and `exclude` patterns using a caller-supplied batched directory observer.
pub fn run_glob_with_observer(
    repo_root: &Path,
    package: &str,
    include: &[String],
    exclude: &[String],
    observe_batch: &dyn Fn(&Path, &[String]) -> Result<Vec<DirObservation>>,
) -> Result<GlobResult> {
    let mut files = BTreeSet::new();
    let mut observed_dirs = BTreeSet::new();
    let mut level = vec![String::new()];
    let mut seen_dirs = BTreeSet::new();
    while !level.is_empty() {
        let mut batch_rel = Vec::new();
        let mut batch_repo = Vec::new();
        for rel_dir in level {
            if !seen_dirs.insert(rel_dir.clone()) {
                continue;
            }
            let repo_dir = if rel_dir.is_empty() {
                package.to_string()
            } else {
                join_repo_rel(package, &rel_dir)?
            };
            batch_rel.push(rel_dir);
            batch_repo.push(repo_dir);
        }
        if batch_repo.is_empty() {
            break;
        }
        let observations = observe_batch(repo_root, &batch_repo)?;
        let mut next_level = Vec::new();
        for ((rel_dir, repo_dir), observation) in
            batch_rel.into_iter().zip(batch_repo).zip(observations)
        {
            observed_dirs.insert(repo_dir);
            if !observation.exists || (!rel_dir.is_empty() && observation.has_build_file) {
                continue;
            }
            for entry in observation.entries {
                let entry_rel = if rel_dir.is_empty() {
                    entry.name
                } else {
                    format!("{rel_dir}/{}", entry.name)
                };
                if entry.is_dir {
                    if include_allows_dir(include, &entry_rel) {
                        next_level.push(entry_rel);
                    }
                    continue;
                }
                if matches_any(include, &entry_rel) && !matches_any(exclude, &entry_rel) {
                    files.insert(entry_rel);
                }
            }
        }
        level = next_level;
    }
    Ok(GlobResult {
        files: files.into_iter().collect(),
        observed_dirs: observed_dirs.into_iter().collect(),
    })
}

fn include_allows_dir(include: &[String], rel_dir: &str) -> bool {
    let dir_segments: Vec<&str> = rel_dir.split('/').collect();
    include.iter().any(|pattern| {
        let trimmed = pattern.trim_matches('/');
        let pat_segments: Vec<&str> = trimmed.split('/').collect();
        if let Some(star_idx) = pat_segments.iter().position(|seg| *seg == "**") {
            let check_len = dir_segments.len().min(star_idx);
            if check_len == 0 {
                return true;
            }
            let pat_prefix = pat_segments[..check_len].join("/");
            let dir_prefix = dir_segments[..check_len].join("/");
            return glob_matches(&pat_prefix, &dir_prefix);
        }
        if pat_segments.len() <= dir_segments.len() {
            return false;
        }
        let prefix = pat_segments[..dir_segments.len()].join("/");
        glob_matches(&prefix, rel_dir)
    })
}

fn matches_any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim_matches('/');
        !trimmed.is_empty() && glob_matches(trimmed, path)
    })
}
