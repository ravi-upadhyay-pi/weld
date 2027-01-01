use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;

use crate::model::PersistencePolicy;
use crate::model::SandboxMode;
use crate::model::StorageConfig;
use crate::model::UiMode;
use crate::model::WatcherMode;
use crate::model::parse_persistence_policy;
use crate::model::parse_sandbox_mode;
use crate::model::parse_ui_mode;
use crate::model::parse_watcher_mode;
use crate::starlark::impl_simple_alloc;

pub const LOCK_VERSION: u32 = 1;
pub use crate::model::MANIFEST_FILE;
pub const LOCAL_CONFIG_FILE: &str = ".weld.local";
pub const USER_CONFIG_FILE: &str = "config.weld";
pub const LOCK_FILE_NAME: &str = "WELD.lock";

/// Result of evaluating a unified `WELD` manifest file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedManifest {
    Empty,
    Repo(RepoManifest),
    Workspace(WorkspaceManifest),
}

/// Parsed repository `WELD` manifest describing identity, deps, toolchains, and config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoManifest {
    pub name: String,
    pub deps: BTreeMap<String, DepSpec>,
    pub toolchains: Vec<String>,
    pub config: BTreeMap<String, BTreeMap<String, String>>,
    pub remote_cache: Option<RemoteCacheConfig>,
    pub persistence: Option<PersistencePolicy>,
    pub watcher: Option<WatcherMode>,
    pub storage: StorageConfig,
    pub sandbox: Option<SandboxMode>,
    pub build_materialize: Option<bool>,
    pub ui: Option<UiMode>,
}

/// Dependency declaration added via `git_dep(...)` or `local_dep(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepSpec {
    Git {
        url: String,
        rev: Option<String>,
        branch: Option<String>,
        branches: Option<BranchPolicy>,
        subdir: Option<String>,
    },
    Path {
        path: String,
        subdir: Option<String>,
    },
}

/// Declarative branch selection policy (`branches = { "pr": "target", "*": "*", "default": "main" }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchPolicy {
    pub rules: BTreeMap<String, String>,
    pub default: Option<String>,
}

/// Remote cache endpoint configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCacheConfig {
    pub address: String,
    pub upload: bool,
    pub tls: bool,
}

/// Local path override entry used in workspace `WELD` manifests and `.weld.local`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathOverride {
    pub path: String,
    pub subdir: Option<String>,
}

/// Parsed enclosing workspace `WELD` manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceManifest {
    pub members: Vec<String>,
    pub repos: BTreeMap<String, PathOverride>,
}

/// Single locked external repository entry persisted in `WELD.lock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedRepo {
    pub name: String,
    pub origin: String,
    pub subdir: Option<String>,
    pub rev: String,
}

/// Parsed JSON `WELD.lock` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockFile {
    pub version: u32,
    pub repos: Vec<LockedRepo>,
}

impl Default for LockFile {
    fn default() -> Self {
        Self {
            version: LOCK_VERSION,
            repos: Vec::new(),
        }
    }
}

/// Parsed optional gitignored `.weld.local` or user `config.weld`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalConfig {
    pub repos: BTreeMap<String, PathOverride>,
    pub remote_cache: Option<RemoteCacheConfig>,
    pub config: BTreeMap<String, BTreeMap<String, String>>,
    pub persistence: Option<PersistencePolicy>,
    pub watcher: Option<WatcherMode>,
    pub storage: StorageConfig,
    pub sandbox: Option<SandboxMode>,
    pub build_materialize: Option<bool>,
    pub ui: Option<UiMode>,
}

impl BranchPolicy {
    /// Resolves ordered remote branch candidates for `current_branch`.
    /// Exact mappings emit a single branch with no fallback; wildcard rules may fall back to `default`.
    pub fn resolve_candidates(&self, current_branch: Option<&str>) -> Result<Vec<String>> {
        if let Some(branch) = current_branch {
            if let Some(mapped) = self.rules.get(branch) {
                return Ok(vec![expand_branch_target(mapped, branch)]);
            }
            if let Some(wildcard) = self.rules.get("*") {
                let mut candidates = vec![expand_branch_target(wildcard, branch)];
                if let Some(default) = &self.default
                    && default != &candidates[0]
                {
                    candidates.push(default.clone());
                }
                return Ok(candidates);
            }
        }
        self.default
            .clone()
            .map(|default| vec![default])
            .ok_or_else(|| anyhow!("no branch policy rule matches {:?}", current_branch))
    }
}

