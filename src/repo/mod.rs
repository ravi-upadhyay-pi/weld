pub mod git_fetch;
pub mod manifest;
pub mod toml;

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::fs_util::format_cycle;
use crate::fs_util::short_hash;
use crate::model::label::RepoId;
use crate::model::label::normalize_rel_path;
use crate::repo::git_fetch::GitCache;
use crate::repo::git_fetch::current_branch;
use crate::repo::git_fetch::normalize_git_origin;
use crate::repo::manifest::BranchPolicy;
use crate::repo::manifest::DepSpec;
use crate::repo::manifest::LocalConfig;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::LockedRepo;
use crate::repo::manifest::PathOverride;
use crate::repo::manifest::RepoManifest;
use crate::repo::manifest::WorkspaceManifest;
use crate::repo::manifest::parse_local_config;
use crate::repo::manifest::parse_lock_file;
use crate::repo::manifest::parse_repo_manifest;
use crate::repo::manifest::parse_workspace_manifest;

/// Options controlling repository resolution precedence and remote fetching.
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub locked: bool,
    pub trusted_branch_fetch: bool,
    pub current_branch: Option<String>,
    pub overrides: BTreeMap<String, PathBuf>,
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

/// Default filesystem + Git repository resolver implementing diamond unification and overrides.
#[derive(Debug, Clone)]
pub struct DefaultRepoResolver {
    pub git_cache: GitCache,
}

impl RepoGraph {
    /// Looks up a resolved repository entry by canonical ID.
    pub fn get(&self, id: &RepoId) -> Option<&RepoEntry> {
        self.repos.get(id)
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

    /// Returns registered toolchain labels in root -> direct -> transitive BFS order.
    pub fn toolchain_order(&self) -> Vec<String> {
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
            for label in &entry.manifest.toolchains {
                if seen_labels.insert(label.clone()) {
                    ordered.push(label.clone());
                }
            }
            for dep_id in entry.alias_map.values() {
                if seen_repos.insert(dep_id.clone()) {
                    queue.push_back(dep_id.clone());
                }
            }
        }
        ordered
    }
}

impl DefaultRepoResolver {
    /// Constructs a resolver backed by `git_cache`.
    pub fn new(git_cache: GitCache) -> Self {
        Self { git_cache }
    }
}

impl RepoResolver for DefaultRepoResolver {
    fn resolve(&self, root_dir: &Path, options: &ResolveOptions) -> Result<RepoGraph> {
        let canonical_root = fs::canonicalize(root_dir)
            .with_context(|| format!("canonicalize repo root {}", root_dir.display()))?;
        let root_manifest = load_optional_manifest(&canonical_root)?;
        let workspace = load_optional_workspace(&canonical_root)?;
        let local_cfg = load_optional_local_config(&canonical_root)?;
        let lock_file = load_optional_lock(&canonical_root)?;
        let branch = options
            .current_branch
            .clone()
            .or_else(|| current_branch(&canonical_root));
        let mut ctx = ResolverState {
            git_cache: &self.git_cache,
            root_dir: canonical_root.clone(),
            options,
            current_branch: branch,
            workspace,
            local_cfg,
            lock_file,
            repos: BTreeMap::new(),
            origin_to_id: BTreeMap::new(),
            active_stack: Vec::new(),
        };
        let root_origin = canonical_origin_with_subdir(&canonical_root.to_string_lossy(), None)?;
        ctx.resolve_entry(
            RepoId::root(),
            canonical_root,
            root_origin,
            None,
            root_manifest,
        )?;
        Ok(RepoGraph {
            root: RepoId::root(),
            repos: ctx.repos,
        })
    }
}

struct ResolverState<'a> {
    git_cache: &'a GitCache,
    root_dir: PathBuf,
    options: &'a ResolveOptions,
    current_branch: Option<String>,
    workspace: WorkspaceManifest,
    local_cfg: LocalConfig,
    lock_file: LockFile,
    repos: BTreeMap<RepoId, RepoEntry>,
    origin_to_id: BTreeMap<String, RepoId>,
    active_stack: Vec<String>,
}

struct ResolvedDep {
    root_dir: PathBuf,
    origin: String,
    rev: Option<String>,
    manifest: RepoManifest,
}

