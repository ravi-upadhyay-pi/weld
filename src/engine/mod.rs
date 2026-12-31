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

use crate::cache::LayeredCache;
use crate::cache::local::LocalCache;
use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::find_repo_root;
use crate::changes::refresh_ignored_inputs;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::progress::ProgressReporter;
use crate::config::ConfigContext;
use crate::config::ConfigId;
use crate::config::toolchain::ToolchainRegistry;
use crate::engine::commands::build_layered_cache;
use crate::engine::commands::failed_output;
use crate::engine::commands::parse_repo_overrides;
use crate::engine::commands::run_clean;
use crate::engine::commands::run_lock;
use crate::engine::commands::should_commit;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::DemandStatus;
use crate::engine::scheduler::Scheduler;
use crate::engine::scheduler::SlotError;
use crate::engine::testing::TestOptions;
use crate::model::CanonicalLabel;
use crate::model::CommandOutput;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::RepoId;
use crate::model::Stats;
use crate::model::Value;
use crate::model::label::infer_current_package;
use crate::repo::DefaultRepoResolver;
use crate::repo::RepoGraph;
use crate::repo::RepoResolver;
use crate::repo::ResolveOptions;
use crate::repo::git_fetch::GitCache;
use crate::store::GraphSession;
use crate::store::GraphStore;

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

/// Frozen `.bzl` or `.json` module paired with all top-level binding names (including private).
#[derive(Debug, Clone)]
pub struct CachedBzlModule {
    pub module: FrozenModule,
    pub names: Arc<[String]>,
}

/// Active Weld build/test/run/query session owning the scheduler, graph store, and caches.
pub struct Session {
    pub root_repo_dir: PathBuf,
    pub out_dir: PathBuf,
    pub exec_tmp_root: PathBuf,
    pub repo_graph: RepoGraph,
    pub config: ConfigContext,
    pub target_config_id: ConfigId,
    pub exec_config_id: ConfigId,
    pub toolchain_candidates: Vec<CanonicalLabel>,
    pub toolchain_registry: OnceLock<ToolchainRegistry>,
    pub store: Arc<dyn GraphStore>,
    pub cache: LayeredCache,
    pub change_source: Arc<dyn ChangeSource>,
    pub scheduler: Scheduler,
    pub bzl_cache: DashMap<(RepoId, String), CachedBzlModule>,
    pub recovery_slots: DashMap<Vec<u8>, RecoverySlot>,
    pub materialize_locks: DashMap<PathBuf, Arc<Mutex<()>>>,
    pub dirty_or_new_source_repos: DashSet<RepoId>,
    pub counted_clean_targets: DashSet<Vec<u8>>,
    pub counters: EngineCounters,
    pub baseline_mode: String,
    pub progress: ProgressReporter,
}

/// Executes a parsed CLI command against a fresh `Session` without terminal progress output.
pub fn execute(args: &CliArgs, cwd: &Path) -> Result<CommandOutput> {
    execute_with_progress(args, cwd, &ProgressReporter::disabled())
}

