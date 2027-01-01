use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;

use crate::changes::observe_dirs_batch;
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
) -> Result<GlobResult> {
    run_glob_with_observer(repo_root, package, include, exclude, &|root, dirs| {
        observe_dirs_batch(root, dirs)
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
    let include_globs = compile_globs(include);
    let exclude_globs = compile_globs(exclude);
    let mut files = BTreeSet::new();
    let mut observed_dirs = BTreeSet::new();
    let mut level = vec![(String::new(), Vec::new())];
    let mut seen_dirs = BTreeSet::new();
    while !level.is_empty() {
        let mut batch_rel = Vec::new();
        let mut batch_repo = Vec::new();
        for (rel_dir, dir_segs) in level {
            if !seen_dirs.insert(rel_dir.clone()) {
                continue;
            }
            let repo_dir = if rel_dir.is_empty() {
                package.to_string()
            } else {
                join_repo_rel(package, &rel_dir)?
            };
            batch_rel.push((rel_dir, dir_segs));
            batch_repo.push(repo_dir);
        }
        if batch_repo.is_empty() {
            break;
        }
        let observations = observe_batch(repo_root, &batch_repo)?;
        let mut next_level = Vec::new();
        for (((rel_dir, dir_segs), repo_dir), observation) in
            batch_rel.into_iter().zip(batch_repo).zip(observations)
        {
            observed_dirs.insert(repo_dir);
            if !observation.exists || (!rel_dir.is_empty() && observation.has_build_file) {
                continue;
            }
            for entry in observation.entries {
                let entry_rel = if rel_dir.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{rel_dir}/{}", entry.name)
                };
                let entry_chars: Vec<char> = entry.name.chars().collect();
                if entry.is_dir {
                    if include_globs
                        .iter()
                        .any(|glob| glob.allows_dir(&dir_segs, &entry_chars))
                    {
                        let mut child_segs = dir_segs.clone();
                        child_segs.push(entry_chars);
                        next_level.push((entry_rel, child_segs));
                    }
                    continue;
                }
                if include_globs
                    .iter()
                    .any(|glob| glob.matches(&dir_segs, &entry_chars))
                    && !exclude_globs
                        .iter()
                        .any(|glob| glob.matches(&dir_segs, &entry_chars))
                {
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

enum GlobSegment {
    DoubleStar,
    Chars(Vec<char>),
}

struct CompiledGlob {
    segments: Vec<GlobSegment>,
    first_double_star: Option<usize>,
}

impl CompiledGlob {
    fn parse(pattern: &str) -> Option<Self> {
        let is_dir_prefix = pattern.ends_with('/');
        let mut segments: Vec<GlobSegment> = pattern
            .trim_matches('/')
            .split('/')
            .filter(|seg| !seg.is_empty())
            .map(|seg| {
                if seg == "**" {
                    GlobSegment::DoubleStar
                } else {
                    GlobSegment::Chars(seg.chars().collect())
                }
            })
            .collect();
        if is_dir_prefix {
            segments.push(GlobSegment::DoubleStar);
        } else if segments.is_empty() {
            return None;
        }
        let first_double_star = segments
            .iter()
            .position(|seg| matches!(seg, GlobSegment::DoubleStar));
        Some(Self {
            segments,
            first_double_star,
        })
    }

    fn allows_dir(&self, dir_segs: &[Vec<char>], leaf: &[char]) -> bool {
        let total = dir_segs.len() + 1;
        let limit = match self.first_double_star {
            Some(star_idx) => total.min(star_idx),
            None if self.segments.len() <= total => return false,
            None => total,
        };
        (0..limit).all(|idx| segment_matches(&self.segments[idx], path_seg(dir_segs, leaf, idx)))
    }

    fn matches(&self, dir_segs: &[Vec<char>], leaf: &[char]) -> bool {
        let total = dir_segs.len() + 1;
        let mut dp = vec![false; total + 1];
        dp[0] = true;
        for pat_seg in &self.segments {
            let mut next = vec![false; total + 1];
            match pat_seg {
                GlobSegment::DoubleStar => {
                    next[0] = dp[0];
                    for j in 1..=total {
                        next[j] = dp[j] || next[j - 1];
                    }
                }
                GlobSegment::Chars(pat_chars) => {
                    for j in 1..=total {
                        next[j] = dp[j - 1]
                            && chars_match_segment(pat_chars, path_seg(dir_segs, leaf, j - 1));
                    }
                }
            }
            dp = next;
        }
        dp[total]
    }
}

fn path_seg<'a>(dir_segs: &'a [Vec<char>], leaf: &'a [char], idx: usize) -> &'a [char] {
    dir_segs.get(idx).map(Vec::as_slice).unwrap_or(leaf)
}

fn compile_globs(patterns: &[String]) -> Vec<CompiledGlob> {
    patterns
        .iter()
        .filter_map(|pattern| CompiledGlob::parse(pattern))
        .collect()
}

fn segment_matches(pat: &GlobSegment, text: &[char]) -> bool {
    match pat {
        GlobSegment::DoubleStar => true,
        GlobSegment::Chars(chars) => chars_match_segment(chars, text),
    }
}

fn chars_match_segment(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == '?') {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == '*' {
            pi += 1;
            star_pi = Some(pi);
            star_ti = ti;
            continue;
        }
        if let Some(saved_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = saved_pi;
            continue;
        }
        return false;
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}