/// Parses a unified declarative Starlark `WELD` document as a repo or workspace manifest.
pub fn parse_manifest(input: &str) -> Result<ParsedManifest> {
    let state = ManifestEvalState::default();
    eval_manifest(MANIFEST_FILE, input, manifest_globals(), &state)?;
    let has_repo = *state.has_repo_decls.borrow();
    let has_workspace = *state.has_workspace_decls.borrow();
    if has_repo && has_workspace {
        bail!(
            "{MANIFEST_FILE} cannot mix repository declarations (repo/git_dep/local_dep) with workspace declarations (workspace/local_repo)"
        );
    }
    if has_repo {
        return Ok(ParsedManifest::Repo(state.manifest.into_inner()));
    }
    if has_workspace {
        return Ok(ParsedManifest::Workspace(state.workspace.into_inner()));
    }
    Ok(ParsedManifest::Empty)
}

fn manifest_globals() -> &'static Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS.get_or_init(|| {
        GlobalsBuilder::standard()
            .with(register_manifest_globals)
            .build()
    })
}

fn local_globals() -> &'static Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS.get_or_init(|| {
        GlobalsBuilder::standard()
            .with(register_local_globals)
            .build()
    })
}

/// Parses a repository `WELD` manifest, rejecting workspace-only manifests.
pub fn parse_repo_manifest(input: &str) -> Result<RepoManifest> {
    match parse_manifest(input)? {
        ParsedManifest::Repo(manifest) => Ok(manifest),
        ParsedManifest::Empty => Ok(RepoManifest::default()),
        ParsedManifest::Workspace(_) => {
            bail!("{MANIFEST_FILE} defines a workspace manifest, not a repository manifest")
        }
    }
}

/// Parses an enclosing workspace `WELD` manifest, rejecting repository manifests.
pub fn parse_workspace_manifest(input: &str) -> Result<WorkspaceManifest> {
    match parse_manifest(input)? {
        ParsedManifest::Workspace(manifest) => Ok(manifest),
        ParsedManifest::Empty => Ok(WorkspaceManifest::default()),
        ParsedManifest::Repo(_) => {
            bail!("{MANIFEST_FILE} defines a repository manifest, not a workspace manifest")
        }
    }
}

/// Parses a declarative Starlark `.weld.local` document.
pub fn parse_local_config(input: &str) -> Result<LocalConfig> {
    let state = LocalEvalState::for_local();
    eval_manifest(LOCAL_CONFIG_FILE, input, local_globals(), &state)?;
    Ok(state.config.into_inner())
}

/// Parses a declarative Starlark user `config.weld` document (disallows `local_repo()`).
pub fn parse_user_config(input: &str) -> Result<LocalConfig> {
    let state = LocalEvalState::for_user();
    eval_manifest(USER_CONFIG_FILE, input, local_globals(), &state)?;
    Ok(state.config.into_inner())
}

/// Resolves the global user configuration path (`WELD_CONFIG`, XDG, `HOME`, `APPDATA`, or `USERPROFILE`).
pub fn user_config_path() -> Option<PathBuf> {
    user_config_path_from(&|name| env::var_os(name))
}

pub(super) fn user_config_path_from(
    env_lookup: &impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    if let Some(raw) = env_lookup("WELD_CONFIG") {
        if raw.is_empty() {
            return None;
        }
        return Some(PathBuf::from(raw));
    }
    if let Some(xdg) = non_empty_os(env_lookup, "XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("weld").join(USER_CONFIG_FILE));
    }
    if let Some(home) = non_empty_os(env_lookup, "HOME") {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("weld")
                .join(USER_CONFIG_FILE),
        );
    }
    if let Some(appdata) = non_empty_os(env_lookup, "APPDATA") {
        return Some(PathBuf::from(appdata).join("weld").join(USER_CONFIG_FILE));
    }
    non_empty_os(env_lookup, "USERPROFILE").map(|profile| {
        PathBuf::from(profile)
            .join(".config")
            .join("weld")
            .join(USER_CONFIG_FILE)
    })
}

/// Parses a JSON `WELD.lock` document, rejecting unknown fields and unsupported versions.
pub fn parse_lock_file(input: &str) -> Result<LockFile> {
    if input.trim().is_empty() {
        return Ok(LockFile::default());
    }
    let lock: LockFile =
        serde_json::from_str(input).map_err(|err| anyhow!("invalid {LOCK_FILE_NAME}: {err}"))?;
    if lock.version != LOCK_VERSION {
        bail!(
            "unsupported {LOCK_FILE_NAME} version {} (expected {LOCK_VERSION})",
            lock.version
        );
    }
    Ok(lock)
}

