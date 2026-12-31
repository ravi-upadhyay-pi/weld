use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use starlark::environment::FrozenModule;

use crate::cas::Cas;
use crate::cas::hash_file;
use crate::cas::sha256_hex;
use crate::changes::discover_repo_packages;
use crate::changes::find_repo_root;
use crate::changes::is_git_ignored;
use crate::changes::observe_dir;
use crate::changes::observe_file;
use crate::changes::reconcile;
use crate::cli::CliArgs;
use crate::cli::Command as CliCommand;
use crate::executor::StagedInput;
use crate::executor::compute_action_digest;
use crate::executor::compute_map_item_digest;
use crate::executor::is_abs_host_path;
use crate::executor::load_safe_source_input;
use crate::executor::run_discover;
use crate::executor::run_genrule;
use crate::executor::run_single_test;
use crate::executor::run_test_batch;
use crate::executor::unwrap_location_ref;
use crate::executor::verdict_from_batch_entry;
use crate::label::LabelRef;
use crate::label::TargetLabel;
use crate::label::TargetPattern;
use crate::label::infer_current_package;
use crate::label::normalize_rel_path;
use crate::label::parent_rel_dir;
use crate::model::Artifact;
use crate::model::CommandOutput;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::MapDiscoverValue;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::TargetBuildValue;
use crate::model::TargetDecl;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::Value;
use crate::starlark_eval::eval_build_file;
use crate::starlark_eval::eval_bzl_module;
use crate::starlark_eval::parse_module;
use crate::store::GraphStore;

const MAP_NAME_CASES: &str = "cases";

/// Executes a parsed CLI command against a fresh engine session.
pub fn execute(cli: &CliArgs, cwd: &Path) -> Result<CommandOutput> {
    let start = Instant::now();
    let repo_root = find_repo_root(cli.repo_override.as_deref(), cwd)?;
    let canon_repo_root = repo_root.canonicalize()?;
    let current_package = infer_current_package(&canon_repo_root, cwd);
    let state_dir = repo_root.join("weld-out").join("state");
    let out_dir = repo_root.join("weld-out").join("out");
    let scratch_root = state_dir.join("scratch");
    let cas = Cas::open(&state_dir)?;
    let store = GraphStore::open(
        &state_dir.join("graph.db"),
        &canon_repo_root.to_string_lossy(),
    )?;
    let stats = Stats {
        schema_version: SCHEMA_VERSION,
        semantics_version: SEMANTICS_VERSION,
        run_id: store.run_id,
        cold_start: store.cold_start,
        ..Stats::default()
    };
    let mut engine = Engine {
        repo_root,
        canon_repo_root,
        out_dir,
        scratch_root,
        cas,
        store,
        stats,
        bzl_cache: HashMap::new(),
        host_file_cache: HashMap::new(),
        active_stack: Vec::new(),
        active_set: HashSet::new(),
        recovered_producers: HashSet::new(),
        run_test_rerun: false,
    };
    let reconciled = reconcile(&engine.repo_root, &mut engine.store, &mut engine.stats)?;
    engine.stats.baseline_mode = reconciled.mode.to_string();
    let mut changed_keys = reconciled.changed_keys;
    changed_keys.extend(engine.recheck_host_files()?);
    if !changed_keys.is_empty() {
        engine
            .store
            .mark_downstream_suspect(&changed_keys, &mut engine.stats)?;
    }
    if let CliCommand::Run { target, args } = &cli.command {
        let prepared = engine.prepare_run(target, &current_package);
        let commit_res = if prepared.is_ok() {
            engine.store.commit(&mut engine.stats)
        } else {
            Ok(false)
        };
        let mut stats = std::mem::take(&mut engine.stats);
        // Release the SQLite write lock and connection before running the user program.
        drop(engine);
        let output = match (prepared, commit_res) {
            (Ok((label, materialized, exe_path)), Ok(_)) => {
                run_prepared_executable(&label, materialized, &exe_path, args, cli.json)?
            }
            (Err(err), _) => CommandOutput {
                command: "run".to_string(),
                ok: false,
                error: Some(format!("{err:#}")),
                targets: Vec::new(),
                materialized: Vec::new(),
                test_reports: Vec::new(),
                run_exit_code: None,
                stats: Stats::default(),
            },
            (Ok(_), Err(commit_err)) => return Err(commit_err),
        };
        stats.duration_ms = start.elapsed().as_millis() as u64;
        return Ok(CommandOutput { stats, ..output });
    }
    let command_name = match &cli.command {
        CliCommand::Build { .. } => "build",
        CliCommand::Test { .. } => "test",
        CliCommand::Run { .. } | CliCommand::State(_) => unreachable!(),
    };
    let outcome = match &cli.command {
        CliCommand::Build { targets } => {
            let first = engine.cmd_build(targets, &current_package);
            match first {
                Err(err) => {
                    if let Some(evicted) = err.downcast_ref::<EvictionDigestChanged>() {
                        // Bounded single retry in a consistent revision after marking dependents suspect.
                        engine.store.mark_downstream_suspect(
                            std::slice::from_ref(&evicted.producer_key),
                            &mut engine.stats,
                        )?;
                        engine.cmd_build(targets, &current_package)
                    } else {
                        Err(err)
                    }
                }
                ok => ok,
            }
        }
        CliCommand::Test {
            targets,
            case_filter,
            rerun,
        } => engine.cmd_test(targets, &current_package, case_filter.as_deref(), *rerun),
        CliCommand::Run { .. } | CliCommand::State(_) => unreachable!(),
    };
    let commit_res = if should_commit(&outcome) {
        engine.store.commit(&mut engine.stats)
    } else {
        Ok(false)
    };
    engine.stats.duration_ms = start.elapsed().as_millis() as u64;
    match (outcome, commit_res) {
        (Ok(mut out), Ok(_)) => {
            out.stats = engine.stats;
            Ok(out)
        }
        (Err(err), _) => Ok(CommandOutput {
            command: command_name.to_string(),
            ok: false,
            error: Some(format!("{err:#}")),
            targets: Vec::new(),
            materialized: Vec::new(),
            test_reports: Vec::new(),
            run_exit_code: None,
            stats: engine.stats,
        }),
        (Ok(_), Err(commit_err)) => Err(commit_err),
    }
}

