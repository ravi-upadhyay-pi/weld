pub mod action_dag;
pub mod analysis;
pub mod commands;
pub mod exec_action;
pub mod loading;
pub mod mapped_test;
pub mod materialize;
pub mod query;
pub mod scheduler;
pub mod testing;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use dashmap::DashSet;
use parking_lot::Condvar;
use parking_lot::Mutex;
use starlark::environment::FrozenModule;
use tempfile::TempDir;

use crate::cache::LayeredCache;
use crate::cache::RemoteCache;
use crate::cache::local::LocalCache;
use crate::cache::reapi::ReapiClient;
use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::WatchChangeSource;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::BuildPhase;
use crate::cli::progress::ProgressReporter;
use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::daemon::PreparedRun;
use crate::engine::analysis::config_eval::ResolvedToolchainRegistry;
use crate::engine::commands::InstallOptions;
use crate::engine::commands::collect_immutable_repos;
use crate::engine::commands::command_name;
use crate::engine::commands::failed_output_from_error;
use crate::engine::commands::parse_repo_overrides;
use crate::engine::commands::resolve_stale_clean_policy;
use crate::engine::commands::run_clean;
use crate::engine::commands::run_clean_stale;
use crate::engine::commands::run_clean_stale_locked;
use crate::engine::commands::run_lock;
use crate::engine::commands::should_commit;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::DemandStatus;
use crate::engine::scheduler::Scheduler;
use crate::engine::scheduler::SlotError;
use crate::engine::testing::TestOptions;
use crate::fs_util::FileStamp;
use crate::fs_util::canonicalize_clean;
use crate::model::CacheUploadScope;
use crate::model::CanonicalLabel;
use crate::model::CasRetention;
use crate::model::CommandOutput;
use crate::model::ConfiguredLabel;
use crate::model::DEFAULT_DAEMON_MAX_NODES;
use crate::model::Digest;
use crate::model::FileObservation;
use crate::model::InstallSource;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::PersistenceEvent;
use crate::model::PersistencePolicy;
use crate::model::PersistenceTrigger;
use crate::model::RepoId;
use crate::model::ResolvedStorageConfig;
use crate::model::SandboxMode;
use crate::model::Stats;
use crate::model::TSetNode;
use crate::model::Value;
use crate::model::WatcherMode;
use crate::model::label::infer_current_package;
use crate::model::label::normalize_rel_path;
use crate::model::resolve_watcher_mode;
use crate::repo::DefaultRepoResolver;
use crate::repo::RepoGraph;
use crate::repo::ResolveOptions;
use crate::repo::find_repo_root;
use crate::repo::git_fetch::GitCache;
use crate::repo::resolve::apply_subdir;
use crate::repo::user_config_path;
use crate::store::GraphSession;
use crate::store::GraphStore;
use crate::store::lock_state;

/// Atomic counters incremented safely across parallel worker threads.
#[derive(Default)]
pub struct EngineCounters {
    pub files_hashed: AtomicU64,
    pub git_delta_paths: AtomicU64,
    pub dirty_rechecked_paths: AtomicU64,
    pub starlark_build_evals: AtomicU64,
    pub starlark_bzl_evals: AtomicU64,
    pub targets_analyzed: AtomicU64,
    pub targets_skipped_clean: AtomicU64,
    pub targets_early_cutoff: AtomicU64,
    pub actions_executed: AtomicU64,
    pub action_cache_lookups: AtomicU64,
    pub action_cache_hits: AtomicU64,
    pub action_cache_local_hits: AtomicU64,
    pub action_cache_remote_hits: AtomicU64,
    pub map_items_executed: AtomicU64,
    pub map_items_reused: AtomicU64,
    pub map_items_failed: AtomicU64,
    pub map_batches_executed: AtomicU64,
    pub cas_evictions_recovered: AtomicU64,
    pub artifacts_materialized: AtomicU64,
}

/// Sentinel error raised when CAS eviction recovery rebuilds a producer with a changed digest.
#[derive(Debug, Clone)]
pub struct EvictionDigestChanged {
    pub producer_key: Vec<u8>,
    pub rel_path: String,
}

impl fmt::Display for EvictionDigestChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CAS eviction recovery changed output digest for '{}' ({})",
            Key::display_encoded(&self.producer_key),
            self.rel_path
        )
    }
}

impl Error for EvictionDigestChanged {}

/// Single-flight coordination slot for CAS eviction recovery of one producer action.
pub type RecoverySlot = Arc<(Mutex<Option<Result<Arc<Value>, SlotError>>>, Condvar)>;

/// Frozen `.bzl` or `.json` module paired with all top-level binding names and transitive dep digests.
#[derive(Debug, Clone)]
pub struct CachedBzlModule {
    pub module: FrozenModule,
    pub names: Arc<[String]>,
    pub dep_digests: Vec<(RepoId, String, String)>,
}

struct CachedRepoGraph {
    locked: bool,
    offline: bool,
    overrides: BTreeMap<String, PathBuf>,
    user_config_path: Option<PathBuf>,
    stamped: Vec<(PathBuf, Option<FileStamp>)>,
    graph: RepoGraph,
}

type ConfigSnapshot = (
    BTreeMap<RepoId, BTreeMap<String, BTreeMap<String, String>>>,
    BTreeMap<String, BTreeMap<String, String>>,
);