/// Serializes a `LockFile` deterministically as pretty-printed JSON sorted by `(name, origin, subdir)`.
pub fn format_lock_file(lock: &LockFile) -> String {
    let mut repos = lock.repos.clone();
    repos.sort_by(|left, right| {
        (&left.name, &left.origin, &left.subdir).cmp(&(&right.name, &right.origin, &right.subdir))
    });
    let normalized = LockFile {
        version: LOCK_VERSION,
        repos,
    };
    let mut out = serde_json::to_string_pretty(&normalized).expect("lock file serializes to JSON");
    out.push('\n');
    out
}

/// Starlark value returned by `cache(...)` inside `WELD`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
struct RemoteCacheValue {
    config: RemoteCacheConfig,
}

impl Display for RemoteCacheValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "cache({})", self.config.address)
    }
}

#[starlark_value(type = "remote_cache")]
impl<'v> StarlarkValue<'v> for RemoteCacheValue {}

impl_simple_alloc!(RemoteCacheValue);

#[derive(Default, ProvidesStaticType)]
struct ManifestEvalState {
    repo_called: RefCell<bool>,
    has_repo_decls: RefCell<bool>,
    workspace_called: RefCell<bool>,
    has_workspace_decls: RefCell<bool>,
    manifest: RefCell<RepoManifest>,
    workspace: RefCell<WorkspaceManifest>,
}

#[derive(ProvidesStaticType)]
struct LocalEvalState {
    filename: &'static str,
    allow_local_repo: bool,
    cache_called: RefCell<bool>,
    config: RefCell<LocalConfig>,
}

impl LocalEvalState {
    fn for_local() -> Self {
        Self {
            filename: LOCAL_CONFIG_FILE,
            allow_local_repo: true,
            cache_called: RefCell::new(false),
            config: RefCell::new(LocalConfig::default()),
        }
    }

    fn for_user() -> Self {
        Self {
            filename: USER_CONFIG_FILE,
            allow_local_repo: false,
            cache_called: RefCell::new(false),
            config: RefCell::new(LocalConfig::default()),
        }
    }
}

fn manifest_dialect() -> Dialect {
    Dialect {
        enable_def: false,
        enable_lambda: false,
        enable_load: false,
        enable_load_reexport: false,
        enable_top_level_stmt: false,
        enable_keyword_only_arguments: true,
        enable_f_strings: false,
        ..Dialect::Standard
    }
}

fn eval_manifest<'a, S: ProvidesStaticType<'a> + 'a>(
    filename: &str,
    input: &str,
    globals: &Globals,
    state: &'a S,
) -> Result<()> {
    let ast = AstModule::parse(filename, input.to_string(), &manifest_dialect())
        .map_err(|err| anyhow!("{err}"))?;
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(state);
        eval.eval_module(ast, globals)
            .map_err(|err| anyhow!("{err}"))?;
        Ok(())
    })
}

fn require_state<'v, 'a, 'e, S: ProvidesStaticType<'e> + 'e>(
    eval: &Evaluator<'v, 'a, 'e>,
) -> starlark::Result<&'a S> {
    eval.extra
        .and_then(|extra| extra.downcast_ref::<S>())
        .ok_or_else(|| starlark::Error::new_other(anyhow!("missing manifest evaluator state")))
}