fn run_prepared_executable(
    label: &str,
    materialized: Vec<String>,
    exe_path: &Path,
    args: &[String],
    json_mode: bool,
) -> Result<CommandOutput> {
    let stdout = if json_mode {
        Stdio::from(io::stderr().as_fd().try_clone_to_owned()?)
    } else {
        Stdio::inherit()
    };
    let status = Command::new(exe_path)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(stdout)
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("execute '{}'", exe_path.display()))?;
    let code = status.code().unwrap_or(1);
    Ok(CommandOutput {
        command: "run".to_string(),
        ok: status.success(),
        error: if status.success() {
            None
        } else {
            Some(format!("executable exited with status {status}"))
        },
        targets: vec![label.to_string()],
        materialized,
        test_reports: Vec::new(),
        run_exit_code: Some(code),
        stats: Stats::default(),
    })
}

#[derive(Debug)]
struct EvictionDigestChanged {
    producer_key: String,
    rel_path: String,
}

impl std::fmt::Display for EvictionDigestChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CAS eviction recovery changed digest for '{}' (producer '{}')",
            self.rel_path, self.producer_key
        )
    }
}

impl std::error::Error for EvictionDigestChanged {}

fn should_commit(outcome: &Result<CommandOutput>) -> bool {
    match outcome {
        Ok(out) => out.ok || !out.test_reports.is_empty(),
        Err(_) => false,
    }
}

struct Engine {
    repo_root: PathBuf,
    canon_repo_root: PathBuf,
    out_dir: PathBuf,
    scratch_root: PathBuf,
    cas: Cas,
    store: GraphStore,
    stats: Stats,
    bzl_cache: HashMap<String, FrozenModule>,
    host_file_cache: HashMap<String, FileObservation>,
    active_stack: Vec<String>,
    active_set: HashSet<String>,
    recovered_producers: HashSet<String>,
    run_test_rerun: bool,
}

