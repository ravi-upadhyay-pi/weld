pub mod git_fetch;
pub mod inspect;
pub mod manifest;
pub mod resolve;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::fs_util::canonicalize_clean;
use crate::model::MANIFEST_FILE;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;
use crate::model::label::normalize_rel_path;
use crate::repo::git_fetch::normalize_git_origin;
use crate::repo::manifest::ParsedManifest;
use crate::repo::manifest::RepoManifest;
use crate::repo::manifest::WorkspaceManifest;
use crate::repo::manifest::parse_manifest;

pub use crate::fs_util::FileStamp;
pub use crate::repo::inspect::ConflictPin;
pub use crate::repo::inspect::DepConflict;
pub use crate::repo::inspect::InspectedDep;
pub use crate::repo::inspect::RepoInspectReport;
pub use crate::repo::inspect::WorkspaceRepoStatus;
pub use crate::repo::inspect::WorkspaceStatusReport;
pub use crate::repo::inspect::inspect_repo;
pub use crate::repo::inspect::inspect_workspace;
pub use crate::repo::manifest::InstallConfig;
pub use crate::repo::manifest::USER_CONFIG_FILE;
pub use crate::repo::manifest::parse_user_config;
pub use crate::repo::manifest::user_config_path;
pub use crate::repo::resolve::DefaultRepoResolver;
pub use crate::repo::resolve::load_effective_install_config;
pub use crate::repo::resolve::load_effective_storage_config;
pub use crate::repo::resolve::load_effective_ui_mode;

/// Controls which branch-tracked dependencies bypass `WELD.lock` to fetch fresh remote tips.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RefreshDeps {
    #[default]
    None,
    All,
    Only(BTreeSet<String>),
}

/// Options controlling repository resolution precedence and remote fetching.
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub locked: bool,
    pub offline: bool,
    pub trusted_branch_fetch: bool,
    pub current_branch: Option<String>,
    pub overrides: BTreeMap<String, PathBuf>,
    pub user_config_path: Option<PathBuf>,
    pub refresh_deps: RefreshDeps,
}

/// Resolved repository node inside a `RepoGraph`.
#[derive(Debug, Clone)]
pub struct RepoEntry {
    pub id: RepoId,
    pub root_dir: PathBuf,
    pub canonical_origin: String,
    pub rev: Option<String>,
    pub alias_map: BTreeMap<String, RepoId>,
    pub manifest: RepoManifest,
}

/// Complete resolved repository dependency graph rooted at the workspace repo.
#[derive(Debug, Clone)]
pub struct RepoGraph {
    pub root: RepoId,
    pub repos: BTreeMap<RepoId, RepoEntry>,
}

/// Boundary trait resolving a repository manifest tree into a `RepoGraph`.
pub trait RepoResolver {
    fn resolve(&self, root_dir: &Path, options: &ResolveOptions) -> Result<RepoGraph>;
}

impl RepoGraph {
    /// Looks up a resolved repository entry by canonical ID.
    pub fn get(&self, id: &RepoId) -> Option<&RepoEntry> {
        self.repos.get(id)
    }

    /// Returns true when `repo` is pinned to an immutable revision.
    pub fn is_immutable(&self, repo: &RepoId) -> bool {
        self.repos
            .get(repo)
            .is_some_and(|entry| entry.rev.is_some())
    }

    /// Resolves a local repository alias declared inside `from_repo` to its canonical `RepoId`.
    pub fn resolve_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId> {
        if alias.is_empty() {
            return Ok(self.root.clone());
        }
        let entry = self
            .repos
            .get(from_repo)
            .ok_or_else(|| anyhow!("unknown repository '{from_repo}'"))?;
        if alias == entry.manifest.name && !entry.manifest.name.is_empty() {
            return Ok(from_repo.clone());
        }
        entry
            .alias_map
            .get(alias)
            .cloned()
            .ok_or_else(|| anyhow!("repository '{from_repo}' has no dependency alias '{alias}'"))
    }

    /// Returns registered toolchain labels qualified by their declaring repo in BFS priority order.
    pub fn toolchain_order(&self) -> Result<Vec<CanonicalLabel>> {
        let mut ordered = Vec::new();
        let mut seen_repos = HashSet::new();
        let mut seen_labels = HashSet::new();
        let mut queue = VecDeque::new();
        seen_repos.insert(self.root.clone());
        queue.push_back(self.root.clone());
        while let Some(repo_id) = queue.pop_front() {
            let Some(entry) = self.repos.get(&repo_id) else {
                continue;
            };
            for raw in &entry.manifest.toolchains {
                let qualified = qualify_toolchain_label(self, &repo_id, raw)?;
                if seen_labels.insert(qualified.clone()) {
                    ordered.push(qualified);
                }
            }
            for dep_id in entry.alias_map.values() {
                if seen_repos.insert(dep_id.clone()) {
                    queue.push_back(dep_id.clone());
                }
            }
        }
        Ok(ordered)
    }
}