/// Long-lived workspace state reused across commands in daemon mode and created once in one-shot mode.
pub struct WorkspaceRuntime {
    pub root_repo_dir: PathBuf,
    pub out_dir: PathBuf,
    pub exec_tmp_root: PathBuf,
    pub store: Arc<dyn GraphStore>,
    pub local_cache: Arc<LocalCache>,
    pub scheduler: Arc<Scheduler>,
    pub change_source: Arc<dyn ChangeSource>,
    pub persistence_trigger: Arc<dyn PersistenceTrigger>,
    pub bzl_cache: DashMap<(RepoId, String), (String, CachedBzlModule)>,
    bzl_load_locks: DashMap<(RepoId, String), Arc<Mutex<()>>>,
    pub materialize_locks: DashMap<PathBuf, Arc<Mutex<()>>>,
    pub pruned_dirs: DashMap<PathBuf, (u64, FileStamp)>,
    repo_graph_cache: Mutex<Option<CachedRepoGraph>>,
    storage_config: Mutex<Option<ResolvedStorageConfig>>,
    last_config_snapshot: Mutex<Option<ConfigSnapshot>>,
    remote_cache_slot: Mutex<Option<((String, bool), Arc<dyn RemoteCache>)>>,
    default_remote: Option<(Arc<dyn RemoteCache>, bool)>,
}

/// Per-command build/test/run/query session borrowing a `WorkspaceRuntime`.
pub struct CommandSession<'rt> {
    pub runtime: &'rt WorkspaceRuntime,
    pub store: Arc<dyn GraphStore>,
    pub cache: LayeredCache,
    pub scheduler: Arc<Scheduler>,
    pub change_source: Arc<dyn ChangeSource>,
    pub persistence_trigger: Arc<dyn PersistenceTrigger>,
    pub repo_graph: RepoGraph,
    pub config: ConfigContext,
    pub target_config_id: ConfigId,
    pub exec_config_id: ConfigId,
    pub toolchain_candidates: Vec<CanonicalLabel>,
    pub toolchain_registry: OnceLock<ResolvedToolchainRegistry>,
    exec_toolchain_registry: OnceLock<ResolvedToolchainRegistry>,
    pub recovery_slots: DashMap<Vec<u8>, RecoverySlot>,
    pub new_source_paths: DashSet<(RepoId, String)>,
    pub rechecked_ignore_repos: DashSet<RepoId>,
    pub counted_clean_targets: DashSet<Vec<u8>>,
    git_ignored_checks: DashMap<(RepoId, String), bool>,
    verified_source_blobs: DashMap<PathBuf, (String, Option<FileStamp>, Digest)>,
    pub counters: EngineCounters,
    pub baseline_mode: String,
    pub offline: bool,
    pub sandbox_mode: SandboxMode,
    pub upload_scope: CacheUploadScope,
    pub frontier_actions: DashSet<(ConfiguredLabel, u32)>,
    pub workspace_roots: Vec<PathBuf>,
    pub progress: ProgressReporter,
}

/// Executes a parsed CLI command against a fresh one-shot `WorkspaceRuntime` without progress UI.
pub fn execute(args: &CliArgs, cwd: &Path) -> Result<CommandOutput> {
    let repo_root = find_repo_root(args.repo_override.as_deref(), cwd)?;
    execute_with_progress_in_root(&repo_root, args, cwd, &ProgressReporter::disabled())
}

/// Executes a parsed CLI command against a fresh one-shot `WorkspaceRuntime` using a pre-resolved `repo_root`.
pub fn execute_with_progress_in_root(
    repo_root: &Path,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
) -> Result<CommandOutput> {
    let start = Instant::now();
    match args.command {
        Command::Clean { stale: None } => return run_clean(repo_root, start),
        Command::Clean { stale: Some(stale) } => return run_clean_stale(repo_root, stale, start),
        Command::Lock => return run_lock(repo_root, args, start),
        _ => {}
    }
    let runtime = WorkspaceRuntime::open(repo_root, false, args.jobs)?;
    execute_on_runtime_with_policy(&runtime, args, cwd, progress, start, true)
}

/// Builds and materializes a `weld run` target in one-shot mode using a pre-resolved `repo_root`.
pub fn prepare_run_with_progress_in_root(
    repo_root: &Path,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
) -> Result<(CommandOutput, Option<PreparedRun>)> {
    let start = Instant::now();
    let runtime = WorkspaceRuntime::open(repo_root, false, args.jobs)?;
    prepare_run_on_runtime_with_policy(&runtime, args, cwd, progress, start, true)
}

/// Executes a single command against a live `WorkspaceRuntime`, committing valid state.
pub fn execute_on_runtime(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
) -> Result<CommandOutput> {
    execute_on_runtime_with_policy(runtime, args, cwd, progress, start, false)
}

/// Builds and materializes a `weld run` target against a live `WorkspaceRuntime`.
pub fn prepare_run_on_runtime(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
) -> Result<(CommandOutput, Option<PreparedRun>)> {
    prepare_run_on_runtime_with_policy(runtime, args, cwd, progress, start, false)
}

fn prepare_run_on_runtime_with_policy(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
    force_persist: bool,
) -> Result<(CommandOutput, Option<PreparedRun>)> {
    let Command::Run {
        target,
        args: run_args,
        ..
    } = &args.command
    else {
        unreachable!("prepare_run_on_runtime requires Command::Run");
    };
    run_session_command(
        runtime,
        args,
        cwd,
        progress,
        start,
        force_persist,
        |session, current_pkg| {
            let (prepared, output) = session.prepare_executable(target, current_pkg, run_args)?;
            Ok((output, Some(prepared)))
        },
        None,
    )
}

