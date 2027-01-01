use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use serde::Serialize;

use crate::fs_util::canonicalize_clean;
use crate::fs_util::check_no_symlinks;
use crate::model::label::normalize_rel_path;
use crate::repo::canonical_origin_with_subdir;
use crate::repo::load_required_file;
use crate::repo::manifest::DepSpec;
use crate::repo::manifest::MANIFEST_FILE;
use crate::repo::manifest::PathOverride;
use crate::repo::manifest::RemoteCacheConfig;
use crate::repo::manifest::RepoManifest;
use crate::repo::manifest::parse_repo_manifest;
use crate::repo::manifest::parse_workspace_manifest;
use crate::repo::resolve_relative_dir;

/// Machine-readable report emitted by `weld repo inspect`.
#[derive(Debug, Clone, Serialize)]
pub struct RepoInspectReport {
    pub name: String,
    pub deps: Vec<InspectedDep>,
    pub toolchains: Vec<String>,
    pub config: BTreeMap<String, BTreeMap<String, String>>,
    pub remote_cache: Option<RemoteCacheConfig>,
}

/// Single dependency summary entry inside `RepoInspectReport`.
#[derive(Debug, Clone, Serialize)]
pub struct InspectedDep {
    pub name: String,
    pub kind: &'static str,
    pub url: Option<String>,
    pub canonical_origin: Option<String>,
    pub rev: Option<String>,
    pub branch: Option<String>,
    pub path: Option<String>,
    pub subdir: Option<String>,
}

/// Machine-readable report emitted by `weld workspace status`.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceStatusReport {
    pub root: String,
    pub members: Vec<String>,
    pub repos: Vec<WorkspaceRepoStatus>,
    pub conflicts: Vec<DepConflict>,
}

/// Single workspace repository check entry inside `WorkspaceStatusReport`.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceRepoStatus {
    pub name: String,
    pub path: String,
    pub exists: bool,
    pub repo_name: Option<String>,
}

/// Cross-member dependency pin conflict grouped by canonical origin.
#[derive(Debug, Clone, Serialize)]
pub struct DepConflict {
    pub canonical_origin: String,
    pub pins: Vec<ConflictPin>,
}

/// One member's pinned revision participating in a `DepConflict`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ConflictPin {
    pub owner: String,
    pub dep_name: String,
    pub rev: String,
}

/// Parses `<dir>/WELD` into a machine-readable inspection report.
pub fn inspect_repo(dir: &Path) -> Result<RepoInspectReport> {
    let manifest = load_required_file(&dir.join(MANIFEST_FILE), parse_repo_manifest)?;
    let mut deps = Vec::with_capacity(manifest.deps.len());
    for (name, spec) in manifest.deps {
        deps.push(match spec {
            DepSpec::Git {
                url,
                rev,
                branch,
                subdir,
                ..
            } => InspectedDep {
                name,
                kind: "git",
                canonical_origin: Some(canonical_origin_with_subdir(&url, subdir.as_deref())?),
                url: Some(url),
                rev,
                branch,
                path: None,
                subdir,
            },
            DepSpec::Path { path, subdir } => InspectedDep {
                name,
                kind: "path",
                url: None,
                canonical_origin: None,
                rev: None,
                branch: None,
                path: Some(path),
                subdir,
            },
        });
    }
    Ok(RepoInspectReport {
        name: manifest.name,
        deps,
        toolchains: manifest.toolchains,
        config: manifest.config,
        remote_cache: manifest.remote_cache,
    })
}

/// Parses `<dir>/WELD` (workspace manifest) and every member's `WELD`, checking paths and pin conflicts.
pub fn inspect_workspace(dir: &Path) -> Result<WorkspaceStatusReport> {
    let root = canonicalize_clean(dir)
        .with_context(|| format!("canonicalize workspace root {}", dir.display()))?;
    let ws = load_required_file(&root.join(MANIFEST_FILE), parse_workspace_manifest)?;
    let mut scanned: BTreeMap<PathBuf, (String, RepoManifest)> = BTreeMap::new();
    for member in &ws.members {
        scan_workspace_repo(&resolve_relative_dir(&root, member), member, &mut scanned)?;
    }
    let mut repos = Vec::with_capacity(ws.repos.len());
    for (name, entry) in &ws.repos {
        let resolved = resolve_override_path(&root, entry)?;
        let exists = resolved.is_dir();
        let repo_name = if exists {
            scan_workspace_repo(&resolved, name, &mut scanned)?
        } else {
            None
        };
        repos.push(WorkspaceRepoStatus {
            name: name.clone(),
            path: resolved.to_string_lossy().to_string(),
            exists,
            repo_name,
        });
    }
    let conflicts = collect_pin_conflicts(&scanned)?;
    Ok(WorkspaceStatusReport {
        root: root.to_string_lossy().to_string(),
        members: ws.members,
        repos,
        conflicts,
    })
}

fn scan_workspace_repo(
    dir: &Path,
    fallback_owner: &str,
    scanned: &mut BTreeMap<PathBuf, (String, RepoManifest)>,
) -> Result<Option<String>> {
    if !dir.join(MANIFEST_FILE).is_file() {
        return Ok(None);
    }
    let canonical = canonicalize_clean(dir)?;
    if let Some((_, existing)) = scanned.get(&canonical) {
        return Ok((!existing.name.is_empty()).then(|| existing.name.clone()));
    }
    let manifest = load_required_file(&canonical.join(MANIFEST_FILE), parse_repo_manifest)?;
    let repo_name = (!manifest.name.is_empty()).then(|| manifest.name.clone());
    let owner = repo_name
        .clone()
        .unwrap_or_else(|| fallback_owner.to_string());
    scanned.insert(canonical, (owner, manifest));
    Ok(repo_name)
}

fn collect_pin_conflicts(
    scanned: &BTreeMap<PathBuf, (String, RepoManifest)>,
) -> Result<Vec<DepConflict>> {
    let mut pins_by_origin: BTreeMap<String, Vec<ConflictPin>> = BTreeMap::new();
    for (owner, manifest) in scanned.values() {
        for (dep_name, spec) in &manifest.deps {
            let DepSpec::Git {
                url,
                rev: Some(rev),
                subdir,
                ..
            } = spec
            else {
                continue;
            };
            let canonical_origin = canonical_origin_with_subdir(url, subdir.as_deref())?;
            pins_by_origin
                .entry(canonical_origin)
                .or_default()
                .push(ConflictPin {
                    owner: owner.clone(),
                    dep_name: dep_name.clone(),
                    rev: rev.clone(),
                });
        }
    }
    let mut conflicts = Vec::new();
    for (canonical_origin, mut pins) in pins_by_origin {
        let Some(first) = pins.first() else {
            continue;
        };
        if pins[1..].iter().all(|pin| pin.rev == first.rev) {
            continue;
        }
        pins.sort();
        conflicts.push(DepConflict {
            canonical_origin,
            pins,
        });
    }
    Ok(conflicts)
}

fn resolve_override_path(root: &Path, entry: &PathOverride) -> Result<PathBuf> {
    let base = resolve_relative_dir(root, &entry.path);
    let Some(raw_subdir) = entry.subdir.as_deref() else {
        return Ok(base);
    };
    let norm = normalize_rel_path(raw_subdir)?;
    if base.is_dir() {
        return check_no_symlinks(&base, &norm);
    }
    Ok(base.join(norm))
}
