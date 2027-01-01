use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::fs::Metadata;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::fs_util::FileStamp;
use crate::fs_util::canonicalize_clean;
use crate::fs_util::check_no_symlinks;
use crate::fs_util::short_hash;
use crate::model::MANIFEST_FILE;
use crate::model::ResolvedStorageConfig;
use crate::model::UiMode;
use crate::model::format_cycle;
use crate::model::label::RepoId;
use crate::model::label::normalize_rel_path;
use crate::repo::RefreshDeps;
use crate::repo::RepoEntry;
use crate::repo::RepoGraph;
use crate::repo::RepoResolver;
use crate::repo::ResolveOptions;
use crate::repo::canonical_origin_with_subdir;
use crate::repo::find_workspace_manifest_tracked;
use crate::repo::git_fetch::GitCache;
use crate::repo::git_fetch::current_branch;
use crate::repo::git_fetch::normalize_git_origin;
use crate::repo::load_required_file;
use crate::repo::manifest::BranchPolicy;
use crate::repo::manifest::DepSpec;
use crate::repo::manifest::InstallConfig;
use crate::repo::manifest::LOCAL_CONFIG_FILE;
use crate::repo::manifest::LOCK_FILE_NAME;
use crate::repo::manifest::LocalConfig;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::PathOverride;
use crate::repo::manifest::RepoManifest;
use crate::repo::manifest::WorkspaceManifest;
use crate::repo::manifest::parse_local_config;
use crate::repo::manifest::parse_lock_file;
use crate::repo::manifest::parse_repo_manifest;
use crate::repo::manifest::parse_user_config;
use crate::repo::resolve_relative_dir;

/// Resolves effective `storage(...)` settings layering `WELD`, optional `config.weld`, and `.weld.local`.
pub fn load_effective_storage_config(
    repo_root: &Path,
    user_config_path: Option<&Path>,
) -> Result<ResolvedStorageConfig> {
    Ok(
        load_effective_manifest(Some(repo_root), user_config_path, None)?
            .0
            .storage
            .resolve(),
    )
}

/// Resolves effective `ui(mode = ...)` layering `WELD`, optional `config.weld`, and `.weld.local`.
pub fn load_effective_ui_mode(
    repo_root: Option<&Path>,
    user_config_path: Option<&Path>,
) -> Result<Option<UiMode>> {
    Ok(load_effective_manifest(repo_root, user_config_path, None)?
        .0
        .ui)
}

/// Resolves effective `install(bin_dir = ...)` layering optional `config.weld` and `.weld.local`.
pub fn load_effective_install_config(
    repo_root: Option<&Path>,
    user_config_path: Option<&Path>,
) -> Result<InstallConfig> {
    let mut effective = match user_config_path {
        Some(path) => load_optional_path(path, parse_user_config, None)?.install,
        None => InstallConfig::default(),
    };
    if let Some(root) = repo_root {
        let local = load_optional_path(&root.join(LOCAL_CONFIG_FILE), parse_local_config, None)?;
        if local.install.bin_dir.is_some() {
            effective.bin_dir = local.install.bin_dir;
        }
    }
    Ok(effective)
}

