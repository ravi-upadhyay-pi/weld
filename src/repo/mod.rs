pub mod git_fetch;
pub mod manifest;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Serialize;

use crate::fs_util::check_no_symlinks;
use crate::fs_util::short_hash;
use crate::model::format_cycle;
use crate::model::label::CanonicalLabel;
use crate::model::label::RepoId;
use crate::model::label::normalize_rel_path;
use crate::repo::git_fetch::GitCache;
use crate::repo::git_fetch::current_branch;
use crate::repo::git_fetch::normalize_git_origin;
use crate::repo::manifest::BranchPolicy;
use crate::repo::manifest::DepSpec;
use crate::repo::manifest::LOCAL_CONFIG_FILE;
use crate::repo::manifest::LOCK_FILE_NAME;
use crate::repo::manifest::LocalConfig;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::LockedRepo;
use crate::repo::manifest::MANIFEST_FILE;
use crate::repo::manifest::ParsedManifest;
use crate::repo::manifest::PathOverride;
use crate::repo::manifest::RemoteCacheConfig;
use crate::repo::manifest::RepoManifest;
use crate::repo::manifest::WorkspaceManifest;
use crate::repo::manifest::parse_local_config;
use crate::repo::manifest::parse_lock_file;
use crate::repo::manifest::parse_manifest;
use crate::repo::manifest::parse_repo_manifest;
use crate::repo::manifest::parse_workspace_manifest;

/// Options controlling repository resolution precedence and remote fetching.
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    pub locked: bool,
    pub offline: bool,
    pub trusted_branch_fetch: bool,
    pub current_branch: Option<String>,
    pub overrides: BTreeMap<String, PathBuf>,
}

/// Lightweight filesystem stamp used to validate cached manifests and output directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    len: u64,
    mtime: Option<SystemTime>,
}

impl FileStamp {
    /// Captures metadata for `path`, returning `None` if missing or inaccessible.
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self::from_meta(&meta))
    }

    /// Captures metadata from an already-fetched `fs::Metadata`.
    pub fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime_sec: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
            len: meta.len(),
            mtime: meta.modified().ok(),
        }
    }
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
#[derive(Debug, Clone, Serialize)]
pub struct ConflictPin {
    pub owner: String,
    pub dep_name: String,
    pub rev: String,
}

/// Returns true if `path` parses cleanly as a workspace-only `WELD` manifest.
pub fn is_workspace_only_manifest(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    matches!(parse_manifest(&content), Ok(ParsedManifest::Workspace(_)))
}

/// Walks upward from `start_dir` to locate the nearest directory containing a workspace `WELD` manifest.
pub fn find_workspace_manifest(start_dir: &Path) -> Option<PathBuf> {
    let mut cursor = start_dir;
    loop {
        let candidate = cursor.join(MANIFEST_FILE);
        if candidate.is_file() && is_workspace_only_manifest(&candidate) {
            return cursor.canonicalize().ok();
        }
        cursor = cursor.parent()?;
    }
}