#[starlark_module]
fn register_manifest_globals(builder: &mut GlobalsBuilder) {
    fn cache(
        address: &str,
        #[starlark(default = false)] upload: bool,
        #[starlark(default = NoneOr::None)] tls: NoneOr<bool>,
    ) -> starlark::Result<RemoteCacheValue> {
        Ok(RemoteCacheValue {
            config: build_remote_cache(address, upload, tls).map_err(starlark::Error::new_other)?,
        })
    }

    fn repo<'v>(
        #[starlark(default = "")] name: &str,
        #[starlark(default = NoneOr::None)] toolchains: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] config: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] remote_cache: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        if *state.repo_called.borrow() {
            return Err(starlark::Error::new_other(anyhow!(
                "repo() may only be called once in {MANIFEST_FILE}"
            )));
        }
        let parsed_toolchains =
            unpack_opt_string_list(toolchains, "toolchains").map_err(starlark::Error::new_other)?;
        let parsed_config = match config {
            NoneOr::None => BTreeMap::new(),
            NoneOr::Other(val) => unpack_config_dict(val).map_err(starlark::Error::new_other)?,
        };
        let parsed_cache = match remote_cache {
            NoneOr::None => None,
            NoneOr::Other(val) => Some(
                val.downcast_ref::<RemoteCacheValue>()
                    .map(|entry| entry.config.clone())
                    .ok_or_else(|| {
                        starlark::Error::new_other(anyhow!(
                            "remote_cache must be created by cache()"
                        ))
                    })?,
            ),
        };
        *state.repo_called.borrow_mut() = true;
        *state.has_repo_decls.borrow_mut() = true;
        let mut manifest = state.manifest.borrow_mut();
        manifest.name = name.to_string();
        manifest.toolchains = parsed_toolchains;
        manifest.config = parsed_config;
        manifest.remote_cache = parsed_cache;
        Ok(NoneOr::None)
    }

    fn git_dep<'v>(
        name: &str,
        url: &str,
        #[starlark(default = NoneOr::None)] rev: NoneOr<String>,
        #[starlark(default = NoneOr::None)] branch: NoneOr<String>,
        #[starlark(default = NoneOr::None)] branches: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] subdir: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let rev_opt = none_or_to_opt(rev);
        let branch_opt = none_or_to_opt(branch);
        let branches_opt = match branches {
            NoneOr::None => None,
            NoneOr::Other(val) => {
                Some(unpack_branch_policy(name, val).map_err(starlark::Error::new_other)?)
            }
        };
        let selector_count = usize::from(rev_opt.is_some())
            + usize::from(branch_opt.is_some())
            + usize::from(branches_opt.is_some());
        if selector_count > 1 {
            return Err(starlark::Error::new_other(anyhow!(
                "git_dep '{name}' cannot specify more than one of 'rev', 'branch', and 'branches'"
            )));
        }
        *state.has_repo_decls.borrow_mut() = true;
        let mut manifest = state.manifest.borrow_mut();
        insert_unique_dep(
            &mut manifest.deps,
            name,
            DepSpec::Git {
                url: url.to_string(),
                rev: rev_opt,
                branch: branch_opt,
                branches: branches_opt,
                subdir: none_or_to_opt(subdir),
            },
        )
        .map_err(starlark::Error::new_other)?;
        Ok(NoneOr::None)
    }

    fn local_dep<'v>(
        name: &str,
        path: &str,
        #[starlark(default = NoneOr::None)] subdir: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        *state.has_repo_decls.borrow_mut() = true;
        let mut manifest = state.manifest.borrow_mut();
        insert_unique_dep(
            &mut manifest.deps,
            name,
            DepSpec::Path {
                path: path.to_string(),
                subdir: none_or_to_opt(subdir),
            },
        )
        .map_err(starlark::Error::new_other)?;
        Ok(NoneOr::None)
    }

    fn workspace<'v>(
        #[starlark(default = NoneOr::None)] members: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] repos: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        if *state.workspace_called.borrow() {
            return Err(starlark::Error::new_other(anyhow!(
                "workspace() may only be called once in {MANIFEST_FILE}"
            )));
        }
        let parsed_members =
            unpack_opt_string_list(members, "members").map_err(starlark::Error::new_other)?;
        let parsed_repos = match repos {
            NoneOr::None => BTreeMap::new(),
            NoneOr::Other(val) => unpack_repo_overrides(val).map_err(starlark::Error::new_other)?,
        };
        let mut workspace = state.workspace.borrow_mut();
        for (name, entry) in parsed_repos {
            insert_unique_override(&mut workspace.repos, &name, entry)
                .map_err(starlark::Error::new_other)?;
        }
        workspace.members = parsed_members;
        *state.workspace_called.borrow_mut() = true;
        *state.has_workspace_decls.borrow_mut() = true;
        Ok(NoneOr::None)
    }

    fn local_repo<'v>(
        name: &str,
        path: &str,
        #[starlark(default = NoneOr::None)] subdir: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        *state.has_workspace_decls.borrow_mut() = true;
        let mut workspace = state.workspace.borrow_mut();
        insert_unique_override(
            &mut workspace.repos,
            name,
            PathOverride {
                path: path.to_string(),
                subdir: none_or_to_opt(subdir),
            },
        )
        .map_err(starlark::Error::new_other)?;
        Ok(NoneOr::None)
    }

    fn persistence<'v>(
        mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let parsed = parse_persistence_policy(mode).map_err(starlark::Error::new_other)?;
        *state.has_repo_decls.borrow_mut() = true;
        state.manifest.borrow_mut().persistence = Some(parsed);
        Ok(NoneOr::None)
    }

    fn watcher<'v>(
        mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let parsed = parse_watcher_mode(mode).map_err(starlark::Error::new_other)?;
        *state.has_repo_decls.borrow_mut() = true;
        state.manifest.borrow_mut().watcher = Some(parsed);
        Ok(NoneOr::None)
    }

    fn storage<'v>(
        #[starlark(default = NoneOr::None)] stale_cas_days: NoneOr<i32>,
        #[starlark(default = NoneOr::None)] prune_cas_on_graph_prune: NoneOr<bool>,
        #[starlark(default = NoneOr::None)] daemon_max_nodes: NoneOr<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let overlay =
            parse_storage_overlay(stale_cas_days, prune_cas_on_graph_prune, daemon_max_nodes)
                .map_err(starlark::Error::new_other)?;
        *state.has_repo_decls.borrow_mut() = true;
        state.manifest.borrow_mut().storage.merge(&overlay);
        Ok(NoneOr::None)
    }

    fn sandbox<'v>(
        #[starlark(default = "auto")] mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let parsed = parse_sandbox_mode(mode).map_err(starlark::Error::new_other)?;
        *state.has_repo_decls.borrow_mut() = true;
        state.manifest.borrow_mut().sandbox = Some(parsed);
        Ok(NoneOr::None)
    }

    fn build<'v>(
        #[starlark(default = NoneOr::None)] materialize: NoneOr<bool>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        *state.has_repo_decls.borrow_mut() = true;
        if let NoneOr::Other(value) = materialize {
            state.manifest.borrow_mut().build_materialize = Some(value);
        }
        Ok(NoneOr::None)
    }

    fn ui<'v>(
        #[starlark(default = "auto")] mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<ManifestEvalState>(eval)?;
        let parsed = parse_ui_mode(mode).map_err(starlark::Error::new_other)?;
        *state.has_repo_decls.borrow_mut() = true;
        state.manifest.borrow_mut().ui = Some(parsed);
        Ok(NoneOr::None)
    }
}