/// Default filesystem + Git repository resolver implementing diamond unification and overrides.
#[derive(Debug, Clone)]
pub struct DefaultRepoResolver {
    pub git_cache: GitCache,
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
        let canonical_root = canonicalize_clean(root_dir)
            .with_context(|| format!("canonicalize repo root {}", root_dir.display()))?;
        let mut stamped = Vec::new();
        let (root_manifest, local_cfg) = load_effective_manifest(
            Some(&canonical_root),
            options.user_config_path.as_deref(),
            Some(&mut stamped),
        )?;
        let workspace_opt = match canonical_root.parent() {
            Some(parent) => find_workspace_manifest_tracked(parent, &mut stamped)?,
            None => None,
        };
        let (workspace_dir, workspace) =
            workspace_opt.unwrap_or_else(|| (canonical_root.clone(), WorkspaceManifest::default()));
        let lock_file = load_optional_path(
            &canonical_root.join(LOCK_FILE_NAME),
            parse_lock_file,
            Some(&mut stamped),
        )?;
        let locked_revs = build_locked_revs(&lock_file)?;
        let refresh_origins =
            collect_refresh_origins(&root_manifest, &lock_file, &options.refresh_deps)?;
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
            locked_revs,
            refresh_origins,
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

fn load_effective_manifest(
    repo_root: Option<&Path>,
    user_config_path: Option<&Path>,
    mut stamped: Option<&mut Vec<(PathBuf, Option<FileStamp>)>>,
) -> Result<(RepoManifest, LocalConfig)> {
    let mut manifest = match repo_root {
        Some(root) => load_optional_path(
            &root.join(MANIFEST_FILE),
            parse_repo_manifest,
            stamped.as_deref_mut(),
        )?,
        None => RepoManifest::default(),
    };
    if let Some(path) = user_config_path {
        merge_local_config(
            &mut manifest,
            &load_optional_path(path, parse_user_config, stamped.as_deref_mut())?,
        );
    }
    let local_cfg = match repo_root {
        Some(root) => {
            let cfg = load_optional_path(
                &root.join(LOCAL_CONFIG_FILE),
                parse_local_config,
                stamped.as_deref_mut(),
            )?;
            merge_local_config(&mut manifest, &cfg);
            cfg
        }
        None => LocalConfig::default(),
    };
    Ok((manifest, local_cfg))
}

struct ResolverState<'a> {
    git_cache: &'a GitCache,
    root_dir: PathBuf,
    workspace_dir: PathBuf,
    options: &'a ResolveOptions,
    current_branch: OnceLock<Option<String>>,
    workspace: WorkspaceManifest,
    local_cfg: LocalConfig,
    locked_revs: BTreeMap<(String, Option<String>), String>,
    refresh_origins: HashSet<(String, Option<String>)>,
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

impl ResolverState<'_> {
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
            self.check_existing_not_active(&existing_id, &resolved.origin)?;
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
            && let Some(resolution) = self.resolve_root_override(alias, git_origin_of(dep_spec)?)?
        {
            return Ok(resolution);
        }
        match dep_spec {
            DepSpec::Path { path, subdir } => {
                self.load_scoped_path_dep(owner_id, owner_dir, owner_scope, path, subdir.as_deref())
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

    fn resolve_root_override(
        &mut self,
        alias: &str,
        alias_origin: Option<String>,
    ) -> Result<Option<DepResolution>> {
        if let Some(override_dir) = self.options.overrides.get(alias).cloned() {
            return self
                .load_local_dep(&override_dir, None, alias_origin)
                .map(Some);
        }
        if let Some(local_override) = self.local_cfg.repos.get(alias).cloned() {
            let root_dir = self.root_dir.clone();
            return self
                .load_path_override(&root_dir, &local_override, alias_origin)
                .map(Some);
        }
        if let Some(ws_override) = self.workspace.repos.get(alias).cloned() {
            let workspace_dir = self.workspace_dir.clone();
            return self
                .load_path_override(&workspace_dir, &ws_override, alias_origin)
                .map(Some);
        }
        Ok(None)
    }

    fn load_scoped_path_dep(
        &mut self,
        owner_id: &RepoId,
        owner_dir: &Path,
        owner_scope: &CheckoutScope,
        raw_path: &str,
        subdir: Option<&str>,
    ) -> Result<DepResolution> {
        if !owner_scope.is_remote {
            return self.load_local_dep(&resolve_relative_dir(owner_dir, raw_path), subdir, None);
        }
        let joined = resolve_within_root(owner_id, &owner_scope.root_dir, owner_dir, raw_path)?;
        let canonical = canonicalize_clean(&joined)
            .with_context(|| format!("canonicalize dependency dir {}", joined.display()))?;
        if !canonical.starts_with(&owner_scope.root_dir) {
            bail!(
                "remote repository '{owner_id}' path dependency '{raw_path}' escapes checkout root"
            );
        }
        self.finish_local_dep(
            canonical,
            subdir,
            CheckoutScope {
                root_dir: owner_scope.root_dir.clone(),
                is_remote: true,
            },
            None,
        )
    }

    fn load_path_override(
        &mut self,
        owner_dir: &Path,
        entry: &PathOverride,
        alias_origin: Option<String>,
    ) -> Result<DepResolution> {
        self.load_local_dep(
            &resolve_relative_dir(owner_dir, &entry.path),
            entry.subdir.as_deref(),
            alias_origin,
        )
    }

    fn load_local_dep(
        &mut self,
        base_dir: &Path,
        subdir: Option<&str>,
        alias_origin: Option<String>,
    ) -> Result<DepResolution> {
        let canonical = canonicalize_clean(base_dir)
            .with_context(|| format!("canonicalize dependency dir {}", base_dir.display()))?;
        let scope = CheckoutScope {
            root_dir: canonical.clone(),
            is_remote: false,
        };
        self.finish_local_dep(canonical, subdir, scope, alias_origin)
    }

    fn finish_local_dep(
        &mut self,
        canonical: PathBuf,
        subdir: Option<&str>,
        mut scope: CheckoutScope,
        alias_origin: Option<String>,
    ) -> Result<DepResolution> {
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
        self.check_not_cyclic(&origin)?;
        if let Some(existing_id) = self.origin_to_id.get(&origin).cloned() {
            self.check_existing_not_active(&existing_id, &origin)?;
            if let Some(alias) = alias_origin {
                self.origin_to_id.insert(alias, existing_id.clone());
            }
            return Ok(DepResolution::Existing(existing_id));
        }
        let manifest = load_optional_path(
            &root_dir.join(MANIFEST_FILE),
            parse_repo_manifest,
            Some(self.stamped),
        )?;
        Ok(DepResolution::Fetched(Box::new(ResolvedDep {
            root_dir,
            origin,
            alias_origin,
            rev: None,
            manifest,
            scope,
        })))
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
            self.check_existing_not_active(&existing_id, &origin)?;
            if let Some(pinned) = pinned_rev {
                self.verify_existing_rev(&existing_id, &origin, pinned)?;
            }
            return Ok(DepResolution::Existing(existing_id));
        }
        if let Some(root_alias) = self.root_override_origins.get(&origin).cloned()
            && let Some(resolution) =
                self.resolve_root_override(&root_alias, Some(origin.clone()))?
        {
            return Ok(resolution);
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
        let canonical_checkout = canonicalize_clean(&checkout_root)
            .with_context(|| format!("canonicalize checkout {}", checkout_root.display()))?;
        let root_dir = apply_subdir(&canonical_checkout, subdir)?;
        let manifest = load_optional_path(
            &root_dir.join(MANIFEST_FILE),
            parse_repo_manifest,
            Some(self.stamped),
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
            if let (Some(locked_rev), Some(pinned)) = (locked, pinned_rev)
                && locked_rev != pinned
            {
                bail!(
                    "locked revision drift for '{alias}': {LOCK_FILE_NAME} has '{locked_rev}', {MANIFEST_FILE} pins '{pinned}'"
                );
            }
            return locked
                .map(ToString::to_string)
                .or_else(|| pinned_rev.map(ToString::to_string))
                .ok_or_else(|| {
                    anyhow!("dependency '{alias}' has no locked revision in locked mode")
                });
        }
        if let Some(rev) = pinned_rev {
            return Ok(rev.to_string());
        }
        let should_refresh = matches!(self.options.refresh_deps, RefreshDeps::All)
            || self
                .refresh_origins
                .contains(&(base_origin.to_string(), normalize_opt_subdir(subdir)?));
        let refresh_branch = should_refresh && (branch.is_some() || branches.is_some());
        if !refresh_branch && let Some(locked_rev) = locked {
            return Ok(locked_rev.to_string());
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

    fn find_locked(&self, base_origin: &str, subdir: Option<&str>) -> Result<Option<&str>> {
        let key = (base_origin.to_string(), normalize_opt_subdir(subdir)?);
        Ok(self.locked_revs.get(&key).map(String::as_str))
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

    fn check_existing_not_active(&self, existing_id: &RepoId, origin: &str) -> Result<()> {
        // `origin_to_id` may contain a root override's Git alias before `resolve_entry` finishes.
        if !self.repos.contains_key(existing_id) {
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
    if let Some(persistence) = local_cfg.persistence {
        manifest.persistence = Some(persistence);
    }
    if let Some(watcher) = local_cfg.watcher {
        manifest.watcher = Some(watcher);
    }
    manifest.storage.merge(&local_cfg.storage);
    if let Some(sandbox) = local_cfg.sandbox {
        manifest.sandbox = Some(sandbox);
    }
    if let Some(build_materialize) = local_cfg.build_materialize {
        manifest.build_materialize = Some(build_materialize);
    }
    if let Some(ui) = local_cfg.ui {
        manifest.ui = Some(ui);
    }
    for (section, entries) in &local_cfg.config {
        let target = manifest.config.entry(section.clone()).or_default();
        for (key, value) in entries {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn git_origin_of(dep_spec: &DepSpec) -> Result<Option<String>> {
    match dep_spec {
        DepSpec::Git { url, subdir, .. } => {
            Ok(Some(canonical_origin_with_subdir(url, subdir.as_deref())?))
        }
        DepSpec::Path { .. } => Ok(None),
    }
}

pub(crate) fn build_locked_revs(
    lock_file: &LockFile,
) -> Result<BTreeMap<(String, Option<String>), String>> {
    let mut locked_revs = BTreeMap::new();
    for entry in &lock_file.repos {
        let key = (
            normalize_git_origin(&entry.origin),
            normalize_opt_subdir(entry.subdir.as_deref())?,
        );
        locked_revs.entry(key).or_insert_with(|| entry.rev.clone());
    }
    Ok(locked_revs)
}

fn collect_refresh_origins(
    root_manifest: &RepoManifest,
    lock_file: &LockFile,
    refresh_deps: &RefreshDeps,
) -> Result<HashSet<(String, Option<String>)>> {
    let RefreshDeps::Only(selected) = refresh_deps else {
        return Ok(HashSet::new());
    };
    let mut origins = HashSet::new();
    for (alias, dep_spec) in &root_manifest.deps {
        if selected.contains(alias)
            && let DepSpec::Git { url, subdir, .. } = dep_spec
        {
            origins.insert((
                normalize_git_origin(url),
                normalize_opt_subdir(subdir.as_deref())?,
            ));
        }
    }
    for entry in &lock_file.repos {
        if selected.contains(&entry.name) {
            origins.insert((
                normalize_git_origin(&entry.origin),
                normalize_opt_subdir(entry.subdir.as_deref())?,
            ));
        }
    }
    Ok(origins)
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

pub(crate) fn apply_subdir(base_dir: &Path, subdir: Option<&str>) -> Result<PathBuf> {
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

fn load_optional_path<T: Default>(
    path: &Path,
    parse: fn(&str) -> Result<T>,
    stamped: Option<&mut Vec<(PathBuf, Option<FileStamp>)>>,
) -> Result<T> {
    let exists = match stamped {
        Some(out) => {
            let meta = fs::metadata(path).ok();
            let is_file = meta.as_ref().is_some_and(Metadata::is_file);
            out.push((path.to_path_buf(), meta.as_ref().map(FileStamp::from_meta)));
            is_file
        }
        None => path.is_file(),
    };
    if !exists {
        return Ok(T::default());
    }
    load_required_file(path, parse)
}