/// Builds and installs a target from a remote Git URL using an isolated temporary `out_dir`.
pub fn install_from_git(args: &CliArgs, progress: &ProgressReporter) -> Result<CommandOutput> {
    let start = Instant::now();
    let Command::Install {
        target: Some(_),
        git: Some(url),
        rev,
        subdir,
        list: false,
        ..
    } = &args.command
    else {
        bail!("install_from_git requires weld install --git <URL> <TARGET>");
    };
    let git_cache = GitCache::default_location()?;
    let resolved_rev = git_cache.resolve_git_rev(url, rev.as_deref(), args.offline)?;
    let checkout_root = git_cache.checkout_rev(url, &resolved_rev, args.offline)?;
    let repo_root = apply_subdir(&checkout_root, subdir.as_deref())?;
    let normalized_subdir = subdir.as_deref().map(normalize_rel_path).transpose()?;
    let build_root = git_cache.root().join("install-build");
    fs::create_dir_all(&build_root)?;
    let temp_out = TempDir::new_in(&build_root)?;
    let runtime =
        WorkspaceRuntime::open_with_out_dir(&repo_root, temp_out.path(), false, args.jobs)?;
    execute_on_runtime_with_install_source(
        &runtime,
        args,
        &repo_root,
        progress,
        start,
        false,
        Some(InstallSource::Git {
            url: url.clone(),
            rev: resolved_rev,
            subdir: normalized_subdir,
        }),
    )
}

fn execute_on_runtime_with_policy(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
    force_persist: bool,
) -> Result<CommandOutput> {
    execute_on_runtime_with_install_source(runtime, args, cwd, progress, start, force_persist, None)
}