#[starlark_module]
fn register_local_globals(builder: &mut GlobalsBuilder) {
    fn local_repo<'v>(
        name: &str,
        path: &str,
        #[starlark(default = NoneOr::None)] subdir: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        if !state.allow_local_repo {
            return Err(starlark::Error::new_other(anyhow!(
                "local_repo() is only allowed in {LOCAL_CONFIG_FILE}, not {USER_CONFIG_FILE}"
            )));
        }
        let mut config = state.config.borrow_mut();
        insert_unique_override(
            &mut config.repos,
            name,
            PathOverride {
                path: path.to_string(),
                subdir: none_or_to_opt(subdir),
            },
        )
        .map_err(starlark::Error::new_other)?;
        Ok(NoneOr::None)
    }

    fn cache<'v>(
        address: &str,
        #[starlark(default = false)] upload: bool,
        #[starlark(default = NoneOr::None)] tls: NoneOr<bool>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        if *state.cache_called.borrow() {
            return Err(starlark::Error::new_other(anyhow!(
                "cache() may only be called once in {}",
                state.filename
            )));
        }
        let parsed =
            build_remote_cache(address, upload, tls).map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().remote_cache = Some(parsed);
        *state.cache_called.borrow_mut() = true;
        Ok(NoneOr::None)
    }

    fn config<'v>(
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let mut cfg = state.config.borrow_mut();
        for (section, raw_fields) in kwargs {
            let values =
                unpack_config_section(&section, raw_fields).map_err(starlark::Error::new_other)?;
            let target = cfg.config.entry(section).or_default();
            for (key, value) in values {
                target.insert(key, value);
            }
        }
        Ok(NoneOr::None)
    }

    fn persistence<'v>(
        mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let parsed = parse_persistence_policy(mode).map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().persistence = Some(parsed);
        Ok(NoneOr::None)
    }

    fn watcher<'v>(
        mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let parsed = parse_watcher_mode(mode).map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().watcher = Some(parsed);
        Ok(NoneOr::None)
    }

    fn storage<'v>(
        #[starlark(default = NoneOr::None)] stale_cas_days: NoneOr<i32>,
        #[starlark(default = NoneOr::None)] prune_cas_on_graph_prune: NoneOr<bool>,
        #[starlark(default = NoneOr::None)] daemon_max_nodes: NoneOr<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let overlay =
            parse_storage_overlay(stale_cas_days, prune_cas_on_graph_prune, daemon_max_nodes)
                .map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().storage.merge(&overlay);
        Ok(NoneOr::None)
    }

    fn sandbox<'v>(
        #[starlark(default = "auto")] mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let parsed = parse_sandbox_mode(mode).map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().sandbox = Some(parsed);
        Ok(NoneOr::None)
    }

    fn build<'v>(
        #[starlark(default = NoneOr::None)] materialize: NoneOr<bool>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        if let NoneOr::Other(value) = materialize {
            state.config.borrow_mut().build_materialize = Some(value);
        }
        Ok(NoneOr::None)
    }

    fn ui<'v>(
        #[starlark(default = "auto")] mode: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneOr<Value<'v>>> {
        let state = require_state::<LocalEvalState>(eval)?;
        let parsed = parse_ui_mode(mode).map_err(starlark::Error::new_other)?;
        state.config.borrow_mut().ui = Some(parsed);
        Ok(NoneOr::None)
    }
}