fn find_workspace_manifest_tracked(
    start_dir: &Path,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Option<PathBuf> {
    let mut cursor = start_dir;
    loop {
        let candidate = cursor.join(MANIFEST_FILE);
        let stamp = FileStamp::from_path(&candidate);
        let found = stamp.is_some() && is_workspace_only_manifest(&candidate);
        stamped.push((candidate, stamp));
        if found {
            return cursor.canonicalize().ok();
        }
        cursor = cursor.parent()?;
    }
}

/// Parses `<dir>/WELD` into a machine-readable inspection report.
pub fn inspect_repo(dir: &Path) -> Result<RepoInspectReport> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let manifest = load_required_file(&manifest_path, parse_repo_manifest)?;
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
    let root = fs::canonicalize(dir)
        .with_context(|| format!("canonicalize workspace root {}", dir.display()))?;
    let ws = load_required_file(&root.join(MANIFEST_FILE), parse_workspace_manifest)?;
    let mut scanned: BTreeMap<PathBuf, (String, RepoManifest)> = BTreeMap::new();
    for member in &ws.members {
        let member_dir = resolve_relative_dir(&root, member);
        if member_dir.join(MANIFEST_FILE).is_file() {
            let canonical = fs::canonicalize(&member_dir)?;
            let manifest = load_required_file(&canonical.join(MANIFEST_FILE), parse_repo_manifest)?;
            let owner = if manifest.name.is_empty() {
                member.clone()
            } else {
                manifest.name.clone()
            };
            scanned.entry(canonical).or_insert((owner, manifest));
        }
    }
    let mut repos = Vec::with_capacity(ws.repos.len());
    for (name, entry) in &ws.repos {
        let resolved = resolve_override_path(&root, entry)?;
        let exists = resolved.is_dir();
        let mut repo_name = None;
        if exists && resolved.join(MANIFEST_FILE).is_file() {
            let canonical = fs::canonicalize(&resolved)?;
            let manifest = load_required_file(&canonical.join(MANIFEST_FILE), parse_repo_manifest)?;
            if !manifest.name.is_empty() {
                repo_name = Some(manifest.name.clone());
            }
            let owner = repo_name.clone().unwrap_or_else(|| name.clone());
            scanned.entry(canonical).or_insert((owner, manifest));
        }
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

impl DefaultRepoResolver {
    /// Constructs a resolver backed by `git_cache`.
    pub fn new(git_cache: GitCache) -> Self {
        Self { git_cache }
    }

    /// Resolves `root_dir` and returns the exact manifest/config/lock paths inspected with their stamps.
    pub fn resolve_tracked(
        &self,
        root_dir: &Path,
        options: &ResolveOptions,
    ) -> Result<(RepoGraph, Vec<(PathBuf, Option<FileStamp>)>)> {
        let canonical_root = fs::canonicalize(root_dir)
            .with_context(|| format!("canonicalize repo root {}", root_dir.display()))?;
        let mut stamped = Vec::new();
        let mut root_manifest = load_optional_file_tracked(
            &canonical_root,
            MANIFEST_FILE,
            parse_repo_manifest,
            &mut stamped,
        )?;
        let (workspace_dir, workspace) = match canonical_root
            .parent()
            .and_then(|parent| find_workspace_manifest_tracked(parent, &mut stamped))
        {
            Some(dir) => {
                let manifest =
                    load_required_file(&dir.join(MANIFEST_FILE), parse_workspace_manifest)?;
                (dir, manifest)
            }
            None => (canonical_root.clone(), WorkspaceManifest::default()),
        };
        let local_cfg = load_optional_file_tracked(
            &canonical_root,
            LOCAL_CONFIG_FILE,
            parse_local_config,
            &mut stamped,
        )?;
        merge_local_config(&mut root_manifest, &local_cfg);
        let lock_file = load_optional_file_tracked(
            &canonical_root,
            LOCK_FILE_NAME,
            parse_lock_file,
            &mut stamped,
        )?;
        let branch_cell = OnceLock::new();
        if let Some(explicit) = &options.current_branch {
            let _ = branch_cell.set(Some(explicit.clone()));
        }
        let root_override_origins =
            collect_root_override_origins(&root_manifest, options, &local_cfg, &workspace)?;
        let mut ctx = ResolverState {
            git_cache: &self.git_cache,
            root_dir: canonical_root.clone(),
            workspace_dir,
            options,
            current_branch: branch_cell,
            workspace,
            local_cfg,
            lock_file,
            root_override_origins,
            repos: BTreeMap::new(),
            origin_to_id: BTreeMap::new(),
            allocated_ids: HashSet::from([RepoId::root()]),
            resolved_refs: BTreeMap::new(),
            active_stack: Vec::new(),
            stamped: &mut stamped,
        };
        let root_origin = canonical_origin_with_subdir(&canonical_root.to_string_lossy(), None)?;
        let root_scope = CheckoutScope {
            root_dir: canonical_root.clone(),
            is_remote: false,
        };
        ctx.resolve_entry(
            RepoId::root(),
            canonical_root,
            root_origin,
            None,
            root_manifest,
            &root_scope,
        )?;
        Ok((
            RepoGraph {
                root: RepoId::root(),
                repos: ctx.repos,
            },
            stamped,
        ))
    }
}

impl RepoResolver for DefaultRepoResolver {
    fn resolve(&self, root_dir: &Path, options: &ResolveOptions) -> Result<RepoGraph> {
        Ok(self.resolve_tracked(root_dir, options)?.0)
    }
}

struct ResolverState<'a> {
    git_cache: &'a GitCache,
    root_dir: PathBuf,
    workspace_dir: PathBuf,
    options: &'a ResolveOptions,
    current_branch: OnceLock<Option<String>>,
    workspace: WorkspaceManifest,
    local_cfg: LocalConfig,
    lock_file: LockFile,
    root_override_origins: BTreeMap<String, String>,
    repos: BTreeMap<RepoId, RepoEntry>,
    origin_to_id: BTreeMap<String, RepoId>,
    allocated_ids: HashSet<RepoId>,
    resolved_refs: BTreeMap<(String, String), String>,
    active_stack: Vec<String>,
    stamped: &'a mut Vec<(PathBuf, Option<FileStamp>)>,
}

struct CheckoutScope {
    root_dir: PathBuf,
    is_remote: bool,
}

enum DepResolution {
    Existing(RepoId),
    Fetched(Box<ResolvedDep>),
}

struct ResolvedDep {
    root_dir: PathBuf,
    origin: String,
    alias_origin: Option<String>,
    rev: Option<String>,
    manifest: RepoManifest,
    scope: CheckoutScope,
}

impl<'a> ResolverState<'a> {
    fn resolve_entry(
        &mut self,
        repo_id: RepoId,
        root_dir: PathBuf,
        canonical_origin: String,
        rev: Option<String>,
        manifest: RepoManifest,
        scope: &CheckoutScope,
    ) -> Result<()> {
        self.check_not_cyclic(&canonical_origin)?;
        self.active_stack.push(canonical_origin.clone());
        self.origin_to_id
            .insert(canonical_origin.clone(), repo_id.clone());
        let mut alias_map = BTreeMap::new();
        for (alias, dep_spec) in &manifest.deps {
            let dep_id = self.resolve_dependency(&repo_id, &root_dir, scope, alias, dep_spec)?;
            alias_map.insert(alias.clone(), dep_id);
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
        owner_id: &RepoId,
        owner_dir: &Path,
        owner_scope: &CheckoutScope,
        alias: &str,
        dep_spec: &DepSpec,
    ) -> Result<RepoId> {
        let resolved =
            match self.fetch_dependency(owner_id, owner_dir, owner_scope, alias, dep_spec)? {
                DepResolution::Existing(existing_id) => return Ok(existing_id),
                DepResolution::Fetched(dep) => *dep,
            };
        self.check_not_cyclic(&resolved.origin)?;
        if let Some(existing_id) = self.origin_to_id.get(&resolved.origin).cloned() {
            self.verify_unified_rev(&existing_id, &resolved)?;
            if let Some(alias_origin) = resolved.alias_origin {
                self.origin_to_id.insert(alias_origin, existing_id.clone());
            }
            return Ok(existing_id);
        }
        let repo_id = self.allocate_repo_id(alias, &resolved.manifest.name, &resolved.origin)?;
        // Reserve before recursing so same-named nested dependencies never collide.
        self.allocated_ids.insert(repo_id.clone());
        if let Some(alias_origin) = resolved.alias_origin {
            self.origin_to_id.insert(alias_origin, repo_id.clone());
        }
        self.resolve_entry(
            repo_id.clone(),
            resolved.root_dir,
            resolved.origin,
            resolved.rev,
            resolved.manifest,
            &resolved.scope,
        )?;
        Ok(repo_id)
    }

    fn fetch_dependency(
        &mut self,
        owner_id: &RepoId,
        owner_dir: &Path,
        owner_scope: &CheckoutScope,
        alias: &str,
        dep_spec: &DepSpec,
    ) -> Result<DepResolution> {
        if owner_id.is_root()
            && let Some(mut dep) = self.resolve_root_override(alias)?
        {
            dep.alias_origin = git_origin_of(dep_spec)?;
            return Ok(DepResolution::Fetched(Box::new(dep)));
        }
        match dep_spec {
            DepSpec::Path { path, subdir } => {
                let dep = load_scoped_path_dep(
                    owner_id,
                    owner_dir,
                    owner_scope,
                    path,
                    subdir.as_deref(),
                    self.stamped,
                )?;
                Ok(DepResolution::Fetched(Box::new(dep)))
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

    fn resolve_root_override(&mut self, alias: &str) -> Result<Option<ResolvedDep>> {
        if let Some(override_dir) = self.options.overrides.get(alias) {
            return load_local_dep(override_dir, None, self.stamped).map(Some);
        }
        if let Some(local_override) = self.local_cfg.repos.get(alias) {
            return load_path_override(&self.root_dir, local_override, self.stamped).map(Some);
        }
        if let Some(ws_override) = self.workspace.repos.get(alias) {
            return load_path_override(&self.workspace_dir, ws_override, self.stamped).map(Some);
        }
        Ok(None)
    }

    fn fetch_git_dep(
        &mut self,
        alias: &str,
        url: &str,
        pinned_rev: Option<&str>,
        branch: Option<&str>,
        branches: Option<&BranchPolicy>,
        subdir: Option<&str>,
    ) -> Result<DepResolution> {
        let base_origin = normalize_git_origin(url);
        let origin = canonical_origin_with_subdir(&base_origin, subdir)?;
        self.check_not_cyclic(&origin)?;
        if let Some(existing_id) = self.origin_to_id.get(&origin).cloned() {
            if let Some(pinned) = pinned_rev {
                self.verify_existing_rev(&existing_id, &origin, pinned)?;
            }
            return Ok(DepResolution::Existing(existing_id));
        }
        if let Some(root_alias) = self.root_override_origins.get(&origin).cloned()
            && let Some(mut dep) = self.resolve_root_override(&root_alias)?
        {
            dep.alias_origin = Some(origin);
            return Ok(DepResolution::Fetched(Box::new(dep)));
        }
        let selected_rev = self.select_git_rev(
            alias,
            url,
            &base_origin,
            pinned_rev,
            branch,
            branches,
            subdir,
        )?;
        let checkout_root =
            self.git_cache
                .checkout_rev(url, &selected_rev, self.options.offline)?;
        let canonical_checkout = fs::canonicalize(&checkout_root)
            .with_context(|| format!("canonicalize checkout {}", checkout_root.display()))?;
        let root_dir = apply_subdir(&canonical_checkout, subdir)?;
        let manifest = load_optional_file_tracked(
            &root_dir,
            MANIFEST_FILE,
            parse_repo_manifest,
            self.stamped,
        )?;
        Ok(DepResolution::Fetched(Box::new(ResolvedDep {
            root_dir,
            origin,
            alias_origin: None,
            rev: Some(selected_rev),
            manifest,
            scope: CheckoutScope {
                root_dir: canonical_checkout,
                is_remote: true,
            },
        })))
    }

    #[allow(clippy::too_many_arguments)]
    fn select_git_rev(
        &mut self,
        alias: &str,
        url: &str,
        base_origin: &str,
        pinned_rev: Option<&str>,
        branch: Option<&str>,
        branches: Option<&BranchPolicy>,
        subdir: Option<&str>,
    ) -> Result<String> {
        let locked = self.find_locked(base_origin, subdir)?;
        if self.options.locked {
            if let (Some(entry), Some(pinned)) = (locked, pinned_rev)
                && entry.rev != pinned
            {
                bail!(
                    "locked revision drift for '{alias}': {LOCK_FILE_NAME} has '{}', {MANIFEST_FILE} pins '{pinned}'",
                    entry.rev
                );
            }
            return locked
                .map(|entry| entry.rev.clone())
                .or_else(|| pinned_rev.map(ToString::to_string))
                .ok_or_else(|| {
                    anyhow!("dependency '{alias}' has no locked revision in locked mode")
                });
        }
        if let Some(rev) = pinned_rev {
            return Ok(rev.to_string());
        }
        if let Some(entry) = locked {
            return Ok(entry.rev.clone());
        }
        let candidates = self.branch_candidates(branch, branches)?;
        if candidates.is_empty() {
            bail!("dependency '{alias}' must specify 'rev', 'branch', 'branches', or a lock entry");
        }
        if !self.options.trusted_branch_fetch {
            bail!(
                "dependency '{alias}' tracks branch '{}' without a lock entry; pass trusted mode or pin 'rev'",
                candidates[0]
            );
        }
        self.resolve_branch_candidates(alias, url, base_origin, &candidates)
    }

    fn branch_candidates(
        &self,
        branch: Option<&str>,
        branches: Option<&BranchPolicy>,
    ) -> Result<Vec<String>> {
        if let Some(policy) = branches {
            let current = self
                .current_branch
                .get_or_init(|| current_branch(&self.root_dir))
                .as_deref();
            return policy.resolve_candidates(current);
        }
        Ok(branch
            .map(|name| vec![name.to_string()])
            .unwrap_or_default())
    }

    fn resolve_branch_candidates(
        &mut self,
        alias: &str,
        url: &str,
        base_origin: &str,
        candidates: &[String],
    ) -> Result<String> {
        for candidate in candidates {
            let cache_key = (base_origin.to_string(), candidate.clone());
            if let Some(cached) = self.resolved_refs.get(&cache_key) {
                return Ok(cached.clone());
            }
            if self.options.offline {
                bail!("cannot resolve remote branch '{candidate}' for '{alias}' in offline mode");
            }
            if let Some(sha) = self.git_cache.resolve_remote_ref(url, candidate)? {
                self.resolved_refs.insert(cache_key, sha.clone());
                return Ok(sha);
            }
        }
        bail!(
            "remote branch not found for '{alias}' in '{url}' (tried: {})",
            candidates.join(", ")
        )
    }

    fn find_locked(&self, base_origin: &str, subdir: Option<&str>) -> Result<Option<&LockedRepo>> {
        let norm_subdir = normalize_opt_subdir(subdir)?;
        for entry in &self.lock_file.repos {
            let entry_origin = normalize_git_origin(&entry.origin);
            let entry_subdir = normalize_opt_subdir(entry.subdir.as_deref())?;
            if entry_origin == base_origin && entry_subdir == norm_subdir {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    fn check_not_cyclic(&self, origin: &str) -> Result<()> {
        if self.active_stack.iter().any(|item| item == origin) {
            bail!(
                "repository dependency cycle detected: {}",
                format_cycle(&self.active_stack, &origin.to_string())
            );
        }
        Ok(())
    }

    fn verify_unified_rev(&self, existing_id: &RepoId, candidate: &ResolvedDep) -> Result<()> {
        let Some(new_rev) = &candidate.rev else {
            return Ok(());
        };
        self.verify_existing_rev(existing_id, &candidate.origin, new_rev)
    }

    fn verify_existing_rev(&self, existing_id: &RepoId, origin: &str, new_rev: &str) -> Result<()> {
        let Some(existing_rev) = self
            .repos
            .get(existing_id)
            .and_then(|entry| entry.rev.as_deref())
        else {
            return Ok(());
        };
        if existing_rev != new_rev {
            bail!("conflicting revisions for '{origin}': '{existing_rev}' vs '{new_rev}'");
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
        if !candidate.is_root() && !self.allocated_ids.contains(&candidate) {
            return Ok(candidate);
        }
        RepoId::parse(&format!("{preferred}-{}", short_hash(origin)))
    }
}

fn merge_local_config(manifest: &mut RepoManifest, local_cfg: &LocalConfig) {
    if let Some(remote_cache) = &local_cfg.remote_cache {
        manifest.remote_cache = Some(remote_cache.clone());
    }
    for (section, entries) in &local_cfg.config {
        let target = manifest.config.entry(section.clone()).or_default();
        for (key, value) in entries {
            target.insert(key.clone(), value.clone());
        }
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

fn git_origin_of(dep_spec: &DepSpec) -> Result<Option<String>> {
    match dep_spec {
        DepSpec::Git { url, subdir, .. } => {
            Ok(Some(canonical_origin_with_subdir(url, subdir.as_deref())?))
        }
        DepSpec::Path { .. } => Ok(None),
    }
}

fn load_scoped_path_dep(
    owner_id: &RepoId,
    owner_dir: &Path,
    owner_scope: &CheckoutScope,
    raw_path: &str,
    subdir: Option<&str>,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<ResolvedDep> {
    if !owner_scope.is_remote {
        return load_local_dep(&resolve_relative_dir(owner_dir, raw_path), subdir, stamped);
    }
    let joined = resolve_within_root(owner_id, &owner_scope.root_dir, owner_dir, raw_path)?;
    let canonical = fs::canonicalize(&joined)
        .with_context(|| format!("canonicalize dependency dir {}", joined.display()))?;
    if !canonical.starts_with(&owner_scope.root_dir) {
        bail!("remote repository '{owner_id}' path dependency '{raw_path}' escapes checkout root");
    }
    finish_local_dep(
        canonical,
        subdir,
        CheckoutScope {
            root_dir: owner_scope.root_dir.clone(),
            is_remote: true,
        },
        stamped,
    )
}

fn resolve_within_root(
    owner_id: &RepoId,
    checkout_root: &Path,
    owner_dir: &Path,
    raw_path: &str,
) -> Result<PathBuf> {
    if Path::new(raw_path).is_absolute() {
        bail!("remote repository '{owner_id}' cannot declare absolute path dep '{raw_path}'");
    }
    let rel_owner = owner_dir
        .strip_prefix(checkout_root)
        .with_context(|| format!("owner dir {} outside checkout root", owner_dir.display()))?;
    let mut parts: Vec<_> = rel_owner
        .components()
        .filter_map(|comp| match comp {
            Component::Normal(seg) => Some(seg.to_os_string()),
            _ => None,
        })
        .collect();
    for component in Path::new(raw_path).components() {
        match component {
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir if parts.pop().is_some() => {}
            _ => bail!(
                "remote repository '{owner_id}' path dependency '{raw_path}' escapes checkout root"
            ),
        }
    }
    Ok(parts
        .into_iter()
        .fold(checkout_root.to_path_buf(), |acc, seg| acc.join(seg)))
}

fn load_local_dep(
    base_dir: &Path,
    subdir: Option<&str>,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<ResolvedDep> {
    let canonical = fs::canonicalize(base_dir)
        .with_context(|| format!("canonicalize dependency dir {}", base_dir.display()))?;
    let scope = CheckoutScope {
        root_dir: canonical.clone(),
        is_remote: false,
    };
    finish_local_dep(canonical, subdir, scope, stamped)
}

fn finish_local_dep(
    canonical: PathBuf,
    subdir: Option<&str>,
    mut scope: CheckoutScope,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<ResolvedDep> {
    if !canonical.is_dir() {
        bail!(
            "dependency path is not a directory: {}",
            canonical.display()
        );
    }
    let root_dir = apply_subdir(&canonical, subdir)?;
    if !scope.is_remote {
        scope.root_dir = root_dir.clone();
    }
    let origin = canonical_origin_with_subdir(&root_dir.to_string_lossy(), None)?;
    let manifest =
        load_optional_file_tracked(&root_dir, MANIFEST_FILE, parse_repo_manifest, stamped)?;
    Ok(ResolvedDep {
        root_dir,
        origin,
        alias_origin: None,
        rev: None,
        manifest,
        scope,
    })
}

fn load_path_override(
    owner_dir: &Path,
    entry: &PathOverride,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<ResolvedDep> {
    let resolved = resolve_relative_dir(owner_dir, &entry.path);
    load_local_dep(&resolved, entry.subdir.as_deref(), stamped)
}

fn resolve_relative_dir(base_dir: &Path, raw_path: &str) -> PathBuf {
    let candidate = Path::new(raw_path);
    if candidate.is_absolute() {
        return candidate.to_path_buf();
    }
    base_dir.join(candidate)
}

fn apply_subdir(base_dir: &Path, subdir: Option<&str>) -> Result<PathBuf> {
    let Some(raw) = subdir else {
        return Ok(base_dir.to_path_buf());
    };
    let norm = normalize_rel_path(raw)?;
    let joined = check_no_symlinks(base_dir, &norm)?;
    if !joined.is_dir() {
        bail!("repository subdir is not a directory: {}", joined.display());
    }
    Ok(joined)
}

fn normalize_opt_subdir(subdir: Option<&str>) -> Result<Option<String>> {
    subdir.map(normalize_rel_path).transpose()
}

fn canonical_origin_with_subdir(origin: &str, subdir: Option<&str>) -> Result<String> {
    let norm_origin = normalize_git_origin(origin);
    let Some(raw_subdir) = subdir else {
        return Ok(norm_origin);
    };
    Ok(format!("{norm_origin}#{}", normalize_rel_path(raw_subdir)?))
}

fn collect_root_override_origins(
    root_manifest: &RepoManifest,
    options: &ResolveOptions,
    local_cfg: &LocalConfig,
    workspace: &WorkspaceManifest,
) -> Result<BTreeMap<String, String>> {
    let mut origins = BTreeMap::new();
    for (alias, dep_spec) in &root_manifest.deps {
        let has_override = options.overrides.contains_key(alias)
            || local_cfg.repos.contains_key(alias)
            || workspace.repos.contains_key(alias);
        if has_override && let Some(origin) = git_origin_of(dep_spec)? {
            origins.entry(origin).or_insert_with(|| alias.clone());
        }
    }
    Ok(origins)
}

fn collect_pin_conflicts(
    scanned: &BTreeMap<PathBuf, (String, RepoManifest)>,
) -> Result<Vec<DepConflict>> {
    let mut pins_by_origin: BTreeMap<String, Vec<ConflictPin>> = BTreeMap::new();
    for (owner, manifest) in scanned.values() {
        for (dep_name, spec) in &manifest.deps {
            if let DepSpec::Git {
                url,
                rev: Some(rev),
                subdir,
                ..
            } = spec
            {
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
    }
    let mut conflicts = Vec::new();
    for (canonical_origin, mut pins) in pins_by_origin {
        let distinct_revs: BTreeSet<&str> = pins.iter().map(|pin| pin.rev.as_str()).collect();
        if distinct_revs.len() > 1 {
            pins.sort_by(|left, right| {
                (&left.owner, &left.dep_name, &left.rev).cmp(&(
                    &right.owner,
                    &right.dep_name,
                    &right.rev,
                ))
            });
            conflicts.push(DepConflict {
                canonical_origin,
                pins,
            });
        }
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

fn load_required_file<T>(path: &Path, parse: fn(&str) -> Result<T>) -> Result<T> {
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse(&content).with_context(|| format!("parse {}", path.display()))
}

fn load_optional_file_tracked<T: Default>(
    dir: &Path,
    filename: &str,
    parse: fn(&str) -> Result<T>,
    stamped: &mut Vec<(PathBuf, Option<FileStamp>)>,
) -> Result<T> {
    let path = dir.join(filename);
    let stamp = FileStamp::from_path(&path);
    let exists = stamp.is_some() && path.is_file();
    stamped.push((path.clone(), stamp));
    if !exists {
        return Ok(T::default());
    }
    load_required_file(&path, parse)
}

#[cfg(test)]
#[path = "../../tests/unit_repo.rs"]
mod tests;