fn execute_on_runtime_with_install_source(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
    force_persist: bool,
    install_source_override: Option<InstallSource>,
) -> Result<CommandOutput> {
    if let Command::Clean { stale: Some(stale) } = &args.command {
        progress.set_phase(BuildPhase::Resolving);
        let (days, cas_retention) = resolve_stale_clean_policy(&runtime.root_repo_dir, *stale)?;
        runtime.flush_state()?;
        let immutable_repos = if days == 0 && cas_retention == CasRetention::Frontier {
            let graph = runtime.resolve_repo_graph_cached(false, true, BTreeMap::new())?;
            collect_immutable_repos(&graph)
        } else {
            HashSet::new()
        };
        let _lock = lock_state(&runtime.out_dir)?;
        return run_clean_stale_locked(
            &runtime.out_dir,
            &runtime.local_cache,
            days,
            cas_retention,
            &immutable_repos,
            start,
        );
    }
    let (output, ()) = run_session_command(
        runtime,
        args,
        cwd,
        progress,
        start,
        force_persist,
        |session, current_pkg| {
            let out = match &args.command {
                Command::Build {
                    targets,
                    out,
                    show_outputs,
                    no_materialize,
                    materialize,
                    ..
                } => {
                    let config_materialize = session
                        .repo_graph
                        .get(&session.repo_graph.root)
                        .and_then(|entry| entry.manifest.build_materialize);
                    let effective_materialize = resolve_build_materialize(
                        *no_materialize,
                        *materialize,
                        out.is_some() || *show_outputs,
                        config_materialize,
                    );
                    session.run_build(targets, current_pkg, effective_materialize)?
                }
                Command::Test {
                    targets,
                    case_filter,
                    filter,
                    rerun,
                    ..
                } => session.run_test(
                    targets,
                    current_pkg,
                    &TestOptions {
                        case_filter: case_filter.clone(),
                        substring_filter: filter.clone(),
                        rerun: *rerun,
                    },
                )?,
                Command::Run {
                    target,
                    args: run_args,
                    ..
                } => session.run_executable(target, current_pkg, run_args, cwd)?,
                Command::Install {
                    target: Some(target),
                    name,
                    bin_dir,
                    force,
                    list: false,
                    ..
                } => {
                    let source = install_source_override.unwrap_or_else(|| InstallSource::Local {
                        repo_root: runtime.root_repo_dir.clone(),
                    });
                    session.run_install(
                        &InstallOptions {
                            target,
                            source,
                            name: name.as_deref(),
                            bin_dir: bin_dir.as_deref(),
                            force: *force,
                        },
                        current_pkg,
                    )?
                }
                Command::Uquery { expr } => session.run_uquery(expr, current_pkg)?,
                Command::Cquery { expr } => session.run_cquery(expr, current_pkg)?,
                Command::Aquery { expr } => session.run_aquery(expr, current_pkg)?,
                Command::Install { .. }
                | Command::Uninstall { .. }
                | Command::Clean { .. }
                | Command::Lock
                | Command::Repo(_)
                | Command::Workspace(_)
                | Command::State(_)
                | Command::Daemon(_) => unreachable!(),
            };
            Ok((out, ()))
        },
        (),
    )?;
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn run_session_command<T>(
    runtime: &WorkspaceRuntime,
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
    start: Instant,
    force_persist: bool,
    run: impl FnOnce(&CommandSession<'_>, &str) -> Result<(CommandOutput, T)>,
    fallback: T,
) -> Result<(CommandOutput, T)> {
    progress.set_phase(BuildPhase::Resolving);
    let session = runtime.begin_command(args, progress.clone())?;
    let current_pkg = infer_current_package(&runtime.root_repo_dir, cwd);
    let (mut output, extra) = match run(&session, &current_pkg) {
        Ok(pair) => pair,
        Err(err) => (
            failed_output_from_error(command_name(&args.command), &err),
            fallback,
        ),
    };
    commit_session_state_with_policy(&session, &args.command, &output, force_persist)?;
    session.finalize_stats(&mut output.stats, start);
    Ok((output, extra))
}

fn resolve_build_materialize(
    no_materialize: bool,
    materialize: bool,
    requires_outputs: bool,
    config_materialize: Option<bool>,
) -> bool {
    if no_materialize {
        return false;
    }
    if materialize || requires_outputs {
        return true;
    }
    config_materialize.unwrap_or(true)
}

fn commit_session_state_with_policy(
    session: &CommandSession<'_>,
    command: &Command,
    output: &CommandOutput,
    force_persist: bool,
) -> Result<()> {
    // Keep the change-source baseline aligned with newly cached SourceFile overlay nodes even for queries.
    let mut by_repo: BTreeMap<RepoId, Vec<String>> = BTreeMap::new();
    for entry in session.new_source_paths.iter() {
        by_repo
            .entry(entry.key().0.clone())
            .or_default()
            .push(entry.key().1.clone());
    }
    for (repo_id, paths) in by_repo {
        if let Some(entry) = session.repo_graph.get(&repo_id) {
            session.change_source.record_new_sources(
                &repo_id,
                &entry.root_dir,
                &paths,
                session.store.as_ref(),
            );
        }
    }
    if !should_commit(command) {
        return Ok(());
    }
    let event = PersistenceEvent {
        command_ok: output.ok,
        force_persist,
        command_name: command_name(command),
    };
    if session.persistence_trigger.should_flush(event) {
        session.runtime.flush_state()?;
        let frontier_retention = session
            .runtime
            .storage_config
            .lock()
            .is_some_and(|cfg| cfg.cas_retention == CasRetention::Frontier);
        if frontier_retention && session.counters.actions_executed.load(Ordering::Relaxed) > 0 {
            let immutable_repos = collect_immutable_repos(&session.repo_graph);
            session
                .store
                .with_frontier_cas_refs(&immutable_repos, &mut |refs| {
                    let _ = session.runtime.local_cache.prune_unreferenced(refs)?;
                    Ok(())
                })?;
        }
    }
    Ok(())
}

impl WorkspaceRuntime {
    /// Opens long-lived graph, cache, scheduler, and optional OS-watcher state for `repo_root`.
    pub fn open(repo_root: &Path, use_watcher: bool, jobs: Option<usize>) -> Result<Self> {
        let canonical_root = canonicalize_clean(repo_root)?;
        let out_dir = canonical_root.join("weld-out");
        Self::open_with_out_dir(&canonical_root, &out_dir, use_watcher, jobs)
    }

    /// Opens long-lived runtime state for `repo_root`, placing graph/cache/exec outputs inside `out_dir`.
    pub fn open_with_out_dir(
        repo_root: &Path,
        out_dir: &Path,
        use_watcher: bool,
        jobs: Option<usize>,
    ) -> Result<Self> {
        let canonical_root = canonicalize_clean(repo_root)?;
        let store: Arc<dyn GraphStore> = Arc::new(GraphSession::open(
            &out_dir.join("graph.db"),
            &canonical_root.to_string_lossy(),
        )?);
        let local_cache = Arc::new(LocalCache::open(out_dir)?);
        let fallback = DefaultChangeSource::with_stamp_cache(Arc::clone(&local_cache));
        let change_source: Arc<dyn ChangeSource> = if use_watcher {
            Arc::new(WatchChangeSource::with_fallback(Arc::new(fallback)))
        } else {
            Arc::new(fallback)
        };
        Self::with_components_in_out_dir(
            canonical_root,
            out_dir.to_path_buf(),
            store,
            LayeredCache::from_shared_local(local_cache, None, false),
            change_source,
            Arc::new(PersistencePolicy::Always),
            jobs,
        )
    }

    /// Constructs a runtime from pluggable graph, cache, change-source, and persistence components.
    pub fn with_components(
        root_repo_dir: PathBuf,
        store: Arc<dyn GraphStore>,
        cache: LayeredCache,
        change_source: Arc<dyn ChangeSource>,
        persistence_trigger: Arc<dyn PersistenceTrigger>,
        jobs: Option<usize>,
    ) -> Result<Self> {
        let canonical_root = canonicalize_clean(&root_repo_dir).unwrap_or(root_repo_dir);
        let out_dir = canonical_root.join("weld-out");
        Self::with_components_in_out_dir(
            canonical_root,
            out_dir,
            store,
            cache,
            change_source,
            persistence_trigger,
            jobs,
        )
    }

    /// Constructs a runtime from pluggable components with an explicit output directory.
    pub fn with_components_in_out_dir(
        root_repo_dir: PathBuf,
        out_dir: PathBuf,
        store: Arc<dyn GraphStore>,
        cache: LayeredCache,
        change_source: Arc<dyn ChangeSource>,
        persistence_trigger: Arc<dyn PersistenceTrigger>,
        jobs: Option<usize>,
    ) -> Result<Self> {
        let canonical_root = canonicalize_clean(&root_repo_dir).unwrap_or(root_repo_dir);
        let exec_tmp_root = out_dir.join("exec");
        fs::create_dir_all(&exec_tmp_root)?;
        let (local_cache, remote, allow_upload) = cache.into_parts();
        let thread_count = jobs.unwrap_or_else(|| {
            thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(4)
        });
        let scheduler = Arc::new(Scheduler::new(thread_count));
        Ok(Self {
            root_repo_dir: canonical_root,
            out_dir,
            exec_tmp_root,
            store,
            local_cache,
            scheduler,
            change_source,
            persistence_trigger,
            bzl_cache: DashMap::new(),
            bzl_load_locks: DashMap::new(),
            materialize_locks: DashMap::new(),
            pruned_dirs: DashMap::new(),
            repo_graph_cache: Mutex::new(None),
            storage_config: Mutex::new(None),
            last_config_snapshot: Mutex::new(None),
            remote_cache_slot: Mutex::new(None),
            default_remote: remote.map(|client| (client, allow_upload)),
        })
    }

    /// Returns the last resolved `storage(...)` `stale_cas_days`, if a command has resolved the manifest.
    pub fn resolved_storage_config(&self) -> Option<u32> {
        self.storage_config.lock().map(|cfg| cfg.stale_cas_days)
    }

    /// Flushes any dirty graph overlay and CAS stamps to SQLite atomically.
    pub fn flush_state(&self) -> Result<bool> {
        let prune_cas = self
            .storage_config
            .lock()
            .is_some_and(|cfg| cfg.prune_cas_on_graph_prune);
        let outcome = self.store.commit_with_prune(
            &mut || self.local_cache.flush_stamps(),
            prune_cas,
            &mut |live_refs| {
                let _ = self.local_cache.prune_unreferenced(live_refs)?;
                Ok(())
            },
        );
        if outcome.is_err() {
            // `commit_with_prune` may reload SQLite on external edits; drop stale runtime caches.
            self.invalidate_runtime_caches();
        }
        outcome
    }

    /// Starts a fresh per-command session reusing this runtime's hot store, caches, and watcher.
    pub fn begin_command<'rt>(
        &'rt self,
        args: &CliArgs,
        progress: ProgressReporter,
    ) -> Result<CommandSession<'rt>> {
        let (_, db_reloaded) = self.store.begin_run()?;
        if db_reloaded {
            self.invalidate_runtime_caches();
        }
        let overrides = parse_repo_overrides(&args.repo_overrides)?;
        let repo_graph = self.resolve_repo_graph_cached(args.locked, args.offline, overrides)?;
        let toolchain_candidates = repo_graph.toolchain_order()?;
        let policies = self.resolve_session_policies(&repo_graph, args)?;
        let target_config_id = policies.config.config_id();
        let exec_config_id = policies.config.for_exec().config_id();
        let cache = self.layered_cache(&repo_graph, args)?;
        let scheduler = match args.jobs {
            Some(requested) if requested.max(1) != self.scheduler.jobs() => {
                Arc::new(Scheduler::new(requested))
            }
            _ => Arc::clone(&self.scheduler),
        };
        let workspace_roots: Vec<PathBuf> = repo_graph
            .repos
            .values()
            .map(|entry| entry.root_dir.clone())
            .collect();
        let session = CommandSession {
            runtime: self,
            store: Arc::clone(&self.store),
            cache,
            scheduler,
            change_source: policies.change_source,
            persistence_trigger: policies.persistence_trigger,
            repo_graph,
            config: policies.config,
            target_config_id,
            exec_config_id,
            toolchain_candidates,
            toolchain_registry: OnceLock::new(),
            exec_toolchain_registry: OnceLock::new(),
            recovery_slots: DashMap::new(),
            new_source_paths: DashSet::new(),
            rechecked_ignore_repos: DashSet::new(),
            counted_clean_targets: DashSet::new(),
            git_ignored_checks: DashMap::new(),
            verified_source_blobs: DashMap::new(),
            counters: EngineCounters::default(),
            baseline_mode: "cold".to_string(),
            offline: args.offline,
            sandbox_mode: policies.sandbox_mode,
            upload_scope: policies.upload_scope,
            frontier_actions: DashSet::new(),
            workspace_roots,
            progress,
        };
        match self.reconcile_session_inputs(&session, db_reloaded) {
            Ok(mode) => Ok(CommandSession {
                baseline_mode: mode,
                ..session
            }),
            Err(err) => {
                self.invalidate_runtime_caches();
                let _ = self.store.rollback_uncommitted();
                Err(err)
            }
        }
    }

    fn invalidate_runtime_caches(&self) {
        self.change_source.invalidate_watch_state();
        self.pruned_dirs.clear();
        *self.last_config_snapshot.lock() = None;
    }

    fn resolve_session_policies(
        &self,
        repo_graph: &RepoGraph,
        args: &CliArgs,
    ) -> Result<SessionPolicies> {
        let root_manifest = repo_graph
            .get(&repo_graph.root)
            .map(|entry| &entry.manifest);
        let resolved_storage = root_manifest.map(|manifest| manifest.storage.resolve());
        *self.storage_config.lock() = resolved_storage;
        let max_nodes = resolved_storage
            .map(|storage| storage.daemon_max_nodes)
            .unwrap_or(DEFAULT_DAEMON_MAX_NODES);
        self.store.set_max_cached_nodes(max_nodes);
        let persistence_trigger: Arc<dyn PersistenceTrigger> = args
            .persistence
            .map(PersistencePolicy::from)
            .or_else(|| root_manifest.and_then(|manifest| manifest.persistence))
            .map(|policy| Arc::new(policy) as Arc<dyn PersistenceTrigger>)
            .unwrap_or_else(|| Arc::clone(&self.persistence_trigger));
        let watcher_env = env::var("WELD_WATCHER").ok();
        let watcher_mode = resolve_watcher_mode(
            args.watcher.map(WatcherMode::from),
            watcher_env.as_deref(),
            root_manifest.and_then(|manifest| manifest.watcher),
        )?;
        let sandbox_mode = args
            .sandbox
            .map(SandboxMode::from)
            .or_else(|| root_manifest.and_then(|manifest| manifest.sandbox))
            .unwrap_or(SandboxMode::Auto);
        let upload_scope = args
            .remote_cache_upload_scope
            .map(CacheUploadScope::from)
            .or_else(|| {
                root_manifest
                    .and_then(|manifest| manifest.remote_cache.as_ref())
                    .map(|cfg| cfg.upload_scope)
            })
            .unwrap_or(CacheUploadScope::Frontier);
        let change_source: Arc<dyn ChangeSource> = if watcher_mode == WatcherMode::Vcs {
            Arc::new(DefaultChangeSource::with_stamp_cache(Arc::clone(
                &self.local_cache,
            )))
        } else {
            Arc::clone(&self.change_source)
        };
        let mut cli_config_overrides = Vec::with_capacity(args.config_overrides.len());
        for raw in &args.config_overrides {
            cli_config_overrides.push(ConfigContext::parse_override(raw)?);
        }
        let config_values = root_manifest
            .map(|manifest| manifest.config.clone())
            .unwrap_or_default();
        let config = ConfigContext::from_host_and_values(config_values)
            .with_overrides(&cli_config_overrides);
        Ok(SessionPolicies {
            persistence_trigger,
            change_source,
            sandbox_mode,
            upload_scope,
            config,
        })
    }

    fn resolve_repo_graph_cached(
        &self,
        locked: bool,
        offline: bool,
        overrides: BTreeMap<String, PathBuf>,
    ) -> Result<RepoGraph> {
        let user_cfg = user_config_path();
        {
            let guard = self.repo_graph_cache.lock();
            if let Some(cached) = guard.as_ref()
                && cached.locked == locked
                && cached.offline == offline
                && cached.overrides == overrides
                && cached.user_config_path == user_cfg
                && cached
                    .stamped
                    .iter()
                    .all(|(path, expected)| FileStamp::from_path(path) == *expected)
            {
                return Ok(cached.graph.clone());
            }
        }
        let git_cache = GitCache::default_location()?;
        let resolver = DefaultRepoResolver::new(git_cache);
        let (graph, stamped) = resolver.resolve_tracked(
            &self.root_repo_dir,
            &ResolveOptions {
                locked,
                offline,
                trusted_branch_fetch: false,
                current_branch: None,
                overrides: overrides.clone(),
                user_config_path: user_cfg.clone(),
            },
        )?;
        *self.repo_graph_cache.lock() = Some(CachedRepoGraph {
            locked,
            offline,
            overrides,
            user_config_path: user_cfg,
            stamped,
            graph: graph.clone(),
        });
        Ok(graph)
    }

    fn reconcile_session_inputs(
        &self,
        session: &CommandSession<'_>,
        db_reloaded: bool,
    ) -> Result<String> {
        let repo_entries: Vec<(RepoId, PathBuf, Option<String>)> = session
            .repo_graph
            .repos
            .iter()
            .map(|(repo_id, entry)| (repo_id.clone(), entry.root_dir.clone(), entry.rev.clone()))
            .collect();
        let reconcile_results =
            session
                .scheduler
                .map_parallel(repo_entries, |(repo_id, root_dir, checkout_rev)| {
                    let mut local_stats = Stats::default();
                    let outcome = session.change_source.reconcile_repo(
                        &repo_id,
                        &root_dir,
                        checkout_rev.as_deref(),
                        session.store.as_ref(),
                        &mut local_stats,
                    )?;
                    Ok((repo_id, outcome, local_stats))
                });
        let mut mode = String::from("cold");
        let mut rechecked_repos = BTreeSet::new();
        for item in reconcile_results {
            let (repo_id, outcome, local_stats) = item?;
            if repo_id == session.repo_graph.root {
                mode = outcome.mode.to_string();
            }
            if outcome.mode == "rehash_fallback" {
                rechecked_repos.insert(repo_id.clone());
                session.rechecked_ignore_repos.insert(repo_id);
            }
            mark_suspect_if_non_empty(session.store.as_ref(), &outcome.changed_keys)?;
            session
                .counters
                .files_hashed
                .fetch_add(local_stats.files_hashed, Ordering::Relaxed);
            session
                .counters
                .git_delta_paths
                .fetch_add(local_stats.git_delta_paths, Ordering::Relaxed);
            session
                .counters
                .dirty_rechecked_paths
                .fetch_add(local_stats.dirty_rechecked_paths, Ordering::Relaxed);
        }
        if !rechecked_repos.is_empty() {
            prefetch_gitignore_checks(session, &rechecked_repos)?;
        }
        let config_snapshot = Self::current_config_snapshot(session);
        let config_unchanged = !db_reloaded
            && self
                .last_config_snapshot
                .lock()
                .as_ref()
                .is_some_and(|prev| *prev == config_snapshot);
        if !config_unchanged {
            let changed_configs = session.reconcile_config_values()?;
            mark_suspect_if_non_empty(session.store.as_ref(), &changed_configs)?;
            *self.last_config_snapshot.lock() = Some(config_snapshot);
        }
        for changed in [
            session.reconcile_repo_toolchains()?,
            session.reconcile_repo_aliases()?,
            session.reconcile_host_files()?,
        ] {
            mark_suspect_if_non_empty(session.store.as_ref(), &changed)?;
        }
        Ok(mode)
    }

    fn current_config_snapshot(session: &CommandSession<'_>) -> ConfigSnapshot {
        let repo_configs = session
            .repo_graph
            .repos
            .iter()
            .map(|(repo_id, entry)| (repo_id.clone(), entry.manifest.config.clone()))
            .collect();
        (repo_configs, session.config.values.clone())
    }

    fn layered_cache(&self, repo_graph: &RepoGraph, args: &CliArgs) -> Result<LayeredCache> {
        if args.offline {
            return Ok(LayeredCache::from_shared_local(
                Arc::clone(&self.local_cache),
                None,
                false,
            ));
        }
        let repo_remote = repo_graph
            .get(&repo_graph.root)
            .and_then(|entry| entry.manifest.remote_cache.as_ref());
        let address = args
            .remote_cache
            .as_deref()
            .or_else(|| repo_remote.map(|cfg| cfg.address.as_str()));
        let Some(addr) = address else {
            if let Some((client, upload)) = &self.default_remote {
                client.clear_known_remote_blobs();
                return Ok(LayeredCache::from_shared_local(
                    Arc::clone(&self.local_cache),
                    Some(Arc::clone(client)),
                    *upload || args.remote_cache_upload,
                ));
            }
            return Ok(LayeredCache::from_shared_local(
                Arc::clone(&self.local_cache),
                None,
                false,
            ));
        };
        let use_manifest_remote = args.remote_cache.is_none();
        let upload = args.remote_cache_upload
            || (use_manifest_remote && repo_remote.is_some_and(|cfg| cfg.upload));
        let tls = use_manifest_remote && repo_remote.is_some_and(|cfg| cfg.tls);
        let key = (addr.to_string(), tls);
        let mut slot = self.remote_cache_slot.lock();
        let client = match slot.as_ref() {
            Some((existing_key, existing)) if *existing_key == key => {
                existing.clear_known_remote_blobs();
                Arc::clone(existing)
            }
            _ => {
                let connected: Arc<dyn RemoteCache> =
                    Arc::new(ReapiClient::connect(addr, "", tls)?);
                *slot = Some((key, Arc::clone(&connected)));
                connected
            }
        };
        Ok(LayeredCache::from_shared_local(
            Arc::clone(&self.local_cache),
            Some(client),
            upload,
        ))
    }
}