impl<'a> ResolverState<'a> {
    fn resolve_entry(
        &mut self,
        repo_id: RepoId,
        root_dir: PathBuf,
        canonical_origin: String,
        rev: Option<String>,
        manifest: RepoManifest,
    ) -> Result<()> {
        if self.active_stack.contains(&canonical_origin) {
            bail!(
                "repository dependency cycle detected: {}",
                format_cycle(&self.active_stack, &canonical_origin)
            );
        }
        self.active_stack.push(canonical_origin.clone());
        self.origin_to_id
            .insert(canonical_origin.clone(), repo_id.clone());
        let mut alias_map = BTreeMap::new();
        for (alias, dep_spec) in &manifest.deps {
            let child_id = self.resolve_dependency(&root_dir, alias, dep_spec)?;
            alias_map.insert(alias.clone(), child_id);
        }
        self.active_stack.pop();
        self.repos.insert(
            repo_id.clone(),
            RepoEntry {
                id: repo_id,
                root_dir,
                canonical_origin,
                rev,
                alias_map,
                manifest,
            },
        );
        Ok(())
    }

    fn resolve_dependency(
        &mut self,
        parent_dir: &Path,
        alias: &str,
        dep_spec: &DepSpec,
    ) -> Result<RepoId> {
        let resolved = self.fetch_dependency(parent_dir, alias, dep_spec)?;
        if self.active_stack.contains(&resolved.origin) {
            bail!(
                "repository dependency cycle detected: {}",
                format_cycle(&self.active_stack, &resolved.origin)
            );
        }
        if let Some(existing_id) = self.origin_to_id.get(&resolved.origin).cloned() {
            self.verify_unified_rev(&existing_id, &resolved)?;
            return Ok(existing_id);
        }
        let repo_id = self.allocate_repo_id(alias, &resolved.manifest.name, &resolved.origin)?;
        self.resolve_entry(
            repo_id.clone(),
            resolved.root_dir,
            resolved.origin,
            resolved.rev,
            resolved.manifest,
        )?;
        Ok(repo_id)
    }

    fn fetch_dependency(
        &self,
        parent_dir: &Path,
        alias: &str,
        dep_spec: &DepSpec,
    ) -> Result<ResolvedDep> {
        if let Some(override_dir) = self.options.overrides.get(alias) {
            return load_local_dep(override_dir, None);
        }
        if let Some(local_override) = self.local_cfg.repos.get(alias) {
            return load_path_override(&self.root_dir, local_override);
        }
        if let Some(ws_override) = self.workspace.repos.get(alias) {
            return load_path_override(&self.root_dir, ws_override);
        }
        match dep_spec {
            DepSpec::Path { path, subdir } => {
                let resolved_path = resolve_relative_dir(parent_dir, path)?;
                load_local_dep(&resolved_path, subdir.as_deref())
            }
            DepSpec::Git {
                url,
                rev,
                branch,
                branches,
                subdir,
            } => self.fetch_git_dep(
                alias,
                url,
                rev.as_deref(),
                branch.as_deref(),
                branches.as_ref(),
                subdir.as_deref(),
            ),
        }
    }

    fn fetch_git_dep(
        &self,
        alias: &str,
        url: &str,
        pinned_rev: Option<&str>,
        branch: Option<&str>,
        branches: Option<&BranchPolicy>,
        subdir: Option<&str>,
    ) -> Result<ResolvedDep> {
        let base_origin = normalize_git_origin(url);
        let origin = canonical_origin_with_subdir(&base_origin, subdir)?;
        let locked = self.find_locked(alias, &base_origin, subdir);
        let selected_rev = if self.options.locked {
            locked
                .map(|entry| entry.rev.clone())
                .or_else(|| pinned_rev.map(ToString::to_string))
                .ok_or_else(|| {
                    anyhow!("dependency '{alias}' has no locked revision in locked mode")
                })?
        } else if let Some(rev) = pinned_rev {
            rev.to_string()
        } else if let Some(entry) = locked {
            entry.rev.clone()
        } else if let Some(target_branch) = self.select_branch(branch, branches)? {
            if !self.options.trusted_branch_fetch {
                bail!(
                    "dependency '{alias}' tracks branch '{target_branch}' without a lock entry; pass trusted mode or pin 'rev'"
                );
            }
            self.git_cache.resolve_remote_ref(url, &target_branch)?
        } else {
            bail!("dependency '{alias}' must specify 'rev', 'branch', 'branches', or a lock entry")
        };
        let checkout_root = self.git_cache.checkout_rev(
            url,
            &selected_rev,
            self.options.trusted_branch_fetch || !self.options.locked,
        )?;
        let root_dir = apply_subdir(&checkout_root, subdir)?;
        let manifest = load_optional_manifest(&root_dir)?;
        Ok(ResolvedDep {
            root_dir,
            origin,
            rev: Some(selected_rev),
            manifest,
        })
    }

