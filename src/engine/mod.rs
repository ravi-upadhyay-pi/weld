pub mod analysis;
pub mod artifacts;
pub mod loading;
pub mod query;
pub mod scheduler;
pub mod testing;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use dashmap::DashMap;
use dashmap::DashSet;
use starlark::environment::FrozenModule;

use crate::cache::LayeredCache;
use crate::cache::local::LocalCache;
use crate::cache::reapi::ReapiClient;
use crate::changes::ChangeSource;
use crate::changes::DefaultChangeSource;
use crate::changes::find_repo_root;
use crate::changes::refresh_ignored_inputs;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::config::ConfigContext;
use crate::engine::query::eval_uquery;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::Scheduler;
use crate::engine::testing::TestOptions;
use crate::fs_util::remove_if_exists;
use crate::model::CanonicalProviderId;
use crate::model::CommandOutput;
use crate::model::ConfiguredLabel;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::RepoId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::Value;
use crate::model::label::infer_current_package;
use crate::repo::DefaultRepoResolver;
use crate::repo::RepoGraph;
use crate::repo::RepoResolver;
use crate::repo::ResolveOptions;
use crate::repo::git_fetch::GitCache;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::LockedRepo;
use crate::repo::manifest::format_lock_file;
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
    pub producer_key: String,
    pub rel_path: String,
}

impl fmt::Display for EvictionDigestChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CAS eviction recovery changed output digest for '{}' ({})",
            self.producer_key, self.rel_path
        )
    }
}

impl Error for EvictionDigestChanged {}

/// Active Weld build/test/run/query session owning the scheduler, graph store, and caches.
pub struct Session {
    pub root_repo_dir: PathBuf,
    pub out_dir: PathBuf,
    pub exec_tmp_root: PathBuf,
    pub repo_graph: RepoGraph,
    pub config: ConfigContext,
    pub store: Arc<dyn GraphStore>,
    pub cache: LayeredCache,
    pub change_source: Arc<dyn ChangeSource>,
    pub scheduler: Scheduler,
    pub bzl_cache: DashMap<(RepoId, String), FrozenModule>,
    pub recovered_producers: DashSet<String>,
    pub counters: EngineCounters,
    pub baseline_mode: String,
}

/// Executes a parsed CLI command against a fresh `Session`.
pub fn execute(args: &CliArgs, cwd: &Path) -> Result<CommandOutput> {
    let start = Instant::now();
    let repo_root = find_repo_root(args.repo_override.as_deref(), cwd)?;
    if matches!(args.command, Command::Clean) {
        return run_clean(&repo_root, start);
    }
    if matches!(args.command, Command::Lock) {
        return run_lock(&repo_root, args, start);
    }
    let session = Session::open(&repo_root, args)?;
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
        Command::Clean | Command::Lock | Command::State(_) => unreachable!(),
    };
    let mut output = match outcome {
        Ok(res) => res,
        Err(err) => failed_output(command_name(&args.command), format!("{err:#}")),
    };
    if should_commit(&args.command, &output) {
        for (repo_id, entry) in &session.repo_graph.repos {
            refresh_ignored_inputs(repo_id, &entry.root_dir, session.store.as_ref())?;
        }
        session.store.commit()?;
    }
    session.finalize_stats(&mut output.stats, start);
    Ok(output)
}