impl CommandSession<'_> {
    /// Returns the filesystem root for `repo_id`.
    pub fn repo_root_of(&self, repo_id: &RepoId) -> Result<PathBuf> {
        self.repo_graph
            .get(repo_id)
            .map(|entry| entry.root_dir.clone())
            .ok_or_else(|| anyhow!("unknown repository '{repo_id}'"))
    }

    /// Returns the declared `repo(name = ...)` of the root repository (or `""` if unnamed).
    pub fn root_repo_name(&self) -> &str {
        self.repo_graph
            .get(&self.repo_graph.root)
            .map(|entry| entry.manifest.name.as_str())
            .unwrap_or("")
    }

    /// Reads a config value scoped to `Some(repo)` or root-only when `repo` is `None`.
    pub fn read_config_key(
        &self,
        repo: Option<&RepoId>,
        section: &str,
        key: &str,
    ) -> Option<String> {
        match repo {
            Some(repo_id) => self.read_repo_config(repo_id, section, key),
            None => self.config.get(section, key).map(str::to_string),
        }
    }

    /// Reads a repo-scoped config key where root and CLI overrides take precedence over repo defaults.
    pub fn read_repo_config(&self, repo_id: &RepoId, section: &str, key: &str) -> Option<String> {
        self.config
            .get(section, key)
            .map(str::to_string)
            .or_else(|| {
                self.repo_graph
                    .get(repo_id)?
                    .manifest
                    .config
                    .get(section)?
                    .get(key)
                    .cloned()
            })
    }

    /// Demands `key` with exact DICE verification (`Valid` O(1), single-flight `Suspect` check, early cutoff).
    pub fn demand_node(&self, key: &Key, stack: &CallStack) -> Result<NodeRecord> {
        if let Key::TargetAnalysis { label } = key {
            return self.demand_target_analysis_iterative(label, stack);
        }
        let (rec, status) = self.scheduler.demand_verified(
            self.store.as_ref(),
            key,
            stack,
            false,
            |dep_key, dep_stack| self.demand_node(dep_key, dep_stack),
            |next_stack| self.compute_node(key, next_stack),
        )?;
        if status == DemandStatus::RecomputedCutoff
            && matches!(key, Key::ArtifactProjection { .. } | Key::TargetDecl { .. })
        {
            self.counters
                .targets_early_cutoff
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(rec)
    }

    pub(super) fn resolve_tset(&self, id: &str) -> Option<Arc<TSetNode>> {
        self.store.get_tset_node(id).ok().flatten()
    }

    /// Re-executes `Key::ActionExec` bypassing action cache lookups to repair evicted CAS outputs.
    pub fn recompute_action_bypassing_cache(
        &self,
        owner: &ConfiguredLabel,
        action_idx: u32,
        stack: &CallStack,
    ) -> Result<NodeRecord> {
        let key = Key::ActionExec {
            owner: owner.clone(),
            action_idx,
        };
        self.scheduler
            .recompute(self.store.as_ref(), &key, stack, |next_stack| {
                self.compute_action_exec(owner, action_idx, true, next_stack)
            })
    }

    pub(super) fn ensure_source_not_gitignored(&self, repo_id: &RepoId, path: &str) -> Result<()> {
        let key = (repo_id.clone(), path.to_string());
        let ignored = if let Some(cached) = self.git_ignored_checks.get(&key) {
            *cached
        } else {
            let root = self.repo_root_of(repo_id)?;
            let found = self
                .change_source
                .filter_ignored_paths(&root, &[path.to_string()])
                .contains(path);
            self.git_ignored_checks.insert(key, found);
            found
        };
        if ignored {
            bail!(
                "source input '{path}' is ignored by .gitignore; remove it from .gitignore or BUILD inputs"
            );
        }
        Ok(())
    }

    /// Resolves a repository alias relative to `repo`, returning `None` when undefined.
    pub(super) fn resolve_repo_alias_value(&self, repo: &RepoId, alias: &str) -> Option<RepoId> {
        self.repo_graph.resolve_alias(repo, alias).ok()
    }

    fn compute_node(&self, key: &Key, stack: &CallStack) -> Result<ComputedNode> {
        match key {
            Key::SourceFile { repo, path } => {
                self.new_source_paths.insert((repo.clone(), path.clone()));
                let root = self.repo_root_of(repo)?;
                let mut stats = Stats::default();
                let obs = self.change_source.observe_file(&root, path, &mut stats)?;
                self.counters
                    .files_hashed
                    .fetch_add(stats.files_hashed, Ordering::Relaxed);
                if !matches!(obs, FileObservation::Missing) {
                    self.ensure_source_not_gitignored(repo, path)?;
                }
                Ok(ComputedNode {
                    value: Value::SourceFile(obs),
                    edges: Vec::new(),
                })
            }
            Key::PackageDir { repo, pkg } => {
                let root = self.repo_root_of(repo)?;
                let obs = self.change_source.observe_dir(&root, pkg)?;
                Ok(ComputedNode {
                    value: Value::PackageDir(obs),
                    edges: Vec::new(),
                })
            }
            Key::RepoPackages { repo } => self.compute_repo_packages(repo),
            Key::ConfigValue { repo, section, key } => Ok(ComputedNode {
                value: Value::ConfigValue {
                    value: self.read_config_key(repo.as_ref(), section, key),
                },
                edges: Vec::new(),
            }),
            Key::RepoToolchains => Ok(ComputedNode {
                value: Value::RepoToolchains(self.toolchain_candidates.clone()),
                edges: Vec::new(),
            }),
            Key::RepoAlias { repo, alias } => Ok(ComputedNode {
                value: Value::RepoAlias(self.resolve_repo_alias_value(repo, alias)),
                edges: Vec::new(),
            }),
            Key::HostFile { path } => {
                let mut stats = Stats::default();
                let obs = self.cache.local().observe_host_file(path, &mut stats)?;
                self.counters
                    .files_hashed
                    .fetch_add(stats.files_hashed, Ordering::Relaxed);
                Ok(ComputedNode {
                    value: Value::HostFile(obs),
                    edges: Vec::new(),
                })
            }
            Key::BzlModule { repo, path } => self.compute_bzl_module(repo, path, stack),
            Key::BzlExport { repo, path, symbol } => {
                self.compute_bzl_export(repo, path, symbol, stack)
            }
            Key::BuildPackage { repo, pkg } => self.compute_build_package(repo, pkg, stack),
            Key::TargetDecl { label } => self.compute_target_decl(label, stack),
            Key::TargetAnalysis { .. } => {
                bail!("TargetAnalysis must be computed via demand_target_analysis_iterative")
            }
            Key::ActionExec { owner, action_idx } => {
                self.compute_action_exec(owner, *action_idx, false, stack)
            }
            Key::ArtifactProjection {
                owner,
                action_idx,
                output_short_path,
                sub_path,
            } => self.compute_artifact_projection(
                owner,
                *action_idx,
                output_short_path,
                sub_path,
                stack,
            ),
            Key::MapDiscover { owner, map_name } => {
                self.compute_map_discover(owner, map_name, stack)
            }
            Key::DynamicPlan { owner, dynamic_idx } => {
                self.compute_dynamic_plan(owner, *dynamic_idx, stack)
            }
            Key::MapItem { .. } => bail!("MapItem must be computed via test execution"),
        }
    }
}

