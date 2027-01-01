use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::cache::SweepStats;
use crate::cache::TMP_STALE_ZERO_AGE;
use crate::cache::local::LocalCache;
use crate::cli::CliArgs;
use crate::cli::Command;
use crate::cli::StaleCleanArg;
use crate::cli::progress::BuildPhase;
use crate::daemon::PreparedRun;
use crate::engine::CommandSession;
use crate::engine::EvictionDigestChanged;
use crate::engine::materialize::collect_default_artifacts;
use crate::engine::query::AqueryResult;
use crate::engine::query::eval_aquery;
use crate::engine::query::eval_cquery;
use crate::engine::query::eval_uquery;
use crate::engine::scheduler::CallStack;
use crate::engine::testing::TestOptions;
use crate::exec::local::render_cmd_args_with_tsets;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::remove_if_exists;
use crate::model::ActionFailure;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CleanReport;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::CommandOutput;
use crate::model::ConfiguredLabel;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::TSet;
use crate::model::Value;
use crate::repo::DefaultRepoResolver;
use crate::repo::RepoResolver;
use crate::repo::ResolveOptions;
use crate::repo::git_fetch::GitCache;
use crate::repo::load_effective_storage_config;
use crate::repo::manifest::LOCK_FILE_NAME;
use crate::repo::manifest::LOCK_VERSION;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::LockedRepo;
use crate::repo::manifest::format_lock_file;
use crate::repo::user_config_path;
use crate::starlark::conv_cmd_json::collect_cmd_inputs_with_tsets;
use crate::store::collect_live_cas_refs_from_db;
use crate::store::lock_state;