impl Session {
    /// Opens a session rooted at `repo_root`, reconciling filesystem, config, and host file deltas.
    pub fn open(repo_root: &Path, args: &CliArgs) -> Result<Self> {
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
        let graph_db_path = out_dir.join("graph.db");
        let store: Arc<dyn GraphStore> = Arc::new(GraphSession::open(
            &graph_db_path,
            &canonical_root.to_string_lossy(),
        )?);
        let local_cache = LocalCache::open(&out_dir)?;
        let cache = build_layered_cache(local_cache, &repo_graph, args)?;
        let change_source: Arc<dyn ChangeSource> = Arc::new(DefaultChangeSource);
        let jobs = args.jobs.unwrap_or_else(|| {
            std::thread::available_parallelism()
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
            store,
            cache,
            change_source,
            scheduler,
            bzl_cache: DashMap::new(),
            recovered_producers: DashSet::new(),
            counters: EngineCounters::default(),
            baseline_mode: "cold".to_string(),
        };
        let mut mode = String::from("cold");
        let mut changed_keys = Vec::new();
        let mut reconcile_stats = Stats::default();
        for (repo_id, entry) in &session.repo_graph.repos {
            let outcome = session.change_source.reconcile_repo(
                repo_id,
                &entry.root_dir,
                session.store.as_ref(),
                &mut reconcile_stats,
            )?;
            if repo_id == &session.repo_graph.root {
                mode = outcome.mode.to_string();
            }
            changed_keys.extend(outcome.changed_keys);
        }
        session
            .counters
            .files_hashed
            .fetch_add(reconcile_stats.files_hashed, Ordering::Relaxed);
        session
            .counters
            .git_delta_paths
            .fetch_add(reconcile_stats.git_delta_paths, Ordering::Relaxed);
        session
            .counters
            .dirty_rechecked_paths
            .fetch_add(reconcile_stats.dirty_rechecked_paths, Ordering::Relaxed);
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

    /// Demands `key` with exact DICE verification (`Valid` O(1), `Suspect` edge check, early cutoff).
    pub fn demand_node(&self, key: &Key, stack: &CallStack) -> Result<NodeRecord> {
        if let Key::TargetAnalysis { label } = key {
            return self.demand_target_analysis_iterative(label, stack);
        }
        let encoded = key.encode();
        if let Some(existing) = self.store.get_node(&encoded)? {
            if existing.state == NodeState::Valid && existing.value.is_some() {
                if matches!(key, Key::TargetAnalysis { .. }) {
                    self.counters
                        .targets_skipped_clean
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Ok(existing);
            }
            if existing.state == NodeState::Suspect
                && let Some(promoted) = self.scheduler.try_verify_suspect(
                    self.store.as_ref(),
                    &existing,
                    stack,
                    |dep_key, dep_stack| self.demand_node(dep_key, dep_stack),
                )?
            {
                if matches!(key, Key::TargetAnalysis { .. }) {
                    self.counters
                        .targets_skipped_clean
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Ok(promoted);
            }
        }
        let prev_rev = self
            .store
            .get_node(&encoded)?
            .map(|rec| (rec.value_rev, rec.value));
        let rec = self
            .scheduler
            .demand(self.store.as_ref(), key, stack, false, |child_stack| {
                self.compute_node(key, child_stack)
            })?;
        if let Some((old_rev, Some(_))) = prev_rev
            && rec.value_rev == old_rev
            && matches!(
                key,
                Key::ArtifactProjection { .. }
                    | Key::TargetAnalysis { .. }
                    | Key::TargetDecl { .. }
            )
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
            .recompute(self.store.as_ref(), key, stack, |child_stack| {
                self.compute_node(key, child_stack)
            })
    }

    fn compute_node(&self, key: &Key, stack: &CallStack) -> Result<ComputedNode> {
        match key {
            Key::SourceFile { repo, path } => {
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
                let obs = self.change_source.observe_dir(&root, pkg)?;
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
                let obs = crate::changes::observe_file(
                    Path::new("/"),
                    path.trim_start_matches('/'),
                    &mut stats,
                )?;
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
            Key::TargetAnalysis { label } => self.compute_target_analysis(label, stack),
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
            Key::MapItem { .. } => bail!("MapItem must be computed via test execution"),
            Key::DynamicPlan { .. } => bail!("DynamicPlan is not yet implemented"),
        }
    }

    fn run_build(&self, raw_targets: &[String], current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let expanded =
            self.expand_patterns(raw_targets, &self.repo_graph.root, current_pkg, &stack)?;
        let single_explicit =
            raw_targets.len() == 1 && expanded.len() == 1 && !raw_targets[0].contains("...");
        let config_id = self.target_config_id();
        let mut built_targets = Vec::new();
        let mut materialized = Vec::new();
        for (label, subtarget) in expanded {
            let configured = ConfiguredLabel {
                target: label.clone(),
                config: config_id.clone(),
            };
            let (outputs, incompatible) = self.run_with_eviction_retry(|| {
                self.build_and_materialize_target(&configured, subtarget.as_deref(), &stack)
            })?;
            if incompatible {
                if single_explicit {
                    bail!(
                        "target '{}' is incompatible with the target platform",
                        label.canonical()
                    );
                }
                continue;
            }
            built_targets.push(match subtarget {
                Some(sub) => format!("{}[{sub}]", label.canonical()),
                None => label.canonical(),
            });
            materialized.extend(outputs);
        }
        Ok(CommandOutput {
            command: "build".to_string(),
            ok: true,
            error: None,
            targets: built_targets,
            materialized,
            test_reports: Vec::new(),
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    fn run_test(
        &self,
        raw_targets: &[String],
        current_pkg: &str,
        options: &TestOptions,
    ) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let mut labels = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for raw in raw_targets {
            let is_wildcard = raw.contains("...") || raw.ends_with(":all");
            let expanded = self.expand_patterns(
                std::slice::from_ref(raw),
                &self.repo_graph.root,
                current_pkg,
                &stack,
            )?;
            for (label, _) in expanded {
                if is_wildcard {
                    let (decl, _) = self.demand_target_decl(&label, &stack)?;
                    if !decl.is_test {
                        continue;
                    }
                }
                if seen.insert(label.canonical()) {
                    labels.push(label);
                }
            }
        }
        let test_labels = self.expand_test_targets(&labels, &stack)?;
        let mut reports = Vec::new();
        let mut all_ok = true;
        for label in &test_labels {
            let report =
                self.run_with_eviction_retry(|| self.execute_test_target(label, options, &stack))?;
            all_ok &= report.passed;
            reports.push(report);
        }
        Ok(CommandOutput {
            command: "test".to_string(),
            ok: all_ok,
            error: None,
            targets: test_labels.iter().map(ToString::to_string).collect(),
            materialized: Vec::new(),
            test_reports: reports,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    fn run_executable(
        &self,
        raw_target: &str,
        current_pkg: &str,
        run_args: &[String],
        caller_cwd: &Path,
    ) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let expanded = self.expand_patterns(
            std::slice::from_ref(&raw_target.to_string()),
            &self.repo_graph.root,
            current_pkg,
            &stack,
        )?;
        let Some((label, subtarget)) = expanded.into_iter().next() else {
            bail!("target '{raw_target}' not found");
        };
        let configured = ConfiguredLabel {
            target: label.clone(),
            config: self.target_config_id(),
        };
        let (analysis, _) = self.demand_target_analysis(&configured, &stack)?;
        let providers = self.select_subtarget_providers(&label, subtarget.as_deref(), &analysis)?;
        let Some(run_info) = providers.get(&CanonicalProviderId::run_info()) else {
            bail!(
                "target '{}' has no runnable executable (missing RunInfo)",
                label.canonical()
            );
        };
        let Some(ProviderValue::CmdArgs(cmd_spec)) = run_info.get("args") else {
            bail!("target '{}' has invalid RunInfo.args", label.canonical());
        };
        let (materialized, _) = self.run_with_eviction_retry(|| {
            self.build_and_materialize_target(&configured, subtarget.as_deref(), &stack)
        })?;
        let argv = crate::exec::local::render_cmd_args(cmd_spec, &self.root_repo_dir)?;
        let (program, fixed_args) = argv.split_first().ok_or_else(|| {
            anyhow!(
                "executable '{}' expanded to empty command",
                label.canonical()
            )
        })?;
        let prog_path = if Path::new(program).is_absolute() {
            PathBuf::from(program)
        } else {
            self.root_repo_dir.join(program)
        };
        let mut cmd = ProcessCommand::new(&prog_path);
        cmd.args(fixed_args).args(run_args).current_dir(caller_cwd);
        let status = cmd.status()?;
        let code = status.code().unwrap_or(1);
        Ok(CommandOutput {
            command: "run".to_string(),
            ok: code == 0,
            error: None,
            targets: vec![label.canonical()],
            materialized,
            test_reports: Vec::new(),
            run_exit_code: Some(code),
            stats: Stats::default(),
        })
    }

    fn run_uquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let results = eval_uquery(self, expr, &self.repo_graph.root, current_pkg, &stack)?;
        Ok(CommandOutput {
            command: "uquery".to_string(),
            ok: true,
            error: None,
            targets: results,
            materialized: Vec::new(),
            test_reports: Vec::new(),
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    fn run_with_eviction_retry<T>(&self, mut action: impl FnMut() -> Result<T>) -> Result<T> {
        const MAX_RETRIES: usize = 4;
        for attempt in 0..=MAX_RETRIES {
            match action() {
                Ok(val) => return Ok(val),
                Err(err) => {
                    if let Some(changed) = err.downcast_ref::<EvictionDigestChanged>()
                        && attempt < MAX_RETRIES
                    {
                        self.store
                            .mark_downstream_suspect(std::slice::from_ref(&changed.producer_key))?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        unreachable!()
    }

    fn reconcile_config_values(&self) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        for encoded in self.store.list_keys_by_kind("config_value")? {
            let Ok(Key::ConfigValue { section, key }) = Key::decode(&encoded) else {
                continue;
            };
            let current = self.config.get(&section, &key).map(str::to_string);
            let k = Key::ConfigValue { section, key };
            if self
                .store
                .update_observation_if_changed(&k, Value::ConfigValue { value: current })?
                .is_some()
            {
                changed.push(encoded);
            }
        }
        Ok(changed)
    }

    fn reconcile_host_files(&self) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        let mut stats = Stats::default();
        for encoded in self.store.list_keys_by_kind("host_file")? {
            let Ok(Key::HostFile { path }) = Key::decode(&encoded) else {
                continue;
            };
            let obs = crate::changes::observe_file(
                Path::new("/"),
                path.trim_start_matches('/'),
                &mut stats,
            )?;
            let k = Key::HostFile { path };
            if self
                .store
                .update_observation_if_changed(&k, Value::HostFile(obs))?
                .is_some()
            {
                changed.push(encoded);
            }
        }
        self.counters
            .files_hashed
            .fetch_add(stats.files_hashed, Ordering::Relaxed);
        Ok(changed)
    }

    fn finalize_stats(&self, stats: &mut Stats, start: Instant) {
        stats.schema_version = SCHEMA_VERSION;
        stats.semantics_version = SEMANTICS_VERSION;
        stats.run_id = self.store.run_id();
        stats.cold_start = self.store.is_cold_start();
        stats.baseline_mode = self.baseline_mode.clone();
        stats.files_hashed = self.counters.files_hashed.load(Ordering::Relaxed);
        stats.git_delta_paths = self.counters.git_delta_paths.load(Ordering::Relaxed);
        stats.dirty_rechecked_paths = self.counters.dirty_rechecked_paths.load(Ordering::Relaxed);
        stats.starlark_build_evals = self.counters.starlark_build_evals.load(Ordering::Relaxed);
        stats.starlark_bzl_evals = self.counters.starlark_bzl_evals.load(Ordering::Relaxed);
        stats.targets_analyzed = self.counters.targets_analyzed.load(Ordering::Relaxed);
        stats.targets_skipped_clean = self.counters.targets_skipped_clean.load(Ordering::Relaxed);
        stats.targets_early_cutoff = self.counters.targets_early_cutoff.load(Ordering::Relaxed);
        stats.actions_executed = self.counters.actions_executed.load(Ordering::Relaxed);
        stats.action_cache_lookups = self.counters.action_cache_lookups.load(Ordering::Relaxed);
        stats.action_cache_hits = self.counters.action_cache_hits.load(Ordering::Relaxed);
        stats.map_items_executed = self.counters.map_items_executed.load(Ordering::Relaxed);
        stats.map_items_reused = self.counters.map_items_reused.load(Ordering::Relaxed);
        stats.map_items_failed = self.counters.map_items_failed.load(Ordering::Relaxed);
        stats.map_batches_executed = self.counters.map_batches_executed.load(Ordering::Relaxed);
        stats.cas_evictions_recovered = self
            .counters
            .cas_evictions_recovered
            .load(Ordering::Relaxed);
        stats.artifacts_materialized = self.counters.artifacts_materialized.load(Ordering::Relaxed);
        stats.duration_ms = start.elapsed().as_millis() as u64;
        self.store.apply_stats(stats);
    }
}

fn build_layered_cache(
    local: LocalCache,
    repo_graph: &RepoGraph,
    args: &CliArgs,
) -> Result<LayeredCache> {
    if args.offline {
        return Ok(LayeredCache::local_only(local));
    }
    let repo_remote = repo_graph
        .get(&repo_graph.root)
        .and_then(|entry| entry.manifest.remote_cache.as_ref());
    let address = args
        .remote_cache
        .as_deref()
        .or_else(|| repo_remote.map(|cfg| cfg.address.as_str()));
    let Some(addr) = address else {
        return Ok(LayeredCache::local_only(local));
    };
    let upload = args.remote_cache_upload || repo_remote.is_some_and(|cfg| cfg.upload);
    let tls = repo_remote.is_some_and(|cfg| cfg.tls);
    let client = ReapiClient::connect(addr, "", tls)?;
    Ok(LayeredCache::with_remote(local, client, upload))
}

fn parse_repo_overrides(raw: &[String]) -> Result<BTreeMap<String, PathBuf>> {
    let mut overrides = BTreeMap::new();
    for entry in raw {
        let (repo, path) = entry
            .split_once('=')
            .filter(|(r, p)| !r.is_empty() && !p.is_empty())
            .ok_or_else(|| anyhow!("invalid --override '{entry}': expected 'REPO=PATH'"))?;
        overrides.insert(repo.to_string(), PathBuf::from(path));
    }
    Ok(overrides)
}

fn run_clean(repo_root: &Path, start: Instant) -> Result<CommandOutput> {
    let out_dir = repo_root.join("weld-out");
    if out_dir.is_symlink() {
        bail!(
            "refusing to remove symlinked output dir {}",
            out_dir.display()
        );
    }
    remove_if_exists(&out_dir)?;
    Ok(CommandOutput {
        command: "clean".to_string(),
        ok: true,
        error: None,
        targets: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        run_exit_code: None,
        stats: Stats {
            schema_version: SCHEMA_VERSION,
            semantics_version: SEMANTICS_VERSION,
            duration_ms: start.elapsed().as_millis() as u64,
            ..Stats::default()
        },
    })
}

fn run_lock(repo_root: &Path, args: &CliArgs, start: Instant) -> Result<CommandOutput> {
    let git_cache = GitCache::default_location()?;
    let resolver = DefaultRepoResolver::new(git_cache);
    let overrides = parse_repo_overrides(&args.repo_overrides)?;
    let graph = resolver.resolve(
        repo_root,
        &ResolveOptions {
            locked: false,
            offline: args.offline,
            trusted_branch_fetch: true,
            current_branch: None,
            overrides,
        },
    )?;
    let mut locked = Vec::new();
    for (id, entry) in &graph.repos {
        if id.is_root() {
            continue;
        }
        let Some(rev) = &entry.rev else {
            continue;
        };
        locked.push(LockedRepo {
            name: id.as_str().to_string(),
            origin: entry.canonical_origin.clone(),
            subdir: None,
            rev: rev.clone(),
        });
    }
    let formatted = format_lock_file(&LockFile { repos: locked });
    fs::write(repo_root.join("REPO.lock"), formatted)?;
    Ok(CommandOutput {
        command: "lock".to_string(),
        ok: true,
        error: None,
        targets: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        run_exit_code: None,
        stats: Stats {
            schema_version: SCHEMA_VERSION,
            semantics_version: SEMANTICS_VERSION,
            duration_ms: start.elapsed().as_millis() as u64,
            ..Stats::default()
        },
    })
}

fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Build { .. } => "build",
        Command::Test { .. } => "test",
        Command::Run { .. } => "run",
        Command::Uquery { .. } => "uquery",
        Command::Clean => "clean",
        Command::Lock => "lock",
        Command::State(_) => "state",
    }
}

fn should_commit(cmd: &Command, output: &CommandOutput) -> bool {
    match cmd {
        Command::Build { .. } | Command::Run { .. } => output.ok,
        Command::Test { .. } => !output.test_reports.is_empty(),
        Command::Uquery { .. } | Command::Clean | Command::Lock | Command::State(_) => false,
    }
}

fn failed_output(command: &str, error: String) -> CommandOutput {
    CommandOutput {
        command: command.to_string(),
        ok: false,
        error: Some(error),
        targets: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        run_exit_code: None,
        stats: Stats::default(),
    }
}

#[cfg(test)]
#[path = "../../tests/unit_engine.rs"]
mod tests;