impl Engine {
    fn cmd_build(&mut self, patterns: &[String], current_package: &str) -> Result<CommandOutput> {
        let labels = self.expand_patterns(patterns, current_package, false)?;
        let mut materialized = Vec::new();
        for label in &labels {
            let build = self.demand_target_build(label)?;
            let paths = self.materialize_target_outputs(&build, label)?;
            materialized.extend(paths);
        }
        Ok(CommandOutput {
            command: "build".to_string(),
            ok: true,
            error: None,
            targets: labels,
            materialized,
            test_reports: Vec::new(),
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    fn cmd_test(
        &mut self,
        patterns: &[String],
        current_package: &str,
        case_filter: Option<&str>,
        rerun: bool,
    ) -> Result<CommandOutput> {
        self.run_test_rerun = rerun;
        let labels = self.expand_patterns(patterns, current_package, true)?;
        let mut reports = Vec::new();
        let mut all_passed = true;
        for label in &labels {
            let decl = self.demand_target_decl(label)?;
            if !decl.is_test() {
                bail!("target '{label}' is not a test target");
            }
            let report = match decl {
                TargetDecl::TestRule { .. } => {
                    if case_filter.is_some() {
                        bail!("--case filter is only supported on mapped_test_rule targets");
                    }
                    self.execute_single_test_target(label, rerun)?
                }
                TargetDecl::MappedTestRule { .. } => {
                    self.execute_mapped_test_target(label, case_filter, rerun)?
                }
                _ => unreachable!(),
            };
            if !report.passed {
                all_passed = false;
            }
            reports.push(report);
        }
        let error = if all_passed {
            None
        } else {
            Some("one or more test targets failed".to_string())
        };
        Ok(CommandOutput {
            command: "test".to_string(),
            ok: all_passed,
            error,
            targets: labels,
            materialized: Vec::new(),
            test_reports: reports,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    fn prepare_run(
        &mut self,
        target: &str,
        current_package: &str,
    ) -> Result<(String, Vec<String>, PathBuf)> {
        let label = TargetLabel::parse(target, current_package)?.canonical();
        let build = self.demand_target_build(&label)?;
        let materialized = self.materialize_target_outputs(&build, &label)?;
        let exe_art = build
            .run_executable
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("target '{label}' has no runnable executable"))?;
        let exe_path = self.artifact_out_path(&label, exe_art)?;
        Ok((label, materialized, exe_path))
    }

    fn expand_patterns(
        &mut self,
        patterns: &[String],
        current_package: &str,
        tests_only: bool,
    ) -> Result<Vec<String>> {
        let mut labels = Vec::new();
        for raw in patterns {
            match TargetPattern::parse(raw, current_package)? {
                TargetPattern::Single(label) => labels.push(label.canonical()),
                TargetPattern::Subtree(prefix) => {
                    let pkg_rec = self.demand_key(&Key::RepoPackages)?;
                    let Some(Value::RepoPackages { packages }) = pkg_rec.value else {
                        bail!("missing repo packages value");
                    };
                    for pkg in packages {
                        let in_subtree = prefix.is_empty()
                            || pkg == prefix
                            || pkg.starts_with(&format!("{prefix}/"));
                        if !in_subtree {
                            continue;
                        }
                        let build_rec = self.demand_key(&Key::BuildPackage { package: pkg })?;
                        let Some(Value::BuildPackage { targets, .. }) = build_rec.value else {
                            continue;
                        };
                        for (label, decl) in targets {
                            if !tests_only || decl.is_test() {
                                labels.push(label);
                            }
                        }
                    }
                }
            }
        }
        labels.sort();
        labels.dedup();
        if labels.is_empty() {
            bail!("target pattern matched zero targets");
        }
        Ok(labels)
    }

    fn demand_target_decl(&mut self, label: &str) -> Result<TargetDecl> {
        let rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        match rec.value {
            Some(Value::TargetDecl(decl)) => Ok(decl),
            _ => bail!("missing target declaration for '{label}'"),
        }
    }

    fn demand_target_build(&mut self, label: &str) -> Result<TargetBuildValue> {
        let rec = self.demand_key(&Key::TargetBuild {
            label: label.to_string(),
        })?;
        match rec.value {
            Some(Value::TargetBuild(val)) => Ok(val),
            _ => bail!("missing target build value for '{label}'"),
        }
    }

    fn demand_key(&mut self, key: &Key) -> Result<NodeRecord> {
        let encoded = key.encode();
        if self.active_set.contains(&encoded) {
            let start_idx = self
                .active_stack
                .iter()
                .position(|k| k == &encoded)
                .unwrap_or(0);
            let mut cycle = self.active_stack[start_idx..].to_vec();
            cycle.push(encoded);
            bail!("dependency cycle detected: {}", cycle.join(" -> "));
        }
        let existing = self.store.get_node(&encoded, &mut self.stats)?;
        if let Some(rec) = &existing
            && rec.state == NodeState::Valid
            && rec.value.is_some()
        {
            if matches!(key, Key::TargetBuild { .. }) {
                self.stats.targets_skipped_clean += 1;
            }
            if let Key::BzlModule { path } = key
                && !self.bzl_cache.contains_key(path)
            {
                self.load_bzl_into_memory(path)?;
            }
            return Ok(rec.clone());
        }
        self.active_stack.push(encoded.clone());
        self.active_set.insert(encoded.clone());
        let result = self.evaluate_node(key, existing);
        self.active_stack.pop();
        self.active_set.remove(&encoded);
        let rec = result?;
        if let Key::BzlModule { path } = key
            && !self.bzl_cache.contains_key(path)
        {
            self.load_bzl_into_memory(path)?;
        }
        Ok(rec)
    }

    fn evaluate_node(&mut self, key: &Key, existing: Option<NodeRecord>) -> Result<NodeRecord> {
        if let Some(rec) = &existing
            && rec.state == NodeState::Suspect
            && rec.value.is_some()
            && !matches!(key, Key::MapItem { .. })
        {
            let prev_edges = self.store.get_forward_edges(&rec.key, &mut self.stats)?;
            let mut all_same = true;
            for edge in &prev_edges {
                let Some(dep_key) = Key::decode(&edge.dep_key) else {
                    all_same = false;
                    break;
                };
                let dep_rec = self.demand_key(&dep_key)?;
                if dep_rec.value_rev != edge.observed_rev {
                    all_same = false;
                    break;
                }
            }
            if all_same {
                let mut promoted = rec.clone();
                promoted.state = NodeState::Valid;
                if matches!(key, Key::TargetBuild { .. }) {
                    self.stats.targets_early_cutoff += 1;
                }
                self.store
                    .put_node(promoted.clone(), None, &mut self.stats)?;
                return Ok(promoted);
            }
        }
        let (new_value, new_edges) = self.compute_key(key)?;
        let (state, error) = match &new_value {
            Value::MapItem(verdict) if verdict.outcome == TestOutcome::Fail => {
                (NodeState::Failed, Some(verdict.diagnostics.clone()))
            }
            _ => (NodeState::Valid, None),
        };
        let keep_rev = existing
            .as_ref()
            .filter(|prev| prev.state != NodeState::Failed)
            .and_then(|prev| prev.value.as_ref().map(|v| (v, prev.value_rev)))
            .filter(|(prev_val, _)| prev_val.semantic_eq(&new_value))
            .map(|(_, rev)| rev);
        let value_rev = match keep_rev {
            Some(rev) => {
                if matches!(key, Key::TargetBuild { .. }) {
                    self.stats.targets_early_cutoff += 1;
                }
                rev
            }
            None => self.store.alloc_rev(),
        };
        let record = NodeRecord {
            key: key.encode(),
            kind: key.kind().to_string(),
            state,
            value_rev,
            value: Some(new_value),
            error,
            updated_run_id: self.store.run_id,
        };
        self.store
            .put_node(record.clone(), Some(new_edges), &mut self.stats)?;
        Ok(record)
    }

    fn compute_key(&mut self, key: &Key) -> Result<(Value, Vec<Edge>)> {
        match key {
            Key::SourceFile { path } => self.compute_source_file(path),
            Key::HostFile { path } => self.compute_host_file(path),
            Key::PackageDir { package } => self.compute_package_dir(package),
            Key::RepoPackages => self.compute_repo_packages(),
            Key::BzlModule { path } => self.compute_bzl_module(path),
            Key::BuildPackage { package } => self.compute_build_package(package),
            Key::TargetDecl { label } => self.compute_target_decl(label),
            Key::TargetBuild { label } => self.compute_target_build(label),
            Key::MapDiscover { label, map_name } => self.compute_map_discover(label, map_name),
            Key::MapItem {
                label,
                map_name,
                item_id,
            } => self.compute_single_map_item(label, map_name, item_id),
        }
    }

    fn compute_source_file(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = observe_file(&self.repo_root, path, &mut self.stats)?;
        if is_git_ignored(&self.repo_root, path) {
            self.store.baseline.ignored_inputs.insert(path.to_string());
        }
        Ok((Value::SourceFile(obs), Vec::new()))
    }

    fn compute_host_file(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = self.observe_host_file_cached(path)?;
        Ok((Value::SourceFile(obs), Vec::new()))
    }

    fn observe_host_file_cached(&mut self, path: &str) -> Result<FileObservation> {
        if let Some(obs) = self.host_file_cache.get(path) {
            return Ok(obs.clone());
        }
        let target = Path::new(path);
        let obs = match fs::metadata(target) {
            Ok(meta) if meta.is_file() => {
                let (sha256, executable) = hash_file(target)?;
                self.stats.files_hashed += 1;
                FileObservation::File { sha256, executable }
            }
            Ok(_) => FileObservation::Directory,
            Err(_) => FileObservation::Missing,
        };
        self.host_file_cache.insert(path.to_string(), obs.clone());
        Ok(obs)
    }

    fn recheck_host_files(&mut self) -> Result<Vec<String>> {
        let host_keys = self.store.list_keys_by_kind("host_file", &mut self.stats)?;
        let mut changed = Vec::new();
        for key in host_keys {
            let Some(Key::HostFile { path }) = Key::decode(&key) else {
                continue;
            };
            let Some(existing) = self.store.get_node(&key, &mut self.stats)? else {
                continue;
            };
            let new_value = Value::SourceFile(self.observe_host_file_cached(&path)?);
            let same = existing
                .value
                .as_ref()
                .is_some_and(|v| v.semantic_eq(&new_value));
            if !same {
                let rev = self.store.alloc_rev();
                self.store.put_node(
                    NodeRecord {
                        key: key.clone(),
                        kind: existing.kind,
                        state: NodeState::Valid,
                        value_rev: rev,
                        value: Some(new_value),
                        error: None,
                        updated_run_id: self.store.run_id,
                    },
                    Some(Vec::new()),
                    &mut self.stats,
                )?;
                changed.push(key);
            }
        }
        Ok(changed)
    }

    fn host_tool_obs(&mut self, tool: &str) -> Result<Option<FileObservation>> {
        let inner = unwrap_location_ref(tool);
        if is_abs_host_path(inner) {
            Ok(Some(self.observe_host_file_cached(inner)?))
        } else {
            Ok(None)
        }
    }

    fn compute_package_dir(&mut self, package: &str) -> Result<(Value, Vec<Edge>)> {
        let obs = observe_dir(&self.repo_root, package)?;
        Ok((Value::PackageDir(obs), Vec::new()))
    }

    fn compute_repo_packages(&mut self) -> Result<(Value, Vec<Edge>)> {
        let packages = discover_repo_packages(&self.repo_root)?;
        Ok((Value::RepoPackages { packages }, Vec::new()))
    }

    fn compute_bzl_module(&mut self, path: &str) -> Result<(Value, Vec<Edge>)> {
        let src_rec = self.demand_key(&Key::SourceFile {
            path: path.to_string(),
        })?;
        let Some(Value::SourceFile(FileObservation::File { ref sha256, .. })) = src_rec.value
        else {
            bail!("missing .bzl file '{path}'");
        };
        let sha256 = sha256.clone();
        let source = std::fs::read_to_string(self.repo_root.join(path))
            .with_context(|| format!("read .bzl '{path}'"))?;
        let package = parent_rel_dir(path);
        let (ast, loads) = parse_module(path, &source, &package, true)?;
        let mut edges = vec![edge(0, &src_rec)];
        let prepared = self.prepare_bzl_loads(&loads, &mut edges)?;
        let transitive_sha256 = sha256_hex(&serde_json::to_vec(&serde_json::json!({
            "content": sha256,
            "deps": prepared.digests,
        }))?);
        self.stats.starlark_bzl_evals += 1;
        let frozen = eval_bzl_module(ast, &package, &prepared.modules)?;
        self.bzl_cache.insert(path.to_string(), frozen);
        Ok((
            Value::BzlModule {
                content_sha256: sha256,
                loaded_bzl: loads,
                transitive_sha256,
            },
            edges,
        ))
    }

    fn prepare_bzl_loads(
        &mut self,
        loads: &[String],
        edges: &mut Vec<Edge>,
    ) -> Result<PreparedBzlLoads> {
        let mut modules = HashMap::new();
        let mut digests = Vec::with_capacity(loads.len());
        for dep_path in loads {
            let dep_rec = self.demand_key(&Key::BzlModule {
                path: dep_path.clone(),
            })?;
            edges.push(edge(edges.len(), &dep_rec));
            let Some(Value::BzlModule {
                transitive_sha256, ..
            }) = dep_rec.value.as_ref()
            else {
                bail!("invalid module value for '{dep_path}'");
            };
            digests.push((dep_path.clone(), transitive_sha256.clone()));
            let frozen = self
                .bzl_cache
                .get(dep_path)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing frozen module for '{dep_path}'"))?;
            modules.insert(dep_path.clone(), frozen);
        }
        Ok(PreparedBzlLoads { modules, digests })
    }

    fn load_bzl_into_memory(&mut self, path: &str) -> Result<()> {
        let source = std::fs::read_to_string(self.repo_root.join(path))
            .with_context(|| format!("read .bzl '{path}'"))?;
        let package = parent_rel_dir(path);
        let (ast, loads) = parse_module(path, &source, &package, true)?;
        let mut loaded_modules = HashMap::new();
        for dep_path in &loads {
            if !self.bzl_cache.contains_key(dep_path) {
                self.load_bzl_into_memory(dep_path)?;
            }
            if let Some(frozen) = self.bzl_cache.get(dep_path) {
                loaded_modules.insert(dep_path.clone(), frozen.clone());
            }
        }
        self.stats.starlark_bzl_evals += 1;
        let frozen = eval_bzl_module(ast, &package, &loaded_modules)?;
        self.bzl_cache.insert(path.to_string(), frozen);
        Ok(())
    }

    fn compute_build_package(&mut self, package: &str) -> Result<(Value, Vec<Edge>)> {
        let build_path = if package.is_empty() {
            "BUILD".to_string()
        } else {
            format!("{package}/BUILD")
        };
        let src_rec = self.demand_key(&Key::SourceFile {
            path: build_path.clone(),
        })?;
        let Some(Value::SourceFile(FileObservation::File { .. })) = src_rec.value else {
            bail!("missing BUILD file '{build_path}'");
        };
        let source = std::fs::read_to_string(self.repo_root.join(&build_path))
            .with_context(|| format!("read BUILD '{build_path}'"))?;
        let (ast, loads) = parse_module(&build_path, &source, package, false)?;
        let mut edges = vec![edge(0, &src_rec)];
        let prepared = self.prepare_bzl_loads(&loads, &mut edges)?;
        self.stats.starlark_build_evals += 1;
        let eval_out = eval_build_file(ast, &self.repo_root, package, &prepared.modules)?;
        for dir in eval_out.observed_dirs {
            let dir_rec = self.demand_key(&Key::PackageDir { package: dir })?;
            edges.push(edge(edges.len(), &dir_rec));
        }
        Ok((
            Value::BuildPackage {
                package: package.to_string(),
                targets: eval_out.targets,
                loaded_bzl: loads,
            },
            edges,
        ))
    }

    fn compute_target_decl(&mut self, label: &str) -> Result<(Value, Vec<Edge>)> {
        let parsed = TargetLabel::parse(label, "")?;
        let pkg_rec = self.demand_key(&Key::BuildPackage {
            package: parsed.package.clone(),
        })?;
        let Some(Value::BuildPackage { targets, .. }) = pkg_rec.value.as_ref() else {
            bail!("invalid package record for '{}'", parsed.package);
        };
        let decl = targets.get(&parsed.canonical()).cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "target '{}' not found in package '{}'",
                parsed.canonical(),
                parsed.package
            )
        })?;
        Ok((Value::TargetDecl(decl), vec![edge(0, &pkg_rec)]))
    }

    fn compute_target_build(&mut self, label: &str) -> Result<(Value, Vec<Edge>)> {
        self.stats.targets_analyzed += 1;
        let decl_rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        let Some(Value::TargetDecl(decl)) = decl_rec.value.clone() else {
            bail!("missing declaration for '{label}'");
        };
        let parsed = TargetLabel::parse(label, "")?;
        let producer_key = Key::TargetBuild {
            label: label.to_string(),
        }
        .encode();
        let mut edges = vec![edge(0, &decl_rec)];
        match decl {
            TargetDecl::ExportFile {
                src, executable, ..
            } => {
                let src_rec = self.demand_key(&Key::SourceFile { path: src.clone() })?;
                edges.push(edge(edges.len(), &src_rec));
                let input = load_safe_source_input(
                    &self.repo_root,
                    &self.canon_repo_root,
                    &src,
                    &parsed.package,
                )?;
                let (sha256, size) = self.cas.put_bytes(&input.source_bytes)?;
                let art = Artifact {
                    rel_path: src.rsplit('/').next().unwrap_or(&src).to_string(),
                    sha256,
                    size,
                    executable: executable || input.executable,
                    producer_key,
                };
                let run_exe = if art.executable {
                    Some(art.clone())
                } else {
                    None
                };
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test: false,
                        outputs: vec![art],
                        subtargets: BTreeMap::new(),
                        run_executable: run_exe,
                        map_name: None,
                        action_digest: None,
                        isolation: None,
                    }),
                    edges,
                ))
            }
            TargetDecl::Filegroup { srcs, deps, .. } => {
                let mut outputs = Vec::new();
                for src in &srcs {
                    let src_rec = self.demand_key(&Key::SourceFile { path: src.clone() })?;
                    edges.push(edge(edges.len(), &src_rec));
                    let input = load_safe_source_input(
                        &self.repo_root,
                        &self.canon_repo_root,
                        src,
                        &parsed.package,
                    )?;
                    let (sha256, size) = self.cas.put_bytes(&input.source_bytes)?;
                    outputs.push(Artifact {
                        rel_path: src.clone(),
                        sha256,
                        size,
                        executable: input.executable,
                        producer_key: producer_key.clone(),
                    });
                }
                for dep in &deps {
                    let (dep_rec, dep_arts) = self.demand_dep_ref(dep, &parsed.package)?;
                    edges.push(edge(edges.len(), &dep_rec));
                    outputs.extend(dep_arts);
                }
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test: false,
                        outputs,
                        subtargets: BTreeMap::new(),
                        run_executable: None,
                        map_name: None,
                        action_digest: None,
                        isolation: None,
                    }),
                    edges,
                ))
            }
            TargetDecl::Alias { actual, .. } => {
                let has_subtarget = LabelRef::parse(&actual, &parsed.package)?
                    .subtarget
                    .is_some();
                let (actual_rec, actual_arts) = self.demand_dep_ref(&actual, &parsed.package)?;
                edges.push(edge(edges.len(), &actual_rec));
                let (is_test, subtargets, run_executable, map_name) =
                    match (has_subtarget, actual_rec.value.as_ref()) {
                        (false, Some(Value::TargetBuild(tb))) => (
                            tb.is_test,
                            tb.subtargets.clone(),
                            tb.run_executable.clone(),
                            tb.map_name.clone(),
                        ),
                        _ => (false, BTreeMap::new(), None, None),
                    };
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test,
                        outputs: actual_arts,
                        subtargets,
                        run_executable,
                        map_name,
                        action_digest: None,
                        isolation: None,
                    }),
                    edges,
                ))
            }
            TargetDecl::Genrule {
                srcs,
                deps,
                tools,
                outs,
                cmd,
                env,
                executable,
                ..
            } => {
                let mut tool_refs: Vec<&str> = tools.iter().map(String::as_str).collect();
                if let Some(first) = cmd.first() {
                    tool_refs.push(first.as_str());
                }
                let (staged_srcs, staged_deps) = self.collect_rule_inputs(
                    &srcs,
                    &deps,
                    &tool_refs,
                    &parsed.package,
                    &mut edges,
                )?;
                let host_obs = match cmd.first() {
                    Some(first) => self.host_tool_obs(first)?,
                    None => None,
                };
                let action_digest = compute_action_digest(
                    label,
                    &cmd,
                    &env,
                    &staged_srcs,
                    &staged_deps,
                    &outs,
                    executable,
                    host_obs.as_ref(),
                )?;
                let exec = run_genrule(
                    &self.scratch_root,
                    &self.cas,
                    &producer_key,
                    &parsed.package,
                    &cmd,
                    &staged_srcs,
                    &staged_deps,
                    &outs,
                    &env,
                    executable,
                )?;
                self.stats.actions_executed += 1;
                let mut subtargets = BTreeMap::new();
                for art in &exec.outputs {
                    subtargets.insert(art.rel_path.clone(), vec![art.clone()]);
                }
                let run_exe = if exec.outputs.len() == 1 && exec.outputs[0].executable {
                    Some(exec.outputs[0].clone())
                } else {
                    exec.outputs.iter().find(|a| a.executable).cloned()
                };
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test: false,
                        outputs: exec.outputs,
                        subtargets,
                        run_executable: run_exe,
                        map_name: None,
                        action_digest: Some(action_digest),
                        isolation: Some(exec.isolation.to_string()),
                    }),
                    edges,
                ))
            }
            TargetDecl::TestRule {
                tool, srcs, deps, ..
            } => {
                let _ = self.collect_rule_inputs(
                    &srcs,
                    &deps,
                    &[tool.as_str()],
                    &parsed.package,
                    &mut edges,
                )?;
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test: true,
                        outputs: Vec::new(),
                        subtargets: BTreeMap::new(),
                        run_executable: None,
                        map_name: None,
                        action_digest: None,
                        isolation: Some("staged_local".to_string()),
                    }),
                    edges,
                ))
            }
            TargetDecl::MappedTestRule {
                discover_tool,
                run_tool,
                srcs,
                deps,
                ..
            } => {
                let _ = self.collect_rule_inputs(
                    &srcs,
                    &deps,
                    &[discover_tool.as_str(), run_tool.as_str()],
                    &parsed.package,
                    &mut edges,
                )?;
                Ok((
                    Value::TargetBuild(TargetBuildValue {
                        label: label.to_string(),
                        is_test: true,
                        outputs: Vec::new(),
                        subtargets: BTreeMap::new(),
                        run_executable: None,
                        map_name: Some(MAP_NAME_CASES.to_string()),
                        action_digest: None,
                        isolation: Some("staged_local".to_string()),
                    }),
                    edges,
                ))
            }
        }
    }

    fn compute_map_discover(&mut self, label: &str, _map_name: &str) -> Result<(Value, Vec<Edge>)> {
        let decl_rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        let Some(Value::TargetDecl(TargetDecl::MappedTestRule {
            discover_tool,
            discover_args,
            srcs,
            deps,
            env,
            ..
        })) = decl_rec.value.clone()
        else {
            bail!("target '{label}' is not a mapped_test_rule");
        };
        let parsed = TargetLabel::parse(label, "")?;
        let mut edges = vec![edge(0, &decl_rec)];
        let (staged_srcs, staged_deps) = self.collect_rule_inputs(
            &srcs,
            &deps,
            &[discover_tool.as_str()],
            &parsed.package,
            &mut edges,
        )?;
        let (cases, manifest_digest) = run_discover(
            &self.scratch_root,
            &parsed.package,
            &discover_tool,
            &discover_args,
            &staged_srcs,
            &staged_deps,
            &env,
        )?;
        self.stats.actions_executed += 1;
        Ok((
            Value::MapDiscover(MapDiscoverValue {
                cases,
                manifest_digest,
            }),
            edges,
        ))
    }

    fn compute_single_map_item(
        &mut self,
        label: &str,
        map_name: &str,
        item_id: &str,
    ) -> Result<(Value, Vec<Edge>)> {
        let decl_rec = self.demand_key(&Key::TargetDecl {
            label: label.to_string(),
        })?;
        let Some(Value::TargetDecl(decl)) = decl_rec.value.clone() else {
            bail!("missing declaration for '{label}'");
        };
        let parsed = TargetLabel::parse(label, "")?;
        match decl {
            TargetDecl::TestRule {
                tool,
                args,
                srcs,
                deps,
                env,
                ..
            } => {
                let mut edges = vec![edge(0, &decl_rec)];
                let (staged_srcs, staged_deps) = self.collect_rule_inputs(
                    &srcs,
                    &deps,
                    &[tool.as_str()],
                    &parsed.package,
                    &mut edges,
                )?;
                let host_obs = self.host_tool_obs(&tool)?;
                let input_digest = compute_action_digest(
                    label,
                    &[vec![tool.clone()], args.clone()].concat(),
                    &env,
                    &staged_srcs,
                    &staged_deps,
                    &[],
                    false,
                    host_obs.as_ref(),
                )?;
                let item_key = Key::MapItem {
                    label: label.to_string(),
                    map_name: map_name.to_string(),
                    item_id: item_id.to_string(),
                }
                .encode();
                if !self.run_test_rerun
                    && let Some(prev) = self.store.get_node(&item_key, &mut self.stats)?
                    && let Some(Value::MapItem(verdict)) = prev.value
                    && verdict.outcome == TestOutcome::Pass
                    && verdict.input_digest == input_digest
                {
                    self.stats.map_items_reused += 1;
                    return Ok((Value::MapItem(verdict), edges));
                }
                let res = run_single_test(
                    &self.scratch_root,
                    &parsed.package,
                    &tool,
                    &args,
                    &staged_srcs,
                    &staged_deps,
                    &env,
                )?;
                self.stats.map_items_executed += 1;
                if res.outcome == TestOutcome::Fail {
                    self.stats.map_items_failed += 1;
                }
                Ok((
                    Value::MapItem(TestVerdict {
                        id: item_id.to_string(),
                        outcome: res.outcome,
                        input_digest,
                        diagnostics: res.diagnostics,
                        stdout: res.stdout,
                        stderr: res.stderr,
                        duration_ms: res.duration_ms,
                        origin_run_id: self.store.run_id,
                    }),
                    edges,
                ))
            }
            _ => bail!("single map item evaluation only supports test_rule for '{label}'"),
        }
    }

    fn execute_single_test_target(&mut self, label: &str, rerun: bool) -> Result<TargetTestReport> {
        let _ = self.demand_target_build(label)?;
        let item_key = Key::MapItem {
            label: label.to_string(),
            map_name: "default".to_string(),
            item_id: "main".to_string(),
        };
        let encoded = item_key.encode();
        let before_reused = self.stats.map_items_reused;
        let rec = if rerun {
            let prev = self.store.get_node(&encoded, &mut self.stats)?;
            self.evaluate_node(&item_key, prev)?
        } else {
            self.demand_key(&item_key)?
        };
        let Some(Value::MapItem(verdict)) = rec.value else {
            bail!("missing verdict for test target '{label}'");
        };
        let cached = self.stats.map_items_reused > before_reused
            || (!rerun && verdict.origin_run_id != self.store.run_id);
        let passed = verdict.outcome == TestOutcome::Pass;
        Ok(TargetTestReport {
            label: label.to_string(),
            passed,
            cases: vec![TestCaseReport {
                id: verdict.id,
                outcome: verdict.outcome,
                cached,
                diagnostics: verdict.diagnostics,
                stdout: verdict.stdout,
                stderr: verdict.stderr,
                duration_ms: verdict.duration_ms,
                origin_run_id: verdict.origin_run_id,
            }],
        })
    }

    fn execute_mapped_test_target(
        &mut self,
        label: &str,
        case_filter: Option<&str>,
        rerun: bool,
    ) -> Result<TargetTestReport> {
        // Build all declared prerequisites first so broken binaries are never hidden by cached verdicts.
        let _ = self.demand_target_build(label)?;
        let decl = self.demand_target_decl(label)?;
        let TargetDecl::MappedTestRule {
            run_tool,
            run_args,
            srcs,
            fingerprint_covered_srcs,
            deps,
            env,
            batch,
            max_batch_size,
            ..
        } = decl
        else {
            bail!("target '{label}' is not a mapped_test_rule");
        };
        let disc_rec = self.demand_key(&Key::MapDiscover {
            label: label.to_string(),
            map_name: MAP_NAME_CASES.to_string(),
        })?;
        let Some(Value::MapDiscover(discover)) = disc_rec.value.clone() else {
            bail!("missing discovery manifest for '{label}'");
        };
        let selected: Vec<TestCaseSpec> = match case_filter {
            Some(wanted) => {
                let spec = discover.cases.get(wanted).ok_or_else(|| {
                    anyhow::anyhow!("unknown test case '{wanted}' in target '{label}'")
                })?;
                vec![spec.clone()]
            }
            None => discover.cases.values().cloned().collect(),
        };
        if !rerun && let Some(clean_cases) = self.try_reuse_clean_mapped_cases(label, &selected)? {
            self.stats.map_items_reused += clean_cases.len() as u64;
            let passed = clean_cases.iter().all(|c| c.outcome == TestOutcome::Pass);
            return Ok(TargetTestReport {
                label: label.to_string(),
                passed,
                cases: clean_cases,
            });
        }
        let parsed = TargetLabel::parse(label, "")?;
        let mut common_edges = vec![edge(0, &disc_rec)];
        let (staged_srcs, staged_deps) = self.collect_rule_inputs(
            &srcs,
            &deps,
            &[run_tool.as_str()],
            &parsed.package,
            &mut common_edges,
        )?;
        let host_obs = self.host_tool_obs(&run_tool)?;
        let mut reports: BTreeMap<String, TestCaseReport> = BTreeMap::new();
        let mut misses: Vec<(TestCaseSpec, String, Option<NodeRecord>)> = Vec::new();
        for spec in selected {
            let input_digest = compute_map_item_digest(
                label,
                &run_tool,
                &run_args,
                &env,
                &spec,
                &staged_srcs,
                &fingerprint_covered_srcs,
                &staged_deps,
                host_obs.as_ref(),
            )?;
            let item_key = Key::MapItem {
                label: label.to_string(),
                map_name: MAP_NAME_CASES.to_string(),
                item_id: spec.id.clone(),
            }
            .encode();
            let prev = self.store.get_node(&item_key, &mut self.stats)?;
            if !rerun
                && let Some(prev_rec) = &prev
                && let Some(Value::MapItem(verdict)) = &prev_rec.value
                && verdict.outcome == TestOutcome::Pass
                && verdict.input_digest == input_digest
            {
                self.stats.map_items_reused += 1;
                let prev_edges = self.store.get_forward_edges(&item_key, &mut self.stats)?;
                if prev_rec.state != NodeState::Valid || prev_edges != common_edges {
                    let mut promoted = prev_rec.clone();
                    promoted.state = NodeState::Valid;
                    self.store
                        .put_node(promoted, Some(common_edges.clone()), &mut self.stats)?;
                }
                reports.insert(
                    spec.id.clone(),
                    TestCaseReport {
                        id: verdict.id.clone(),
                        outcome: verdict.outcome,
                        cached: true,
                        diagnostics: verdict.diagnostics.clone(),
                        stdout: verdict.stdout.clone(),
                        stderr: verdict.stderr.clone(),
                        duration_ms: verdict.duration_ms,
                        origin_run_id: verdict.origin_run_id,
                    },
                );
                continue;
            }
            misses.push((spec, input_digest, prev));
        }
        let chunk_size = if !batch {
            1
        } else if max_batch_size == 0 {
            misses.len().max(1)
        } else {
            max_batch_size
        };
        for chunk in misses.chunks(chunk_size) {
            let specs: Vec<TestCaseSpec> = chunk.iter().map(|(s, _, _)| s.clone()).collect();
            let batch_results = run_test_batch(
                &self.scratch_root,
                &parsed.package,
                &run_tool,
                &run_args,
                &staged_srcs,
                &staged_deps,
                &env,
                &specs,
            )?;
            self.stats.map_batches_executed += 1;
            for (spec, input_digest, prev) in chunk {
                let entry = batch_results
                    .get(&spec.id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing batch result for '{}'", spec.id))?;
                let verdict =
                    verdict_from_batch_entry(entry, input_digest.clone(), self.store.run_id);
                self.stats.map_items_executed += 1;
                let (state, error) = if verdict.outcome == TestOutcome::Fail {
                    self.stats.map_items_failed += 1;
                    (NodeState::Failed, Some(verdict.diagnostics.clone()))
                } else {
                    (NodeState::Valid, None)
                };
                let new_val = Value::MapItem(verdict.clone());
                let keep_rev = prev
                    .as_ref()
                    .filter(|p| p.state != NodeState::Failed)
                    .and_then(|p| p.value.as_ref().map(|v| (v, p.value_rev)))
                    .filter(|(pv, _)| pv.semantic_eq(&new_val))
                    .map(|(_, rev)| rev);
                let rev = keep_rev.unwrap_or_else(|| self.store.alloc_rev());
                let item_key = Key::MapItem {
                    label: label.to_string(),
                    map_name: MAP_NAME_CASES.to_string(),
                    item_id: spec.id.clone(),
                }
                .encode();
                self.store.put_node(
                    NodeRecord {
                        key: item_key,
                        kind: "map_item".to_string(),
                        state,
                        value_rev: rev,
                        value: Some(new_val),
                        error,
                        updated_run_id: self.store.run_id,
                    },
                    Some(common_edges.clone()),
                    &mut self.stats,
                )?;
                reports.insert(
                    verdict.id.clone(),
                    TestCaseReport {
                        id: verdict.id,
                        outcome: verdict.outcome,
                        cached: false,
                        diagnostics: verdict.diagnostics,
                        stdout: verdict.stdout,
                        stderr: verdict.stderr,
                        duration_ms: verdict.duration_ms,
                        origin_run_id: verdict.origin_run_id,
                    },
                );
            }
        }
        let cases: Vec<TestCaseReport> = reports.into_values().collect();
        let passed = cases.iter().all(|c| c.outcome == TestOutcome::Pass);
        Ok(TargetTestReport {
            label: label.to_string(),
            passed,
            cases,
        })
    }

    fn try_reuse_clean_mapped_cases(
        &mut self,
        label: &str,
        selected: &[TestCaseSpec],
    ) -> Result<Option<Vec<TestCaseReport>>> {
        let mut cached_reports = Vec::with_capacity(selected.len());
        for spec in selected {
            let item_key = Key::MapItem {
                label: label.to_string(),
                map_name: MAP_NAME_CASES.to_string(),
                item_id: spec.id.clone(),
            }
            .encode();
            let Some(rec) = self.store.get_node(&item_key, &mut self.stats)? else {
                return Ok(None);
            };
            if rec.state != NodeState::Valid {
                return Ok(None);
            }
            let Some(Value::MapItem(verdict)) = rec.value else {
                return Ok(None);
            };
            if verdict.outcome != TestOutcome::Pass {
                return Ok(None);
            }
            cached_reports.push(TestCaseReport {
                id: verdict.id,
                outcome: verdict.outcome,
                cached: true,
                diagnostics: verdict.diagnostics,
                stdout: verdict.stdout,
                stderr: verdict.stderr,
                duration_ms: verdict.duration_ms,
                origin_run_id: verdict.origin_run_id,
            });
        }
        Ok(Some(cached_reports))
    }

    fn collect_rule_inputs(
        &mut self,
        srcs: &[String],
        deps: &[String],
        tool_refs: &[&str],
        package: &str,
        edges: &mut Vec<Edge>,
    ) -> Result<(Vec<StagedInput>, Vec<StagedInput>)> {
        let mut all_srcs: Vec<String> = Vec::new();
        let mut seen_srcs: BTreeSet<String> = BTreeSet::new();
        for src in srcs {
            if seen_srcs.insert(src.clone()) {
                all_srcs.push(src.clone());
            }
        }
        let mut all_deps: Vec<String> = Vec::new();
        let mut seen_deps: BTreeSet<String> = BTreeSet::new();
        for dep in deps {
            if seen_deps.insert(dep.clone()) {
                all_deps.push(dep.clone());
            }
        }
        let mut seen_hosts: BTreeSet<String> = BTreeSet::new();
        for raw_tool in tool_refs {
            let inner = unwrap_location_ref(raw_tool);
            if inner.starts_with("//") || inner.starts_with(':') {
                if seen_deps.insert(inner.to_string()) {
                    all_deps.push(inner.to_string());
                }
            } else if is_abs_host_path(inner) {
                if seen_hosts.insert(inner.to_string()) {
                    let host_rec = self.demand_key(&Key::HostFile {
                        path: inner.to_string(),
                    })?;
                    edges.push(edge(edges.len(), &host_rec));
                }
            } else {
                let resolved = normalize_rel_path(inner)?;
                if seen_srcs.insert(resolved.clone()) {
                    all_srcs.push(resolved);
                }
            }
        }
        let staged_srcs = self.collect_src_inputs(&all_srcs, package, edges)?;
        let staged_deps = self.collect_dep_inputs(&all_deps, package, edges)?;
        Ok((staged_srcs, staged_deps))
    }

    fn collect_src_inputs(
        &mut self,
        srcs: &[String],
        package: &str,
        edges: &mut Vec<Edge>,
    ) -> Result<Vec<StagedInput>> {
        let mut inputs = Vec::with_capacity(srcs.len());
        for src in srcs {
            let rec = self.demand_key(&Key::SourceFile { path: src.clone() })?;
            edges.push(edge(edges.len(), &rec));
            inputs.push(load_safe_source_input(
                &self.repo_root,
                &self.canon_repo_root,
                src,
                package,
            )?);
        }
        Ok(inputs)
    }

    fn collect_dep_inputs(
        &mut self,
        deps: &[String],
        package: &str,
        edges: &mut Vec<Edge>,
    ) -> Result<Vec<StagedInput>> {
        let mut inputs = Vec::new();
        for raw_dep in deps {
            let parsed = LabelRef::parse(raw_dep, package)?;
            let canonical_dep = parsed.label.canonical();
            let (dep_rec, artifacts) = self.demand_dep_ref(raw_dep, package)?;
            edges.push(edge(edges.len(), &dep_rec));
            let label_dir = parsed.label.out_rel_dir();
            for art in artifacts {
                let bytes = self.load_artifact_bytes_with_recovery(&art)?;
                let mut ref_keys = vec![format!("{canonical_dep}[{}]", art.rel_path)];
                if dep_rec.value.as_ref().and_then(|v| match v {
                    Value::TargetBuild(tb) => Some(tb.outputs.len()),
                    _ => None,
                }) == Some(1)
                {
                    ref_keys.push(canonical_dep.clone());
                }
                inputs.push(StagedInput {
                    ref_keys,
                    staged_rel: format!("deps/{label_dir}/{}", art.rel_path),
                    sha256: art.sha256,
                    executable: art.executable,
                    source_bytes: bytes,
                });
            }
        }
        Ok(inputs)
    }

    fn demand_dep_ref(
        &mut self,
        raw_dep: &str,
        package: &str,
    ) -> Result<(NodeRecord, Vec<Artifact>)> {
        let parsed = LabelRef::parse(raw_dep, package)?;
        let label = parsed.label.canonical();
        let rec = self.demand_key(&Key::TargetBuild {
            label: label.clone(),
        })?;
        let Some(Value::TargetBuild(tb)) = rec.value.as_ref() else {
            bail!("missing build value for dependency '{label}'");
        };
        let artifacts = match parsed.subtarget {
            Some(sub) => tb
                .subtargets
                .get(&sub)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("target '{label}' has no subtarget '{sub}'"))?,
            None => tb.outputs.clone(),
        };
        Ok((rec, artifacts))
    }

    fn load_artifact_bytes_with_recovery(&mut self, art: &Artifact) -> Result<Vec<u8>> {
        if let Some(bytes) = self.cas.get_verified_bytes(&art.sha256)? {
            return Ok(bytes);
        }
        if self.recovered_producers.contains(&art.producer_key) {
            bail!(
                "CAS blob '{}' for '{}' remained unavailable after recovery",
                art.sha256,
                art.rel_path
            );
        }
        self.recovered_producers.insert(art.producer_key.clone());
        self.stats.cas_evictions_recovered += 1;
        let producer = Key::decode(&art.producer_key)
            .ok_or_else(|| anyhow::anyhow!("invalid producer key '{}'", art.producer_key))?;
        let prev = self.store.get_node(&art.producer_key, &mut self.stats)?;
        let rebuilt = self.evaluate_node(&producer, prev)?;
        if let Some(bytes) = self.cas.get_verified_bytes(&art.sha256)? {
            return Ok(bytes);
        }
        if let Some(Value::TargetBuild(tb)) = rebuilt.value
            && tb
                .outputs
                .iter()
                .any(|out| out.rel_path == art.rel_path && out.sha256 != art.sha256)
        {
            return Err(EvictionDigestChanged {
                producer_key: art.producer_key.clone(),
                rel_path: art.rel_path.clone(),
            }
            .into());
        }
        bail!("rebuilt producer did not restore blob '{}'", art.sha256)
    }

    fn materialize_target_outputs(
        &mut self,
        build: &TargetBuildValue,
        label: &str,
    ) -> Result<Vec<String>> {
        let parsed = TargetLabel::parse(label, "")?;
        let target_dir = self.out_dir.join(parsed.out_rel_dir());
        let expected: BTreeSet<String> = build.outputs.iter().map(|a| a.rel_path.clone()).collect();
        prune_stale_outputs(&target_dir, &expected)?;
        let mut materialized = Vec::new();
        for art in &build.outputs {
            let dest = self.artifact_out_path(label, art)?;
            if Cas::file_matches(&dest, &art.sha256, art.executable) {
                materialized.push(dest.to_string_lossy().to_string());
                continue;
            }
            if self
                .cas
                .materialize_to(&art.sha256, &dest, art.executable, &mut self.stats)?
            {
                materialized.push(dest.to_string_lossy().to_string());
                continue;
            }
            let bytes = self.load_artifact_bytes_with_recovery(art)?;
            let _ = self.cas.put_bytes(&bytes)?;
            if !self
                .cas
                .materialize_to(&art.sha256, &dest, art.executable, &mut self.stats)?
            {
                bail!(
                    "failed to materialize recovered output '{}'",
                    dest.display()
                );
            }
            materialized.push(dest.to_string_lossy().to_string());
        }
        Ok(materialized)
    }

    fn artifact_out_path(&self, label: &str, art: &Artifact) -> Result<PathBuf> {
        let parsed = TargetLabel::parse(label, "")?;
        Ok(self.out_dir.join(parsed.out_rel_dir()).join(&art.rel_path))
    }
}

fn prune_stale_outputs(target_dir: &Path, expected: &BTreeSet<String>) -> Result<()> {
    if !target_dir.is_dir() {
        return Ok(());
    }
    let mut dirs_to_visit = vec![target_dir.to_path_buf()];
    let mut visited_dirs = Vec::new();
    while let Some(dir) = dirs_to_visit.pop() {
        visited_dirs.push(dir.clone());
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs_to_visit.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(target_dir)?
                .to_string_lossy()
                .replace('\\', "/");
            if !expected.contains(&rel) {
                fs::remove_file(&path)?;
            }
        }
    }
    for dir in visited_dirs.into_iter().rev() {
        if dir != target_dir && fs::read_dir(&dir)?.next().is_none() {
            fs::remove_dir(&dir)?;
        }
    }
    Ok(())
}

struct PreparedBzlLoads {
    modules: HashMap<String, FrozenModule>,
    digests: Vec<(String, String)>,
}

fn edge(ordinal: usize, dep: &NodeRecord) -> Edge {
    Edge {
        dep_key: dep.key.clone(),
        ordinal,
        observed_rev: dep.value_rev,
    }
}