    fn select_branch(
        &self,
        branch: Option<&str>,
        branches: Option<&BranchPolicy>,
    ) -> Result<Option<String>> {
        if let Some(policy) = branches {
            return Ok(Some(policy.resolve(self.current_branch.as_deref())?));
        }
        Ok(branch.map(ToString::to_string))
    }

    fn find_locked(
        &self,
        alias: &str,
        base_origin: &str,
        subdir: Option<&str>,
    ) -> Option<&LockedRepo> {
        self.lock_file
            .repos
            .iter()
            .find(|entry| entry.origin == base_origin && entry.subdir.as_deref() == subdir)
            .or_else(|| {
                self.lock_file
                    .repos
                    .iter()
                    .find(|entry| entry.name == alias && entry.subdir.as_deref() == subdir)
            })
    }

    fn verify_unified_rev(&self, existing_id: &RepoId, candidate: &ResolvedDep) -> Result<()> {
        let Some(existing) = self.repos.get(existing_id) else {
            return Ok(());
        };
        if let (Some(existing_rev), Some(new_rev)) = (&existing.rev, &candidate.rev)
            && existing_rev != new_rev
        {
            bail!(
                "conflicting revisions for '{}': '{}' vs '{}'",
                candidate.origin,
                existing_rev,
                new_rev
            );
        }
        Ok(())
    }

    fn allocate_repo_id(&self, alias: &str, manifest_name: &str, origin: &str) -> Result<RepoId> {
        let preferred = if manifest_name.is_empty() {
            alias
        } else {
            manifest_name
        };
        let candidate = RepoId::parse(preferred)?;
        if !candidate.is_root() && !self.repos.contains_key(&candidate) {
            return Ok(candidate);
        }
        RepoId::parse(&format!("{preferred}-{}", short_hash(origin)))
    }
}

fn load_local_dep(base_dir: &Path, subdir: Option<&str>) -> Result<ResolvedDep> {
    let canonical = fs::canonicalize(base_dir)
        .with_context(|| format!("canonicalize dependency dir {}", base_dir.display()))?;
    let root_dir = apply_subdir(&canonical, subdir)?;
    let origin = canonical_origin_with_subdir(&canonical.to_string_lossy(), subdir)?;
    let manifest = load_optional_manifest(&root_dir)?;
    Ok(ResolvedDep {
        root_dir,
        origin,
        rev: None,
        manifest,
    })
}

fn load_path_override(parent_dir: &Path, entry: &PathOverride) -> Result<ResolvedDep> {
    let resolved = resolve_relative_dir(parent_dir, &entry.path)?;
    load_local_dep(&resolved, entry.subdir.as_deref())
}

fn resolve_relative_dir(base_dir: &Path, raw_path: &str) -> Result<PathBuf> {
    let candidate = Path::new(raw_path);
    if candidate.is_absolute() {
        return Ok(candidate.to_path_buf());
    }
    Ok(base_dir.join(candidate))
}

fn apply_subdir(base_dir: &Path, subdir: Option<&str>) -> Result<PathBuf> {
    let Some(raw) = subdir else {
        return Ok(base_dir.to_path_buf());
    };
    let norm = normalize_rel_path(raw)?;
    Ok(base_dir.join(norm))
}

fn canonical_origin_with_subdir(origin: &str, subdir: Option<&str>) -> Result<String> {
    let norm_origin = normalize_git_origin(origin);
    let Some(raw_subdir) = subdir else {
        return Ok(norm_origin);
    };
    Ok(format!("{norm_origin}#{}", normalize_rel_path(raw_subdir)?))
}

fn load_optional_manifest(dir: &Path) -> Result<RepoManifest> {
    load_optional_file(dir, "REPO.toml", parse_repo_manifest)
}

fn load_optional_workspace(dir: &Path) -> Result<WorkspaceManifest> {
    load_optional_file(dir, "WORKSPACE.toml", parse_workspace_manifest)
}

fn load_optional_local_config(dir: &Path) -> Result<LocalConfig> {
    load_optional_file(dir, ".weld.local.toml", parse_local_config)
}

fn load_optional_lock(dir: &Path) -> Result<LockFile> {
    load_optional_file(dir, "REPO.lock", parse_lock_file)
}

fn load_optional_file<T: Default>(
    dir: &Path,
    filename: &str,
    parse: fn(&str) -> Result<T>,
) -> Result<T> {
    let path = dir.join(filename);
    if !path.is_file() {
        return Ok(T::default());
    }
    let content = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    parse(&content).with_context(|| format!("parse {}", path.display()))
}

#[cfg(test)]
#[path = "../../tests/unit_repo.rs"]
mod tests;
