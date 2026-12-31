mod artifacts;
mod build;
mod graph;
mod loading;
mod testing;

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::mem;
use std::os::fd::AsFd;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::slice;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::environment::FrozenModule;

use crate::cas::Cas;
use crate::changes::find_repo_root;
use crate::changes::reconcile;
use crate::cli::CliArgs;
use crate::cli::Command as CliCommand;
use crate::label::LabelRef;
use crate::label::TargetLabel;
use crate::label::TargetPattern;
use crate::label::infer_current_package;
use crate::model::CommandOutput;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::TargetDecl;
use crate::model::Value;
use crate::store::GraphStore;

/// Executes a parsed CLI command against a fresh engine session.
pub fn execute(cli: &CliArgs, cwd: &Path) -> Result<CommandOutput> {
    let start = Instant::now();
    let (mut engine, current_package) = Engine::open(cli.repo_override.as_deref(), cwd)?;
    if let CliCommand::Run { target, args } = &cli.command {
        return execute_run(engine, target, &current_package, args, cli.json, start);
    }
    let command_name = match &cli.command {
        CliCommand::Build { .. } => "build",
        CliCommand::Test { .. } => "test",
        CliCommand::Run { .. } | CliCommand::State(_) => unreachable!(),
    };
    let outcome = match &cli.command {
        CliCommand::Build { targets } => {
            engine.run_with_eviction_retry(|e| e.cmd_build(targets, &current_package))
        }
        CliCommand::Test {
            targets,
            case_filter,
            rerun,
        } => engine.run_with_eviction_retry(|e| {
            e.cmd_test(targets, &current_package, case_filter.as_deref(), *rerun)
        }),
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
        (Err(err), _) => Ok(failed_output(command_name, &err, engine.stats)),
        (Ok(_), Err(commit_err)) => Err(commit_err),
    }
}

fn execute_run(
    mut engine: Engine,
    target: &str,
    current_package: &str,
    args: &[String],
    json_mode: bool,
    start: Instant,
) -> Result<CommandOutput> {
    let prepared = engine.run_with_eviction_retry(|e| e.prepare_run(target, current_package));
    let commit_res = if prepared.is_ok() {
        engine.store.commit(&mut engine.stats)
    } else {
        Ok(false)
    };
    let mut stats = mem::take(&mut engine.stats);
    // Release the SQLite write lock and connection before running the user program.
    drop(engine);
    let output = match (prepared, commit_res) {
        (Ok((label, materialized, exe_path)), Ok(_)) => {
            run_prepared_executable(&label, materialized, &exe_path, args, json_mode)?
        }
        (Err(err), _) => failed_output("run", &err, Stats::default()),
        (Ok(_), Err(commit_err)) => return Err(commit_err),
    };
    stats.duration_ms = start.elapsed().as_millis() as u64;
    Ok(CommandOutput { stats, ..output })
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

fn should_commit(outcome: &Result<CommandOutput>) -> bool {
    match outcome {
        Ok(out) => out.ok || !out.test_reports.is_empty(),
        Err(_) => false,
    }
}

fn failed_output(command: &str, err: &anyhow::Error, stats: Stats) -> CommandOutput {
    CommandOutput {
        command: command.to_string(),
        ok: false,
        error: Some(format!("{err:#}")),
        targets: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        run_exit_code: None,
        stats,
    }
}

#[derive(Debug)]
struct EvictionDigestChanged {
    producer_key: String,
    rel_path: String,
}

impl fmt::Display for EvictionDigestChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CAS eviction recovery changed digest for '{}' (producer '{}')",
            self.rel_path, self.producer_key
        )
    }
}

impl Error for EvictionDigestChanged {}

struct Engine {
    repo_root: PathBuf,
    canon_repo_root: PathBuf,
    out_dir: PathBuf,
    scratch_root: PathBuf,
    cas: Cas,
    store: GraphStore,
    stats: Stats,
    bzl_cache: HashMap<String, FrozenModule>,
    bzl_eval_depth: usize,
    host_file_cache: HashMap<String, FileObservation>,
    active_stack: Vec<String>,
    active_set: HashSet<String>,
    recovered_producers: HashSet<String>,
    run_test_rerun: bool,
}

