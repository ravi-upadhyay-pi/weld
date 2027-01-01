use std::collections::BTreeSet;
use std::mem;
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
    if include_globs.is_empty() {
        return Ok(GlobResult {
            files: Vec::new(),
            observed_dirs: Vec::new(),
        });
    }
    let exclude_globs = compile_globs(exclude);
    let mut files = BTreeSet::new();
    let mut observed_dirs = BTreeSet::new();
    let mut level = vec![String::new()];
    let mut scratch = GlobScratch::default();
    while !level.is_empty() {
        let (batch_rel, batch_repo) = prepare_glob_batch(package, level)?;
        let observations = observe_batch(repo_root, &batch_repo)?;
        let mut next_level = Vec::new();
        for ((rel_dir, repo_dir), observation) in
            batch_rel.into_iter().zip(batch_repo).zip(observations)
        {
            observed_dirs.insert(repo_dir);
            process_observation(
                &rel_dir,
                observation,
                &include_globs,
                &exclude_globs,
                &mut scratch,
                &mut next_level,
                &mut files,
            );
        }
        level = next_level;
    }
    Ok(GlobResult {
        files: files.into_iter().collect(),
        observed_dirs: observed_dirs.into_iter().collect(),
    })
}

#[derive(Default)]
struct GlobScratch {
    dp: Vec<bool>,
    next: Vec<bool>,
}

enum GlobSegment {
    DoubleStar,
    Pattern(String),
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
                    GlobSegment::Pattern(seg.to_string())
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

    fn allows_dir(&self, dir_segs: &[&str], leaf: &str) -> bool {
        let total = dir_segs.len() + 1;
        let limit = match self.first_double_star {
            Some(star_idx) => total.min(star_idx),
            None if self.segments.len() <= total => return false,
            None => total,
        };
        (0..limit).all(|idx| match &self.segments[idx] {
            GlobSegment::Pattern(pat) => match_segment(pat, path_seg(dir_segs, leaf, idx)),
            GlobSegment::DoubleStar => unreachable!("limit is bounded by first_double_star"),
        })
    }

    fn matches(&self, dir_segs: &[&str], leaf: &str, scratch: &mut GlobScratch) -> bool {
        let total = dir_segs.len() + 1;
        scratch.dp.clear();
        scratch.dp.resize(total + 1, false);
        scratch.next.clear();
        scratch.next.resize(total + 1, false);
        scratch.dp[0] = true;
        for pat_seg in &self.segments {
            scratch.next.fill(false);
            match pat_seg {
                GlobSegment::DoubleStar => {
                    scratch.next[0] = scratch.dp[0];
                    for j in 1..=total {
                        scratch.next[j] = scratch.dp[j] || scratch.next[j - 1];
                    }
                }
                GlobSegment::Pattern(pat) => {
                    for j in 1..=total {
                        scratch.next[j] = scratch.dp[j - 1]
                            && match_segment(pat, path_seg(dir_segs, leaf, j - 1));
                    }
                }
            }
            mem::swap(&mut scratch.dp, &mut scratch.next);
        }
        scratch.dp[total]
    }
}

fn prepare_glob_batch(package: &str, level: Vec<String>) -> Result<(Vec<String>, Vec<String>)> {
    let mut seen = BTreeSet::new();
    let mut batch_rel = Vec::with_capacity(level.len());
    let mut batch_repo = Vec::with_capacity(level.len());
    for rel_dir in level {
        if !seen.insert(rel_dir.clone()) {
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
    Ok((batch_rel, batch_repo))
}

fn process_observation(
    rel_dir: &str,
    observation: DirObservation,
    include_globs: &[CompiledGlob],
    exclude_globs: &[CompiledGlob],
    scratch: &mut GlobScratch,
    next_level: &mut Vec<String>,
    files: &mut BTreeSet<String>,
) {
    if !observation.exists || (!rel_dir.is_empty() && observation.has_build_file) {
        return;
    }
    let dir_segs: Vec<&str> = rel_dir.split('/').filter(|seg| !seg.is_empty()).collect();
    for entry in observation.entries {
        let entry_rel = if rel_dir.is_empty() {
            entry.name.clone()
        } else {
            format!("{rel_dir}/{}", entry.name)
        };
        if entry.is_dir {
            if include_globs
                .iter()
                .any(|glob| glob.allows_dir(&dir_segs, &entry.name))
            {
                next_level.push(entry_rel);
            }
            continue;
        }
        if include_globs
            .iter()
            .any(|glob| glob.matches(&dir_segs, &entry.name, scratch))
            && !exclude_globs
                .iter()
                .any(|glob| glob.matches(&dir_segs, &entry.name, scratch))
        {
            files.insert(entry_rel);
        }
    }
}

fn path_seg<'a>(dir_segs: &[&'a str], leaf: &'a str, idx: usize) -> &'a str {
    dir_segs.get(idx).copied().unwrap_or(leaf)
}

fn compile_globs(patterns: &[String]) -> Vec<CompiledGlob> {
    patterns
        .iter()
        .filter_map(|pattern| CompiledGlob::parse(pattern))
        .collect()
}

fn match_segment(pat: &str, text: &str) -> bool {
    if pat.is_ascii() && text.is_ascii() {
        return match_segment_slice(pat.as_bytes(), text.as_bytes(), b'*', b'?');
    }
    let pat_chars: Vec<char> = pat.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    match_segment_slice(&pat_chars, &text_chars, '*', '?')
}

fn match_segment_slice<T: Copy + PartialEq>(pat: &[T], text: &[T], star: T, question: T) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == text[ti] || pat[pi] == question) {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < pat.len() && pat[pi] == star {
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
    while pi < pat.len() && pat[pi] == star {
        pi += 1;
    }
    pi == pat.len()
}