struct SessionPolicies {
    persistence_trigger: Arc<dyn PersistenceTrigger>,
    change_source: Arc<dyn ChangeSource>,
    sandbox_mode: SandboxMode,
    upload_scope: CacheUploadScope,
    config: ConfigContext,
}

fn prefetch_gitignore_checks(session: &CommandSession<'_>, repos: &BTreeSet<RepoId>) -> Result<()> {
    let mut by_repo: BTreeMap<RepoId, Vec<String>> = BTreeMap::new();
    for record in session.store.list_nodes_by_kind(KeyKind::SourceFile)? {
        if let Ok(Key::SourceFile { repo, path }) = Key::decode(&record.key)
            && repos.contains(&repo)
        {
            by_repo.entry(repo).or_default().push(path);
        }
    }
    for (repo_id, paths) in by_repo {
        let root = session.repo_root_of(&repo_id)?;
        let ignored = session.change_source.filter_ignored_paths(&root, &paths);
        for path in paths {
            let is_ignored = ignored.contains(&path);
            session
                .git_ignored_checks
                .insert((repo_id.clone(), path), is_ignored);
        }
    }
    Ok(())
}

fn mark_suspect_if_non_empty(store: &dyn GraphStore, changed: &[Vec<u8>]) -> Result<()> {
    if !changed.is_empty() {
        store.mark_downstream_suspect(changed)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit_engine.rs"]
mod tests;