impl Engine {
    fn open(repo_override: Option<&Path>, cwd: &Path) -> Result<(Self, String)> {
        let repo_root = find_repo_root(repo_override, cwd)?;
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
        let mut engine = Self {
            repo_root,
            canon_repo_root,
            out_dir,
            scratch_root,
            cas,
            store,
            stats,
            bzl_cache: HashMap::new(),
            bzl_eval_depth: 0,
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
        Ok((engine, current_package))
    }

    fn run_with_eviction_retry<T>(
        &mut self,
        mut op: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let mut retried_producers = HashSet::new();
        loop {
            match op(self) {
                Err(err) => {
                    let Some(evicted) = err.downcast_ref::<EvictionDigestChanged>() else {
                        return Err(err);
                    };
                    if !retried_producers.insert(evicted.producer_key.clone()) {
                        return Err(err);
                    }
                    // Mark dependents suspect so the retry re-evaluates against the recovered digest.
                    self.store.mark_downstream_suspect(
                        slice::from_ref(&evicted.producer_key),
                        &mut self.stats,
                    )?;
                }
                ok => return ok,
            }
        }
    }

    fn cmd_build(&mut self, patterns: &[String], current_package: &str) -> Result<CommandOutput> {
        let target_refs = self.expand_patterns(patterns, current_package, false)?;
        let mut materialized = Vec::new();
        let mut seen_materialized = BTreeSet::new();
        let mut targets = Vec::with_capacity(target_refs.len());
        for target_ref in &target_refs {
            let label = target_ref.label.canonical();
            let build = self.demand_target_build(&label)?;
            let paths =
                self.materialize_target_outputs(&build, &label, target_ref.subtarget.as_deref())?;
            for path in paths {
                if seen_materialized.insert(path.clone()) {
                    materialized.push(path);
                }
            }
            targets.push(target_ref.canonical());
        }
        Ok(CommandOutput {
            command: "build".to_string(),
            ok: true,
            error: None,
            targets,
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
        let labels: Vec<String> = self
            .expand_patterns(patterns, current_package, true)?
            .into_iter()
            .map(|target_ref| target_ref.label.canonical())
            .collect();
        let mut reports = Vec::new();
        let mut all_passed = true;
        for label in &labels {
            let (resolved_label, decl) = self.resolve_test_target(label)?;
            let mut report = match decl {
                TargetDecl::TestRule { .. } => {
                    if case_filter.is_some() {
                        bail!("--case filter is only supported on mapped_test_rule targets");
                    }
                    self.execute_single_test_target(&resolved_label, rerun)?
                }
                TargetDecl::MappedTestRule { .. } => {
                    self.execute_mapped_test_target(&resolved_label, case_filter, rerun)?
                }
                _ => unreachable!(),
            };
            report.label = label.clone();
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

    fn resolve_test_target(&mut self, label: &str) -> Result<(String, TargetDecl)> {
        let mut current = label.to_string();
        let mut visited_order = Vec::new();
        let mut visited_set = HashSet::new();
        loop {
            if !visited_set.insert(current.clone()) {
                let pos = visited_order
                    .iter()
                    .position(|seen| seen == &current)
                    .unwrap_or(0);
                let mut cycle = visited_order[pos..].to_vec();
                cycle.push(current);
                bail!("dependency cycle detected: {}", cycle.join(" -> "));
            }
            visited_order.push(current.clone());
            let decl = self.demand_target_decl(&current)?;
            match decl {
                TargetDecl::TestRule { .. } | TargetDecl::MappedTestRule { .. } => {
                    return Ok((current, decl));
                }
                TargetDecl::Alias { actual, .. } => {
                    let pkg = TargetLabel::parse(&current, "")?.package;
                    let parsed_ref = LabelRef::parse(&actual, &pkg)?;
                    if parsed_ref.subtarget.is_some() {
                        bail!("target '{label}' is not a test target");
                    }
                    current = parsed_ref.label.canonical();
                }
                _ => bail!("target '{label}' is not a test target"),
            }
        }
    }

    fn prepare_run(
        &mut self,
        target: &str,
        current_package: &str,
    ) -> Result<(String, Vec<String>, PathBuf)> {
        let label = TargetLabel::parse(target, current_package)?.canonical();
        let build = self.demand_target_build(&label)?;
        let materialized = self.materialize_target_outputs(&build, &label, None)?;
        let exe_art = build
            .run_executable
            .as_ref()
            .ok_or_else(|| anyhow!("target '{label}' has no runnable executable"))?;
        let exe_path = self.artifact_out_path(&label, exe_art)?;
        Ok((label, materialized, exe_path))
    }

    fn expand_patterns(
        &mut self,
        patterns: &[String],
        current_package: &str,
        tests_only: bool,
    ) -> Result<Vec<LabelRef>> {
        let mut target_refs = Vec::new();
        for raw in patterns {
            match TargetPattern::parse(raw, current_package)? {
                TargetPattern::Single(target_ref) => {
                    if tests_only && target_ref.subtarget.is_some() {
                        bail!("target '{}' is not a test target", target_ref.canonical());
                    }
                    target_refs.push(target_ref);
                }
                TargetPattern::Subtree(prefix) => {
                    let pkg_rec = self.demand_key(&Key::RepoPackages)?;
                    let Some(Value::RepoPackages { packages }) = pkg_rec.value else {
                        bail!("missing repo packages value");
                    };
                    for pkg in packages {
                        let in_subtree = prefix.is_empty()
                            || pkg == prefix
                            || pkg
                                .strip_prefix(&prefix)
                                .is_some_and(|rest| rest.starts_with('/'));
                        if !in_subtree {
                            continue;
                        }
                        let build_rec = self.demand_key(&Key::BuildPackage { package: pkg })?;
                        let Some(Value::BuildPackage { targets, .. }) = build_rec.value else {
                            continue;
                        };
                        for (label, decl) in targets {
                            if !tests_only || decl.is_test() {
                                target_refs.push(LabelRef {
                                    label: TargetLabel::parse(&label, "")?,
                                    subtarget: None,
                                });
                            }
                        }
                    }
                }
            }
        }
        target_refs.sort();
        target_refs.dedup();
        if target_refs.is_empty() {
            bail!("target pattern matched zero targets");
        }
        Ok(target_refs)
    }
}

#[cfg(test)]
#[path = "../tests/unit_engine.rs"]
mod tests;