impl CommandSession<'_> {
    pub(super) fn run_build(
        &self,
        raw_targets: &[String],
        current_pkg: &str,
        materialize: bool,
    ) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let expanded = self.expand_targets_with_wildcard(raw_targets, current_pkg, &stack)?;
        let config_id = self.target_config_id();
        let prefetch_targets: Vec<(ConfiguredLabel, Option<String>)> = expanded
            .iter()
            .map(|(label, subtarget, _)| {
                (
                    ConfiguredLabel {
                        target: label.clone(),
                        config: config_id.clone(),
                    },
                    subtarget.clone(),
                )
            })
            .collect();
        self.run_with_eviction_retry(|| {
            self.prefetch_actions_for_targets(&prefetch_targets, &stack)?;
            Ok(((), false))
        })?;
        let results = self
            .scheduler
            .map_parallel(expanded, |(label, subtarget, is_wildcard)| {
                let configured = ConfiguredLabel {
                    target: label.clone(),
                    config: config_id.clone(),
                };
                let (outputs, incompatible) = self.run_with_eviction_retry(|| {
                    self.build_target(&configured, subtarget.as_deref(), materialize, &stack)
                })?;
                if incompatible {
                    if !is_wildcard {
                        bail!(
                            "target '{}' is incompatible with the target platform",
                            label.canonical()
                        );
                    }
                    return Ok(None);
                }
                let display = match subtarget {
                    Some(sub) => format!("{}[{sub}]", label.canonical()),
                    None => label.canonical(),
                };
                Ok(Some((display, outputs)))
            });
        let mut built_targets = Vec::new();
        let mut materialized = Vec::new();
        for item in results {
            if let Some((display, outputs)) = item? {
                built_targets.push(display);
                materialized.extend(outputs);
            }
        }
        Ok(CommandOutput {
            command: "build".to_string(),
            ok: true,
            error: None,
            failure: None,
            targets: built_targets,
            aquery_actions: Vec::new(),
            materialized,
            test_reports: Vec::new(),
            clean_report: None,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    pub(super) fn run_test(
        &self,
        raw_targets: &[String],
        current_pkg: &str,
        options: &TestOptions,
    ) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let expanded = self.expand_targets_with_wildcard(raw_targets, current_pkg, &stack)?;
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        let mut wildcard_by_label = BTreeMap::new();
        for (label, _, is_wildcard) in expanded {
            if is_wildcard {
                let (decl, _) = self.demand_target_decl(&label, &stack)?;
                if !decl.is_test {
                    continue;
                }
            }
            let key = label.canonical();
            wildcard_by_label
                .entry(key.clone())
                .and_modify(|flag: &mut bool| *flag &= is_wildcard)
                .or_insert(is_wildcard);
            if seen.insert(key) {
                candidates.push(label);
            }
        }
        let test_labels = self.expand_test_targets(&candidates, &stack)?;
        self.run_with_eviction_retry(|| {
            self.prefetch_actions_for_tests(&test_labels, &stack)?;
            Ok(((), false))
        })?;
        let work_items: Vec<_> = test_labels
            .iter()
            .map(|label| {
                let is_wildcard = wildcard_by_label
                    .get(&label.canonical())
                    .copied()
                    .unwrap_or(false);
                (label.clone(), is_wildcard)
            })
            .collect();
        self.progress.set_phase(BuildPhase::Testing);
        self.progress.add_work(work_items.len());
        let results = self
            .scheduler
            .map_parallel(work_items, |(label, is_wildcard)| {
                let target_name = label.canonical();
                self.progress
                    .work_item_started(&target_name, 0, "Test", &target_name);
                let outcome = self
                    .run_with_eviction_retry(|| self.execute_test_target(&label, options, &stack));
                let failed = outcome.as_ref().map_or(true, |(report, _)| !report.passed);
                self.progress
                    .work_item_finished(&target_name, 0, "Test", &target_name, failed);
                let (report, incompatible) = outcome?;
                if incompatible {
                    if !is_wildcard {
                        bail!(
                            "test target '{}' is incompatible with the target platform",
                            label.canonical()
                        );
                    }
                    return Ok(None);
                }
                Ok(Some(report))
            });
        let mut reports = Vec::new();
        let mut all_ok = true;
        let mut reported_labels = Vec::new();
        for item in results {
            if let Some(report) = item? {
                all_ok &= report.passed;
                reported_labels.push(report.label.clone());
                reports.push(report);
            }
        }
        Ok(CommandOutput {
            command: "test".to_string(),
            ok: all_ok,
            error: None,
            failure: None,
            targets: reported_labels,
            aquery_actions: Vec::new(),
            materialized: Vec::new(),
            test_reports: reports,
            clean_report: None,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    pub(super) fn run_executable(
        &self,
        raw_target: &str,
        current_pkg: &str,
        run_args: &[String],
        caller_cwd: &Path,
    ) -> Result<CommandOutput> {
        let (prepared, mut output) = self.prepare_executable(raw_target, current_pkg, run_args)?;
        let mut cmd = ProcessCommand::new(&prepared.program);
        cmd.args(&prepared.fixed_args)
            .args(&prepared.run_args)
            .current_dir(caller_cwd);
        let status = cmd.status()?;
        let code = status.code().unwrap_or(1);
        output.ok = code == 0;
        output.run_exit_code = Some(code);
        Ok(output)
    }

    /// Builds and materializes a runnable target, returning its prepared command and build report.
    pub fn prepare_executable(
        &self,
        raw_target: &str,
        current_pkg: &str,
        run_args: &[String],
    ) -> Result<(PreparedRun, CommandOutput)> {
        let stack = CallStack::default();
        let expanded = self.expand_patterns(
            slice::from_ref(&raw_target.to_string()),
            &self.repo_graph.root,
            current_pkg,
            &stack,
        )?;
        if expanded.len() != 1 {
            bail!(
                "weld run expects exactly 1 target, '{raw_target}' matched {}",
                expanded.len()
            );
        }
        let (label, subtarget) = expanded.into_iter().next().expect("checked len == 1");
        let configured = ConfiguredLabel {
            target: label.clone(),
            config: self.target_config_id(),
        };
        let (analysis, _) = self.demand_target_analysis(&configured, &stack)?;
        if analysis.incompatible {
            bail!(
                "target '{}' is incompatible with the target platform",
                label.canonical()
            );
        }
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
        let watch_notify = match run_info.get("watch_notify") {
            None | Some(ProviderValue::None) => false,
            Some(ProviderValue::Bool(value)) => *value,
            Some(_) => bail!(
                "target '{}' has invalid RunInfo.watch_notify (expected bool)",
                label.canonical()
            ),
        };
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let mut run_inputs = Vec::new();
        collect_cmd_inputs_with_tsets(cmd_spec, &resolve_tset, &mut run_inputs);
        let mut prefetch_roots = run_inputs.clone();
        self.collect_transitive_validation_artifacts(&configured, &mut prefetch_roots)?;
        collect_default_artifacts(&providers, &mut prefetch_roots);
        self.run_with_eviction_retry(|| {
            self.prefetch_actions_for_artifacts(&prefetch_roots, &stack)?;
            Ok(((), false))
        })?;
        let (materialized, _) = self.run_with_eviction_retry(|| {
            let (mut built, _) =
                self.build_target(&configured, subtarget.as_deref(), true, &stack)?;
            let mut extra = self.materialize_artifact_list(&label, &run_inputs, &stack)?;
            built.append(&mut extra);
            Ok((built, false))
        })?;
        let resolved_cmd = self.rewrite_external_sources(cmd_spec)?.with_absolute();
        let argv =
            render_cmd_args_with_tsets(&resolved_cmd, &self.runtime.root_repo_dir, &resolve_tset)?;
        let (program, fixed_args) = argv.split_first().ok_or_else(|| {
            anyhow!(
                "executable '{}' expanded to empty command",
                label.canonical()
            )
        })?;
        let prog_path = if Path::new(program).is_absolute() {
            PathBuf::from(program)
        } else {
            self.runtime.root_repo_dir.join(program)
        };
        Ok((
            PreparedRun {
                program: prog_path.to_string_lossy().to_string(),
                fixed_args: fixed_args.to_vec(),
                run_args: run_args.to_vec(),
                watch_notify,
            },
            CommandOutput {
                command: "run".to_string(),
                ok: true,
                error: None,
                failure: None,
                targets: vec![label.canonical()],
                aquery_actions: Vec::new(),
                materialized,
                test_reports: Vec::new(),
                clean_report: None,
                run_exit_code: None,
                stats: Stats::default(),
            },
        ))
    }

    pub(super) fn run_uquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let results = eval_uquery(self, expr, &self.repo_graph.root, current_pkg, &stack)?;
        Ok(CommandOutput {
            command: "uquery".to_string(),
            ok: true,
            error: None,
            failure: None,
            targets: results,
            aquery_actions: Vec::new(),
            materialized: Vec::new(),
            test_reports: Vec::new(),
            clean_report: None,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    pub(super) fn run_cquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let results = eval_cquery(self, expr, &self.repo_graph.root, current_pkg, &stack)?;
        Ok(CommandOutput {
            command: "cquery".to_string(),
            ok: true,
            error: None,
            failure: None,
            targets: results,
            aquery_actions: Vec::new(),
            materialized: Vec::new(),
            test_reports: Vec::new(),
            clean_report: None,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    pub(super) fn run_aquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let (targets, aquery_actions) =
            match eval_aquery(self, expr, &self.repo_graph.root, current_pkg, &stack)? {
                AqueryResult::Actions(actions) => (Vec::new(), actions),
                AqueryResult::Paths(paths) => (paths, Vec::new()),
            };
        Ok(CommandOutput {
            command: "aquery".to_string(),
            ok: true,
            error: None,
            failure: None,
            targets,
            aquery_actions,
            materialized: Vec::new(),
            test_reports: Vec::new(),
            clean_report: None,
            run_exit_code: None,
            stats: Stats::default(),
        })
    }

    pub(super) fn reconcile_config_values(&self) -> Result<Vec<Vec<u8>>> {
        self.reconcile_nodes_by_kind(KeyKind::ConfigValue, |key| {
            let Key::ConfigValue { repo, section, key } = key else {
                return Ok(None);
            };
            Ok(Some(Value::ConfigValue {
                value: self.read_config_key(repo.as_ref(), &section, &key),
            }))
        })
    }

    pub(super) fn reconcile_repo_toolchains(&self) -> Result<Vec<Vec<u8>>> {
        self.reconcile_nodes_by_kind(KeyKind::RepoToolchains, |key| {
            if !matches!(key, Key::RepoToolchains) {
                return Ok(None);
            }
            Ok(Some(Value::RepoToolchains(
                self.toolchain_candidates.clone(),
            )))
        })
    }

    pub(super) fn reconcile_repo_aliases(&self) -> Result<Vec<Vec<u8>>> {
        self.reconcile_nodes_by_kind(KeyKind::RepoAlias, |key| {
            let Key::RepoAlias { repo, alias } = key else {
                return Ok(None);
            };
            Ok(Some(Value::RepoAlias(
                self.resolve_repo_alias_value(&repo, &alias),
            )))
        })
    }

    pub(super) fn reconcile_host_files(&self) -> Result<Vec<Vec<u8>>> {
        let mut stats = Stats::default();
        let changed = self.reconcile_nodes_by_kind(KeyKind::HostFile, |key| {
            let Key::HostFile { path } = key else {
                return Ok(None);
            };
            Ok(Some(Value::HostFile(
                self.cache.local().observe_host_file(&path, &mut stats)?,
            )))
        })?;
        self.counters
            .files_hashed
            .fetch_add(stats.files_hashed, Ordering::Relaxed);
        Ok(changed)
    }

    fn reconcile_nodes_by_kind(
        &self,
        kind: KeyKind,
        mut compute_current: impl FnMut(Key) -> Result<Option<Value>>,
    ) -> Result<Vec<Vec<u8>>> {
        let mut changed = Vec::new();
        for record in self.store.list_nodes_by_kind(kind)? {
            let Ok(key) = Key::decode(&record.key) else {
                continue;
            };
            let Some(current) = compute_current(key)? else {
                continue;
            };
            if record
                .value
                .as_deref()
                .is_some_and(|prev| prev.semantic_eq(&current))
            {
                if record.state != NodeState::Valid {
                    self.store
                        .promote_node_valid(&record.key, self.store.run_id())?;
                }
                continue;
            }
            let updated = NodeRecord {
                state: NodeState::Valid,
                value_rev: self.store.alloc_rev(),
                value: Some(Arc::new(current)),
                error: None,
                updated_run_id: self.store.run_id(),
                ..record
            };
            changed.push(updated.key.clone());
            self.store.put_node(updated, None)?;
        }
        Ok(changed)
    }

    pub(crate) fn finalize_stats(&self, stats: &mut Stats, start: Instant) {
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
        stats.action_cache_local_hits = self
            .counters
            .action_cache_local_hits
            .load(Ordering::Relaxed);
        stats.action_cache_remote_hits = self
            .counters
            .action_cache_remote_hits
            .load(Ordering::Relaxed);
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

    fn expand_targets_with_wildcard(
        &self,
        raw_targets: &[String],
        current_pkg: &str,
        stack: &CallStack,
    ) -> Result<Vec<(CanonicalLabel, Option<String>, bool)>> {
        let mut out = Vec::new();
        let mut seen = BTreeMap::new();
        for raw in raw_targets {
            let is_wildcard = raw.contains("...") || raw.ends_with(":all");
            let expanded = self.expand_patterns(
                slice::from_ref(raw),
                &self.repo_graph.root,
                current_pkg,
                stack,
            )?;
            for (label, subtarget) in expanded {
                let key = (label.canonical(), subtarget.clone());
                if let Some(idx) = seen.get(&key) {
                    let entry: &mut (_, _, bool) = &mut out[*idx];
                    entry.2 &= is_wildcard;
                    continue;
                }
                seen.insert(key, out.len());
                out.push((label, subtarget, is_wildcard));
            }
        }
        Ok(out)
    }

    fn rewrite_external_sources(&self, spec: &CmdArgsSpec) -> Result<CmdArgsSpec> {
        let mut parts = Vec::with_capacity(spec.parts.len());
        for part in &spec.parts {
            parts.push(match part {
                CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                    match self.external_source_abs_path(id)? {
                        Some(abs) => CmdArgPart::Literal(abs),
                        None => part.clone(),
                    }
                }
                CmdArgPart::Nested(inner) => {
                    CmdArgPart::Nested(self.rewrite_external_sources(inner)?)
                }
                CmdArgPart::TSetProjection {
                    root_id,
                    name,
                    order,
                } => {
                    let tset = TSet {
                        root_id: root_id.clone(),
                    };
                    let mut expanded = Vec::new();
                    for (_, node) in
                        tset.traverse(*order, &|id| self.store.get_tset_node(id).ok().flatten())
                    {
                        if let Some(projected) = node.args_projections.get(name) {
                            expanded.push(CmdArgPart::Nested(
                                self.rewrite_external_sources(projected)?,
                            ));
                        }
                    }
                    CmdArgPart::Nested(CmdArgsSpec {
                        parts: expanded,
                        ..CmdArgsSpec::default()
                    })
                }
                CmdArgPart::Literal(_) => part.clone(),
            });
        }
        Ok(CmdArgsSpec {
            parts,
            ..spec.clone()
        })
    }

    fn external_source_abs_path(&self, id: &ArtifactId) -> Result<Option<String>> {
        match id {
            ArtifactId::Source { repo, path, .. } if !repo.is_root() => Ok(Some(
                self.repo_root_of(repo)?
                    .join(path)
                    .to_string_lossy()
                    .to_string(),
            )),
            ArtifactId::Projected { base, sub_path } => {
                Ok(self.external_source_abs_path(base)?.map(|root| {
                    PathBuf::from(root)
                        .join(sub_path)
                        .to_string_lossy()
                        .to_string()
                }))
            }
            _ => Ok(None),
        }
    }

    fn run_with_eviction_retry<T>(&self, mut action: impl FnMut() -> Result<T>) -> Result<T> {
        const MAX_RETRIES: usize = 16;
        for attempt in 0..=MAX_RETRIES {
            match action() {
                Ok(val) => return Ok(val),
                Err(err) => {
                    if let Some(changed) = err.downcast_ref::<EvictionDigestChanged>()
                        && attempt < MAX_RETRIES
                    {
                        self.store
                            .mark_downstream_suspect(slice::from_ref(&changed.producer_key))?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        unreachable!()
    }
}

pub(super) fn parse_repo_overrides(raw: &[String]) -> Result<BTreeMap<String, PathBuf>> {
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

pub(super) fn run_clean(repo_root: &Path, start: Instant) -> Result<CommandOutput> {
    let out_dir = repo_root.join("weld-out");
    if fs::symlink_metadata(&out_dir).is_ok_and(|meta| is_symlink_or_reparse(&meta)) {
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
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        run_exit_code: None,
        stats: Stats {
            schema_version: SCHEMA_VERSION,
            semantics_version: SEMANTICS_VERSION,
            duration_ms: start.elapsed().as_millis() as u64,
            ..Stats::default()
        },
    })
}

pub(super) fn run_clean_stale(
    repo_root: &Path,
    stale_arg: StaleCleanArg,
    start: Instant,
) -> Result<CommandOutput> {
    let days = resolve_stale_clean_days(repo_root, stale_arg)?;
    let out_dir = repo_root.join("weld-out");
    if fs::symlink_metadata(&out_dir).is_ok_and(|meta| is_symlink_or_reparse(&meta)) {
        bail!(
            "refusing to clean symlinked output dir {}",
            out_dir.display()
        );
    }
    if !out_dir.is_dir() {
        return Ok(clean_stale_output(SweepStats::default(), start));
    }
    let _lock = lock_state(&out_dir)?;
    let local_cache = LocalCache::open(&out_dir)?;
    run_clean_stale_locked(&out_dir, &local_cache, days, start)
}

pub(super) fn run_clean_stale_locked(
    out_dir: &Path,
    local_cache: &LocalCache,
    days: u32,
    start: Instant,
) -> Result<CommandOutput> {
    let swept = if days == 0 {
        let live_refs = collect_live_cas_refs_from_db(&out_dir.join("graph.db"))?;
        let mut stats = local_cache.prune_unreferenced(&live_refs)?;
        let tmp_stats = local_cache.sweep_tmp_older_than(TMP_STALE_ZERO_AGE)?;
        stats.entries_removed += tmp_stats.entries_removed;
        stats.bytes_removed += tmp_stats.bytes_removed;
        stats
    } else {
        local_cache.sweep_stale(Duration::from_secs(u64::from(days) * 86_400), &|| false)?
    };
    Ok(clean_stale_output(swept, start))
}

pub(super) fn resolve_stale_clean_days(repo_root: &Path, stale_arg: StaleCleanArg) -> Result<u32> {
    match stale_arg {
        StaleCleanArg::Days(days) => Ok(days),
        StaleCleanArg::ConfigDefault => Ok(load_effective_storage_config(
            repo_root,
            user_config_path().as_deref(),
        )?
        .stale_cas_days),
    }
}

fn clean_stale_output(swept: SweepStats, start: Instant) -> CommandOutput {
    CommandOutput {
        command: "clean".to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: Some(CleanReport {
            entries_removed: swept.entries_removed,
            bytes_removed: swept.bytes_removed,
        }),
        run_exit_code: None,
        stats: Stats {
            schema_version: SCHEMA_VERSION,
            semantics_version: SEMANTICS_VERSION,
            duration_ms: start.elapsed().as_millis() as u64,
            ..Stats::default()
        },
    }
}

pub(super) fn run_lock(repo_root: &Path, args: &CliArgs, start: Instant) -> Result<CommandOutput> {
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
            user_config_path: user_config_path(),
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
        let (origin, subdir) = match entry.canonical_origin.split_once('#') {
            Some((base, sub)) => (base.to_string(), Some(sub.to_string())),
            None => (entry.canonical_origin.clone(), None),
        };
        locked.push(LockedRepo {
            name: id.as_str().to_string(),
            origin,
            subdir,
            rev: rev.clone(),
        });
    }
    let formatted = format_lock_file(&LockFile {
        version: LOCK_VERSION,
        repos: locked,
    });
    fs::write(repo_root.join(LOCK_FILE_NAME), formatted)?;
    Ok(CommandOutput {
        command: "lock".to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        run_exit_code: None,
        stats: Stats {
            schema_version: SCHEMA_VERSION,
            semantics_version: SEMANTICS_VERSION,
            duration_ms: start.elapsed().as_millis() as u64,
            ..Stats::default()
        },
    })
}

pub(crate) fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Build { .. } => "build",
        Command::Test { .. } => "test",
        Command::Run { .. } => "run",
        Command::Uquery { .. } => "uquery",
        Command::Cquery { .. } => "cquery",
        Command::Aquery { .. } => "aquery",
        Command::Clean { .. } => "clean",
        Command::Lock => "lock",
        Command::Repo(_) => "repo",
        Command::Workspace(_) => "workspace",
        Command::State(_) => "state",
        Command::Daemon(_) => "daemon",
    }
}

pub(crate) fn should_commit(cmd: &Command, _output: &CommandOutput) -> bool {
    match cmd {
        Command::Build { .. } | Command::Run { .. } | Command::Test { .. } => true,
        Command::Uquery { .. }
        | Command::Cquery { .. }
        | Command::Aquery { .. }
        | Command::Clean { .. }
        | Command::Lock
        | Command::Repo(_)
        | Command::Workspace(_)
        | Command::State(_)
        | Command::Daemon(_) => false,
    }
}

pub(crate) fn failed_output(command: &str, error: String) -> CommandOutput {
    CommandOutput {
        command: command.to_string(),
        ok: false,
        error: Some(error),
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        run_exit_code: None,
        stats: Stats::default(),
    }
}

pub(crate) fn failed_output_from_error(command: &str, err: &Error) -> CommandOutput {
    CommandOutput {
        failure: err.downcast_ref::<ActionFailure>().cloned(),
        ..failed_output(command, format!("{err:#}"))
    }
}