/// Executes a parsed CLI command against a fresh `Session`, reporting progress to `progress`.
pub fn execute_with_progress(
    args: &CliArgs,
    cwd: &Path,
    progress: &ProgressReporter,
) -> Result<CommandOutput> {
    let start = Instant::now();
    let repo_root = find_repo_root(args.repo_override.as_deref(), cwd)?;
    if matches!(args.command, Command::Clean) {
        return run_clean(&repo_root, start);
    }
    if matches!(args.command, Command::Lock) {
        return run_lock(&repo_root, args, start);
    }
    progress.set_phase("Resolving");
    let session = Session::open_with_progress(&repo_root, args, progress.clone())?;
    let current_pkg = infer_current_package(&repo_root, cwd);
    let outcome = match &args.command {
        Command::Build { targets, .. } => session.run_build(targets, &current_pkg),
        Command::Test {
            targets,
            case_filter,
            filter,
            rerun,
        } => session.run_test(
            targets,
            &current_pkg,
            &TestOptions {
                case_filter: case_filter.clone(),
                substring_filter: filter.clone(),
                rerun: *rerun,
            },
        ),
        Command::Run {
            target,
            args: run_args,
        } => session.run_executable(target, &current_pkg, run_args, cwd),
        Command::Uquery { expr } => session.run_uquery(expr, &current_pkg),
        Command::Clean
        | Command::Lock
        | Command::Repo(_)
        | Command::Workspace(_)
        | Command::State(_) => unreachable!(),
    };
    let mut output = match outcome {
        Ok(res) => res,
        Err(err) => failed_output(commands::command_name(&args.command), format!("{err:#}")),
    };
    if should_commit(&args.command, &output) {
        for (repo_id, entry) in &session.repo_graph.repos {
            if session.dirty_or_new_source_repos.contains(repo_id) {
                refresh_ignored_inputs(repo_id, &entry.root_dir, session.store.as_ref())?;
            }
        }
        session.cache.local().flush_stamps()?;
        session.store.commit()?;
    }
    session.finalize_stats(&mut output.stats, start);
    Ok(output)
}

impl Session {
    /// Opens a session rooted at `repo_root` without terminal progress output.
    pub fn open(repo_root: &Path, args: &CliArgs) -> Result<Self> {
        Self::open_with_progress(repo_root, args, ProgressReporter::disabled())
    }