fn non_empty_os(env_lookup: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<OsString> {
    env_lookup(name).filter(|val| !val.is_empty())
}

fn parse_storage_overlay(
    stale_cas_days: NoneOr<i32>,
    prune_cas_on_graph_prune: NoneOr<bool>,
    daemon_max_nodes: NoneOr<i32>,
) -> Result<StorageConfig> {
    let stale_days = match none_or_to_opt(stale_cas_days) {
        Some(raw) => Some(u32::try_from(raw).map_err(|_| {
            anyhow!("storage.stale_cas_days must be a non-negative integer, got {raw}")
        })?),
        None => None,
    };
    let max_nodes = match none_or_to_opt(daemon_max_nodes) {
        Some(raw) => Some(usize::try_from(raw).map_err(|_| {
            anyhow!("storage.daemon_max_nodes must be a non-negative integer, got {raw}")
        })?),
        None => None,
    };
    Ok(StorageConfig {
        stale_cas_days: stale_days,
        prune_cas_on_graph_prune: none_or_to_opt(prune_cas_on_graph_prune),
        daemon_max_nodes: max_nodes,
    })
}

fn expand_branch_target(target: &str, current: &str) -> String {
    if target == "*" {
        return current.to_string();
    }
    target.to_string()
}

fn none_or_to_opt<T>(value: NoneOr<T>) -> Option<T> {
    match value {
        NoneOr::None => None,
        NoneOr::Other(inner) => Some(inner),
    }
}

fn build_remote_cache(address: &str, upload: bool, tls: NoneOr<bool>) -> Result<RemoteCacheConfig> {
    let default_tls = address.starts_with("https://") || address.starts_with("grpcs://");
    Ok(RemoteCacheConfig {
        address: address.to_string(),
        upload,
        tls: none_or_to_opt(tls).unwrap_or(default_tls),
    })
}

fn insert_unique_dep(
    deps: &mut BTreeMap<String, DepSpec>,
    name: &str,
    spec: DepSpec,
) -> Result<()> {
    if name.is_empty() {
        bail!("dependency name cannot be empty");
    }
    if deps.contains_key(name) {
        bail!("duplicate dependency '{name}' in {MANIFEST_FILE}");
    }
    deps.insert(name.to_string(), spec);
    Ok(())
}

fn insert_unique_override(
    repos: &mut BTreeMap<String, PathOverride>,
    name: &str,
    entry: PathOverride,
) -> Result<()> {
    if name.is_empty() {
        bail!("local_repo name cannot be empty");
    }
    if repos.contains_key(name) {
        bail!("duplicate local repo override '{name}'");
    }
    repos.insert(name.to_string(), entry);
    Ok(())
}

fn unpack_opt_string_list(value: NoneOr<Value<'_>>, field: &str) -> Result<Vec<String>> {
    let NoneOr::Other(raw) = value else {
        return Ok(Vec::new());
    };
    let list =
        ListRef::from_value(raw).ok_or_else(|| anyhow!("'{field}' must be a list of strings"))?;
    list.iter()
        .map(|item| {
            item.unpack_str()
                .map(ToString::to_string)
                .ok_or_else(|| anyhow!("'{field}' elements must be strings"))
        })
        .collect()
}

fn unpack_branch_policy(alias: &str, value: Value<'_>) -> Result<BranchPolicy> {
    let dict = DictRef::from_value(value)
        .ok_or_else(|| anyhow!("git_dep '{alias}' branches must be a dict"))?;
    let mut rules = BTreeMap::new();
    let mut default = None;
    for (raw_key, raw_target) in dict.iter() {
        let key = raw_key
            .unpack_str()
            .ok_or_else(|| anyhow!("git_dep '{alias}' branch rule key must be a string"))?;
        let target = raw_target
            .unpack_str()
            .ok_or_else(|| anyhow!("git_dep '{alias}' branch rule '{key}' must be a string"))?;
        if key == "default" {
            if target == "*" {
                bail!("git_dep '{alias}' branch policy default cannot be '*'");
            }
            default = Some(target.to_string());
        } else {
            rules.insert(key.to_string(), target.to_string());
        }
    }
    Ok(BranchPolicy { rules, default })
}

fn unpack_repo_overrides(value: Value<'_>) -> Result<BTreeMap<String, PathOverride>> {
    let dict =
        DictRef::from_value(value).ok_or_else(|| anyhow!("workspace 'repos' must be a dict"))?;
    let mut out = BTreeMap::new();
    for (raw_name, raw_entry) in dict.iter() {
        let name = raw_name
            .unpack_str()
            .ok_or_else(|| anyhow!("workspace 'repos' keys must be strings"))?;
        let entry = if let Some(path) = raw_entry.unpack_str() {
            PathOverride {
                path: path.to_string(),
                subdir: None,
            }
        } else {
            unpack_override_dict(name, raw_entry)?
        };
        insert_unique_override(&mut out, name, entry)?;
    }
    Ok(out)
}

fn unpack_override_dict(name: &str, value: Value<'_>) -> Result<PathOverride> {
    let dict = DictRef::from_value(value)
        .ok_or_else(|| anyhow!("workspace repo '{name}' must be a string or dict"))?;
    let mut path = None;
    let mut subdir = None;
    for (raw_key, raw_val) in dict.iter() {
        let key = raw_key
            .unpack_str()
            .ok_or_else(|| anyhow!("workspace repo '{name}' keys must be strings"))?;
        let text = raw_val
            .unpack_str()
            .ok_or_else(|| anyhow!("workspace repo '{name}'.{key} must be a string"))?;
        match key {
            "path" => path = Some(text.to_string()),
            "subdir" => subdir = Some(text.to_string()),
            other => bail!("unknown key '{other}' in workspace repo '{name}'"),
        }
    }
    let path = path.ok_or_else(|| anyhow!("workspace repo '{name}' missing required 'path'"))?;
    Ok(PathOverride { path, subdir })
}

fn unpack_config_dict(value: Value<'_>) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let dict = DictRef::from_value(value).ok_or_else(|| anyhow!("'config' must be a dict"))?;
    let mut out = BTreeMap::new();
    for (raw_section, raw_fields) in dict.iter() {
        let section = raw_section
            .unpack_str()
            .ok_or_else(|| anyhow!("'config' section names must be strings"))?;
        out.insert(
            section.to_string(),
            unpack_config_section(section, raw_fields)?,
        );
    }
    Ok(out)
}

fn unpack_config_section(section: &str, value: Value<'_>) -> Result<BTreeMap<String, String>> {
    let dict = DictRef::from_value(value)
        .ok_or_else(|| anyhow!("config section '{section}' must be a dict"))?;
    let mut out = BTreeMap::new();
    for (raw_key, raw_val) in dict.iter() {
        let key = raw_key
            .unpack_str()
            .ok_or_else(|| anyhow!("config section '{section}' keys must be strings"))?;
        out.insert(key.to_string(), scalar_to_string(section, key, raw_val)?);
    }
    Ok(out)
}

fn scalar_to_string(section: &str, key: &str, value: Value<'_>) -> Result<String> {
    if let Some(text) = value.unpack_str() {
        return Ok(text.to_string());
    }
    if let Some(flag) = value.unpack_bool() {
        return Ok(flag.to_string());
    }
    if let Some(num) = value.unpack_i32() {
        return Ok(num.to_string());
    }
    bail!("config.{section}.{key} must be a string, int, or bool")
}