/// Discovers the repository root from explicit override or walking up for a repo `WELD` manifest or `.git`.
pub fn find_repo_root(explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let resolved = canonicalize_clean(path)
            .map_err(|err| anyhow!("invalid --repo '{}': {err}", path.display()))?;
        if !resolved.is_dir() {
            bail!("invalid --repo '{}': not a directory", path.display());
        }
        return Ok(resolved);
    }
    let mut cursor = cwd;
    loop {
        let manifest_path = cursor.join(MANIFEST_FILE);
        if manifest_path.is_file() {
            if !matches!(
                classify_manifest(&manifest_path)?,
                ParsedManifest::Workspace(_)
            ) {
                return canonicalize_clean(cursor).map_err(Into::into);
            }
        } else if cursor.join(".git").exists() {
            return canonicalize_clean(cursor).map_err(Into::into);
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
    bail!(
        "could not locate repository root (no {MANIFEST_FILE} or .git found above '{}'); pass --repo",
        cwd.display()
    );
}

/// Parses `path` as a unified `WELD` manifest, propagating I/O and Starlark errors.
pub fn classify_manifest(path: &Path) -> Result<ParsedManifest> {
    load_required_file(path, parse_manifest)
}

/// Walks upward from `start_dir` to locate the nearest directory containing a workspace `WELD` manifest.
pub fn find_workspace_manifest(start_dir: &Path) -> Result<Option<PathBuf>> {
    Ok(find_workspace_manifest_inner(start_dir, None)?.map(|(dir, _)| dir))
}

pub(super) fn find_workspace_manifest_tracked(
    start_dir: &Path,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<Option<(PathBuf, WorkspaceManifest)>> {
    find_workspace_manifest_inner(start_dir, Some(stamped))
}

fn find_workspace_manifest_inner(
    start_dir: &Path,
    mut stamped: Option<&mut Vec<(PathBuf, Option<FileStamp>)>>,
) -> Result<Option<(PathBuf, WorkspaceManifest)>> {
    let mut cursor = start_dir;
    loop {
        let candidate = cursor.join(MANIFEST_FILE);
        let is_file = match stamped.as_deref_mut() {
            Some(out) => {
                let meta = fs::metadata(&candidate).ok();
                let exists = meta.as_ref().is_some_and(Metadata::is_file);
                out.push((candidate.clone(), meta.as_ref().map(FileStamp::from_meta)));
                exists
            }
            None => candidate.is_file(),
        };
        if is_file && let ParsedManifest::Workspace(ws) = classify_manifest(&candidate)? {
            return Ok(Some((canonicalize_clean(cursor)?, ws)));
        }
        let Some(parent) = cursor.parent() else {
            return Ok(None);
        };
        cursor = parent;
    }
}

fn qualify_toolchain_label(
    graph: &RepoGraph,
    repo_id: &RepoId,
    raw: &str,
) -> Result<CanonicalLabel> {
    let mut parsed = CanonicalLabel::parse(raw, repo_id, "")?;
    if raw.trim().starts_with('@') {
        parsed.repo = graph.resolve_alias(repo_id, parsed.repo.as_str())?;
    }
    Ok(parsed)
}

pub(super) fn resolve_relative_dir(base_dir: &Path, raw_path: &str) -> PathBuf {
    let candidate = Path::new(raw_path);
    if candidate.is_absolute() {
        return candidate.to_path_buf();
    }
    base_dir.join(candidate)
}

pub(super) fn canonical_origin_with_subdir(origin: &str, subdir: Option<&str>) -> Result<String> {
    let norm_origin = normalize_git_origin(origin);
    let Some(raw_subdir) = subdir else {
        return Ok(norm_origin);
    };
    Ok(format!("{norm_origin}#{}", normalize_rel_path(raw_subdir)?))
}

pub(super) fn load_required_file<T>(path: &Path, parse: fn(&str) -> Result<T>) -> Result<T> {
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse(&content).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
#[path = "../../tests/unit_repo.rs"]
mod tests;