    /// Opens a session rooted at `repo_root`, reconciling filesystem, config, and host file deltas.
    pub fn open_with_progress(
        repo_root: &Path,
        args: &CliArgs,
        progress: ProgressReporter,
    ) -> Result<Self> {
        let canonical_root = fs::canonicalize(repo_root)?;
        let out_dir = canonical_root.join("weld-out");
        let exec_tmp_root = out_dir.join("exec");
        fs::create_dir_all(&exec_tmp_root)?;
        let overrides = parse_repo_overrides(&args.repo_overrides)?;
        let git_cache = GitCache::default_location()?;
        let resolver = DefaultRepoResolver::new(git_cache);
        let repo_graph = resolver.resolve(
            &canonical_root,
            &ResolveOptions {
                locked: args.locked,
                offline: args.offline,
                trusted_branch_fetch: false,
                current_branch: None,
                overrides,
            },
        )?;
        let toolchain_candidates = repo_graph.toolchain_order()?;
        let config_values = repo_graph
            .get(&repo_graph.root)
            .map(|root_entry| root_entry.manifest.config.clone())
            .unwrap_or_default();
        let mut cli_config_overrides = Vec::new();
        for raw in &args.config_overrides {
            cli_config_overrides.push(ConfigContext::parse_override(raw)?);
        }
        let config = ConfigContext::from_host_and_values(config_values)
            .with_overrides(&cli_config_overrides);
        let target_config_id = config.config_id();
        let exec_config_id = config.for_exec().config_id();
        let graph_db_path = out_dir.join("graph.db");
        let store: Arc<dyn GraphStore> = Arc::new(GraphSession::open(
            &graph_db_path,
            &canonical_root.to_string_lossy(),
        )?);
        let local_cache = LocalCache::open(&out_dir)?;
        let cache = build_layered_cache(local_cache, &repo_graph, args)?;
        let change_source: Arc<dyn ChangeSource> = Arc::new(DefaultChangeSource);
        let jobs = args.jobs.unwrap_or_else(|| {
            thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(4)
        });
        let scheduler = Scheduler::new(jobs)?;
        let session = Self {
            root_repo_dir: canonical_root,
            out_dir,
            exec_tmp_root,
            repo_graph,
            config,
            target_config_id,
            exec_config_id,
            toolchain_candidates,
            toolchain_registry: OnceLock::new(),
            store,
            cache,
            change_source,
            scheduler,
            bzl_cache: DashMap::new(),
            recovery_slots: DashMap::new(),
            materialize_locks: DashMap::new(),
            dirty_or_new_source_repos: DashSet::new(),
            counted_clean_targets: DashSet::new(),
            counters: EngineCounters::default(),
            baseline_mode: "cold".to_string(),
            progress,
        };
        let repo_entries: Vec<(RepoId, PathBuf, Option<String>, Vec<String>)> = session
            .repo_graph
            .repos
            .iter()
            .map(|(repo_id, entry)| {
                (
                    repo_id.clone(),
                    entry.root_dir.clone(),
                    entry.rev.clone(),
                    entry.manifest.ignore.clone(),
                )
            })
            .collect();
        let reconcile_results = session.scheduler.map_parallel(
            repo_entries,
            |(repo_id, root_dir, checkout_rev, ignore)| {
                let mut local_stats = Stats::default();
                let outcome = session.change_source.reconcile_repo(
                    &repo_id,
                    &root_dir,
                    checkout_rev.as_deref(),
                    &ignore,
                    session.store.as_ref(),
                    &mut local_stats,
                )?;
                Ok((repo_id, outcome, local_stats))
            },
        );
        let mut mode = String::from("cold");
        let mut changed_keys = Vec::new();
        for item in reconcile_results {
            let (repo_id, outcome, local_stats) = item?;
            if repo_id == session.repo_graph.root {
                mode = outcome.mode.to_string();
            }
            if !outcome.changed_keys.is_empty()
                || matches!(outcome.mode, "cold" | "rehash_fallback")
            {
                session.dirty_or_new_source_repos.insert(repo_id);
            }
            changed_keys.extend(outcome.changed_keys);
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
        changed_keys.extend(session.reconcile_config_values()?);
        changed_keys.extend(session.reconcile_host_files()?);
        if !changed_keys.is_empty() {
            session.store.mark_downstream_suspect(&changed_keys)?;
        }
        Ok(Self {
            baseline_mode: mode,
            ..session
        })
    }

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

    /// Returns the configured `repo(ignore = ...)` patterns for `repo_id`.
    pub fn repo_ignore(&self, repo_id: &RepoId) -> &[String] {
        self.repo_graph
            .get(repo_id)
            .map(|entry| entry.manifest.ignore.as_slice())
            .unwrap_or(&[])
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

    /// Forces recomputation of `key` (used during CAS eviction recovery).
    pub fn recompute_node(&self, key: &Key, stack: &CallStack) -> Result<NodeRecord> {
        self.scheduler
            .recompute(self.store.as_ref(), key, stack, |next_stack| {
                self.compute_node(key, next_stack)
            })
    }

    fn compute_node(&self, key: &Key, stack: &CallStack) -> Result<ComputedNode> {
        match key {
            Key::SourceFile { repo, path } => {
                self.dirty_or_new_source_repos.insert(repo.clone());
                let root = self.repo_root_of(repo)?;
                let mut stats = Stats::default();
                let obs = self.change_source.observe_file(&root, path, &mut stats)?;
                self.counters
                    .files_hashed
                    .fetch_add(stats.files_hashed, Ordering::Relaxed);
                Ok(ComputedNode {
                    value: Value::SourceFile(obs),
                    edges: Vec::new(),
                })
            }
            Key::PackageDir { repo, pkg } => {
                let root = self.repo_root_of(repo)?;
                let obs = self
                    .change_source
                    .observe_dir(&root, pkg, self.repo_ignore(repo))?;
                Ok(ComputedNode {
                    value: Value::PackageDir(obs),
                    edges: Vec::new(),
                })
            }
            Key::RepoPackages { repo } => self.compute_repo_packages(repo),
            Key::ConfigValue { section, key } => Ok(ComputedNode {
                value: Value::ConfigValue {
                    value: self.config.get(section, key).map(str::to_string),
                },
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
            Key::BuildPackage { repo, pkg } => self.compute_build_package(repo, pkg, stack),
            Key::TargetDecl { label } => self.compute_target_decl(label, stack),
            Key::TargetAnalysis { .. } => {
                bail!("TargetAnalysis must be computed via demand_target_analysis_iterative")
            }
            Key::ActionExec { owner, action_idx } => {
                self.compute_action_exec(owner, *action_idx, stack)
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

#[cfg(test)]
#[path = "../../tests/unit_engine.rs"]
mod tests;
