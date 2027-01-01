use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::path::MAIN_SEPARATOR;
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
use anyhow::ensure;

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
use crate::fs_util::atomic_write_bytes;
use crate::fs_util::is_symlink_or_reparse;
use crate::fs_util::remove_if_exists;
use crate::install::InstallRequest;
use crate::install::PreparedInstall;
use crate::install::commit_install;
use crate::install::install_root_dir;
use crate::install::resolve_bin_dir;
use crate::install::validate_install_name;
use crate::model::ActionFailure;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CasRetention;
use crate::model::CleanReport;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::CommandOutput;
use crate::model::ConfiguredLabel;
use crate::model::InstallReport;
use crate::model::InstallSource;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::LockChange;
use crate::model::LockReport;
use crate::model::MANIFEST_FILE;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RepoId;
use crate::model::SCHEMA_VERSION;
use crate::model::SEMANTICS_VERSION;
use crate::model::Stats;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::Value;
use crate::model::label::normalize_rel_path;
use crate::repo::DefaultRepoResolver;
use crate::repo::RefreshDeps;
use crate::repo::RepoGraph;
use crate::repo::RepoResolver;
use crate::repo::ResolveOptions;
use crate::repo::git_fetch::GitCache;
use crate::repo::git_fetch::normalize_git_origin;
use crate::repo::load_effective_install_config;
use crate::repo::load_effective_storage_config;
use crate::repo::manifest::LOCK_FILE_NAME;
use crate::repo::manifest::LOCK_VERSION;
use crate::repo::manifest::LockFile;
use crate::repo::manifest::LockedRepo;
use crate::repo::manifest::format_lock_file;
use crate::repo::manifest::parse_lock_file;
use crate::repo::resolve::build_locked_revs;
use crate::repo::user_config_path;
use crate::starlark::conv_cmd_json::collect_cmd_inputs_with_tsets;
use crate::store::collect_frontier_cas_refs_from_db;
use crate::store::collect_live_cas_refs_from_db;
use crate::store::lock_state;

pub(super) struct InstallOptions<'a> {
    pub target: &'a str,
    pub source: InstallSource,
    pub name: Option<&'a str>,
    pub bin_dir: Option<&'a Path>,
    pub force: bool,
}

struct ResolvedRunnable {
    label: CanonicalLabel,
    subtarget: Option<String>,
    configured: ConfiguredLabel,
    providers: ProviderMap,
    cmd_spec: CmdArgsSpec,
    watch_notify: bool,
}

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
        let mut prefetch_targets = Vec::with_capacity(expanded.len());
        let mut wildcards = Vec::with_capacity(expanded.len());
        for (target, subtarget, is_wildcard) in expanded {
            prefetch_targets.push((
                ConfiguredLabel {
                    target,
                    config: config_id.clone(),
                },
                subtarget,
            ));
            wildcards.push(is_wildcard);
        }
        self.run_with_eviction_retry(&stack, |attempt_stack| {
            self.prefetch_actions_for_targets(&prefetch_targets, attempt_stack)
        })?;
        let work_items: Vec<_> = prefetch_targets.into_iter().zip(wildcards).collect();
        let results =
            self.scheduler
                .map_parallel(work_items, |((configured, subtarget), is_wildcard)| {
                    let (outputs, incompatible) =
                        self.run_with_eviction_retry(&stack, |attempt_stack| {
                            self.build_target(
                                &configured,
                                subtarget.as_deref(),
                                materialize,
                                attempt_stack,
                            )
                        })?;
                    if incompatible {
                        if !is_wildcard {
                            bail!(
                                "target '{}' is incompatible with the target platform",
                                configured.target.canonical()
                            );
                        }
                        return Ok(None);
                    }
                    let display = format_target_display(&configured.target, subtarget.as_deref());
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
            targets: built_targets,
            materialized,
            ..ok_output("build")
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
        let mut candidates: Vec<(CanonicalLabel, bool)> = Vec::new();
        let mut candidate_idx: BTreeMap<CanonicalLabel, usize> = BTreeMap::new();
        for (label, _, is_wildcard) in expanded {
            if is_wildcard {
                let (decl, _) = self.demand_target_decl(&label, &stack)?;
                if !decl.is_test {
                    continue;
                }
            }
            match candidate_idx.get(&label) {
                Some(&idx) => candidates[idx].1 &= is_wildcard,
                None => {
                    candidate_idx.insert(label.clone(), candidates.len());
                    candidates.push((label, is_wildcard));
                }
            }
        }
        let work_items = self.expand_test_targets_with_wildcard(&candidates, &stack)?;
        let test_labels: Vec<CanonicalLabel> =
            work_items.iter().map(|(label, _)| label.clone()).collect();
        self.run_with_eviction_retry(&stack, |attempt_stack| {
            self.prefetch_actions_for_tests(&test_labels, attempt_stack)
        })?;
        self.progress.set_phase(BuildPhase::Testing);
        self.progress.add_work(work_items.len());
        let results = self
            .scheduler
            .map_parallel(work_items, |(label, is_wildcard)| {
                let target_name = label.canonical();
                self.progress
                    .work_item_started(&target_name, 0, "Test", &target_name);
                let outcome = self.run_with_eviction_retry(&stack, |attempt_stack| {
                    self.execute_test_target(&label, options, attempt_stack)
                });
                let failed = outcome.as_ref().map_or(true, |(report, _)| !report.passed);
                self.progress.work_item_finished(&target_name, 0, failed);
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
            ok: all_ok,
            targets: reported_labels,
            test_reports: reports,
            ..ok_output("test")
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
        let runnable = self.resolve_runnable_target(raw_target, current_pkg, "run", &stack)?;
        let resolve_tset = |id: &str| self.resolve_tset(id);
        let mut run_inputs = Vec::new();
        collect_cmd_inputs_with_tsets(&runnable.cmd_spec, &resolve_tset, &mut run_inputs);
        let mut default_ids = Vec::new();
        collect_default_artifacts(&runnable.providers, &mut default_ids);
        let mut prefetch_roots = run_inputs.clone();
        self.collect_transitive_validation_artifacts(&runnable.configured, &mut prefetch_roots)?;
        prefetch_roots.extend(default_ids.iter().cloned());
        let already_built: BTreeSet<ArtifactId> = default_ids.into_iter().collect();
        self.run_with_eviction_retry(&stack, |attempt_stack| {
            self.prefetch_actions_for_artifacts(&prefetch_roots, attempt_stack)
        })?;
        let materialized = self.run_with_eviction_retry(&stack, |attempt_stack| {
            let (mut built, _) = self.build_target(
                &runnable.configured,
                runnable.subtarget.as_deref(),
                true,
                attempt_stack,
            )?;
            let mut extra = self.materialize_artifact_list(
                &runnable.label,
                &run_inputs,
                &already_built,
                attempt_stack,
            )?;
            built.append(&mut extra);
            Ok(built)
        })?;
        let resolved_cmd = self
            .rewrite_external_sources(&runnable.cmd_spec, None)?
            .with_absolute();
        let argv = resolved_cmd.render_args(Some(&self.runtime.root_repo_dir), &resolve_tset)?;
        let display_target = format_target_display(&runnable.label, runnable.subtarget.as_deref());
        let (program, fixed_args) = argv
            .split_first()
            .ok_or_else(|| anyhow!("executable '{display_target}' expanded to empty command"))?;
        // Keep bare PATH command names untouched so OS execution searches PATH instead of root_repo_dir.
        let prog_path = if !Path::new(program).is_absolute()
            && (program.contains(MAIN_SEPARATOR) || program.contains('/'))
        {
            self.runtime.root_repo_dir.join(program)
        } else {
            PathBuf::from(program)
        };
        Ok((
            PreparedRun {
                program: prog_path.to_string_lossy().to_string(),
                fixed_args: fixed_args.to_vec(),
                run_args: run_args.to_vec(),
                watch_notify: runnable.watch_notify,
            },
            CommandOutput {
                targets: vec![display_target],
                materialized,
                ..ok_output("run")
            },
        ))
    }

    /// Builds and installs a runnable target as either a standalone executable or self-contained bundle.
    pub(super) fn run_install(
        &self,
        opts: &InstallOptions<'_>,
        current_pkg: &str,
    ) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let runnable = self.resolve_runnable_target(opts.target, current_pkg, "install", &stack)?;
        let install_name = match opts.name {
            Some(explicit) => explicit.to_string(),
            None => default_install_name(&runnable.label, runnable.subtarget.as_deref()),
        };
        validate_install_name(&install_name)?;
        let config_repo = matches!(opts.source, InstallSource::Local { .. })
            .then_some(self.runtime.root_repo_dir.as_path());
        let install_cfg =
            load_effective_install_config(config_repo, user_config_path().as_deref())?;
        let bin_dir = resolve_bin_dir(opts.bin_dir, install_cfg.bin_dir.as_deref())?;
        let install_root = install_root_dir()?;
        let resolve_tset = |id: &str| self.resolve_tset(id);
        let mut all_ids = Vec::new();
        collect_cmd_inputs_with_tsets(&runnable.cmd_spec, &resolve_tset, &mut all_ids);
        collect_default_artifacts(&runnable.providers, &mut all_ids);
        let mut prefetch_roots = all_ids.clone();
        self.collect_transitive_validation_artifacts(&runnable.configured, &mut prefetch_roots)?;
        let resolved = self.run_with_eviction_retry(&stack, |attempt_stack| {
            self.prefetch_actions_for_artifacts(&prefetch_roots, attempt_stack)?;
            self.enforce_validations_transitive(&runnable.configured, attempt_stack)?;
            self.collect_install_artifacts(&all_ids, attempt_stack)
        })?;
        let target_display = format_target_display(&runnable.label, runnable.subtarget.as_deref());
        let prepared =
            classify_install(&runnable.cmd_spec, resolved, &resolve_tset, &target_display)?;
        let (tool, upgraded) = commit_install(
            &InstallRequest {
                install_root: &install_root,
                name: &install_name,
                target: &target_display,
                source: opts.source.clone(),
                bin_dir: &bin_dir,
                force: opts.force,
            },
            prepared,
            self.cache.local(),
            &resolve_tset,
        )?;
        Ok(CommandOutput {
            targets: vec![target_display],
            install_report: Some(InstallReport {
                installs: vec![tool],
                upgraded: Some(upgraded),
                removed: None,
            }),
            ..ok_output("install")
        })
    }

    fn resolve_runnable_target(
        &self,
        raw_target: &str,
        current_pkg: &str,
        command_label: &str,
        stack: &CallStack,
    ) -> Result<ResolvedRunnable> {
        let expanded = self.expand_patterns(
            slice::from_ref(&raw_target.to_string()),
            &self.repo_graph.root,
            current_pkg,
            stack,
        )?;
        if expanded.len() != 1 {
            bail!(
                "weld {command_label} expects exactly 1 target, '{raw_target}' matched {}",
                expanded.len()
            );
        }
        let (label, subtarget) = expanded.into_iter().next().expect("checked len == 1");
        let configured = ConfiguredLabel {
            target: label.clone(),
            config: self.target_config_id(),
        };
        let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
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
        let cmd_spec = cmd_spec.clone();
        let watch_notify = match run_info.get("watch_notify") {
            None | Some(ProviderValue::None) => false,
            Some(ProviderValue::Bool(value)) => *value,
            Some(_) => bail!(
                "target '{}' has invalid RunInfo.watch_notify (expected bool)",
                label.canonical()
            ),
        };
        Ok(ResolvedRunnable {
            label,
            subtarget,
            configured,
            providers,
            cmd_spec,
            watch_notify,
        })
    }

    fn collect_install_artifacts(
        &self,
        ids: &[ArtifactId],
        stack: &CallStack,
    ) -> Result<BTreeMap<ArtifactId, ArtifactValue>> {
        let mut sink = Vec::new();
        let resolved = self.resolve_inputs_deferred(ids.to_vec(), stack, &mut sink)?;
        let pairs: Vec<_> = resolved.iter().collect();
        self.ensure_batch_local_or_recover(&pairs, true, stack)?;
        Ok(resolved)
    }

    pub(super) fn run_uquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let results = eval_uquery(self, expr, &self.repo_graph.root, current_pkg, &stack)?;
        Ok(CommandOutput {
            targets: results,
            ..ok_output("uquery")
        })
    }

    pub(super) fn run_cquery(&self, expr: &str, current_pkg: &str) -> Result<CommandOutput> {
        let stack = CallStack::default();
        let results = eval_cquery(self, expr, &self.repo_graph.root, current_pkg, &stack)?;
        Ok(CommandOutput {
            targets: results,
            ..ok_output("cquery")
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
            targets,
            aquery_actions,
            ..ok_output("aquery")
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
                let key = (label.clone(), subtarget.clone());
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

    fn rewrite_external_sources(
        &self,
        spec: &CmdArgsSpec,
        inherited_absolute_suffix: Option<&str>,
    ) -> Result<CmdArgsSpec> {
        // Apply composed absolute_suffix here because Literal bypasses path transforms downstream.
        let absolute_suffix = match (spec.absolute_suffix.as_deref(), inherited_absolute_suffix) {
            (Some(inner), Some(outer)) => Some(Cow::Owned(format!("{inner}{outer}"))),
            (Some(inner), None) => Some(Cow::Borrowed(inner)),
            (None, Some(outer)) => Some(Cow::Borrowed(outer)),
            (None, None) => None,
        };
        let suffix_ref = absolute_suffix.as_deref();
        let mut parts = Vec::with_capacity(spec.parts.len());
        for part in &spec.parts {
            parts.push(match part {
                CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
                    match self.external_source_abs_path(id)? {
                        Some(mut abs) => {
                            if let Some(suffix) = suffix_ref {
                                abs.push_str(suffix);
                            }
                            CmdArgPart::Literal(abs)
                        }
                        None => part.clone(),
                    }
                }
                CmdArgPart::Nested(inner) => {
                    CmdArgPart::Nested(self.rewrite_external_sources(inner, suffix_ref)?)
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
                    for (_, node) in tset.traverse(*order, &|id| self.resolve_tset(id)) {
                        if let Some(projected) = node.args_projections.get(name) {
                            expanded.push(CmdArgPart::Nested(
                                self.rewrite_external_sources(projected, suffix_ref)?,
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
            delimiter: spec.delimiter.clone(),
            format: spec.format.clone(),
            prepend: spec.prepend.clone(),
            hidden: spec.hidden.clone(),
            hidden_projections: spec.hidden_projections.clone(),
            absolute: spec.absolute,
            relative_to: spec.relative_to.clone(),
            absolute_suffix: spec.absolute_suffix.clone(),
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

    fn run_with_eviction_retry<T>(
        &self,
        base_stack: &CallStack,
        mut action: impl FnMut(&CallStack) -> Result<T>,
    ) -> Result<T> {
        const MAX_TOTAL_RETRIES: usize = 256;
        for attempt in 0..=MAX_TOTAL_RETRIES {
            let attempt_epoch = self.recovery.current_epoch();
            let attempt_stack = base_stack.with_recovery_epoch(attempt_epoch);
            match action(&attempt_stack) {
                Ok(val) => return Ok(val),
                Err(err) => {
                    let Some(changed) = err.downcast_ref::<EvictionDigestChanged>() else {
                        return Err(err);
                    };
                    if attempt >= MAX_TOTAL_RETRIES {
                        return Err(err);
                    }
                    let retried = self.recovery.try_advance_after_eviction(
                        attempt_epoch,
                        changed,
                        |keys| {
                            self.store.mark_downstream_suspect(keys)?;
                            Ok(())
                        },
                    )?;
                    if !retried {
                        return Err(err);
                    }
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
    let out_dir = checked_out_dir(repo_root, "remove")?;
    remove_if_exists(&out_dir)?;
    Ok(CommandOutput {
        stats: timed_stats(start),
        ..ok_output("clean")
    })
}

pub(super) fn run_clean_stale(
    repo_root: &Path,
    stale_arg: StaleCleanArg,
    start: Instant,
) -> Result<CommandOutput> {
    let (days, cas_retention) = resolve_stale_clean_policy(repo_root, stale_arg)?;
    let out_dir = checked_out_dir(repo_root, "clean")?;
    if !out_dir.is_dir() {
        return Ok(clean_stale_output(SweepStats::default(), start));
    }
    let immutable_repos = if days == 0 && cas_retention == CasRetention::Frontier {
        let resolver = DefaultRepoResolver::new(GitCache::default_location()?);
        let graph = resolver.resolve(
            repo_root,
            &ResolveOptions {
                offline: true,
                user_config_path: user_config_path(),
                ..ResolveOptions::default()
            },
        )?;
        collect_immutable_repos(&graph)
    } else {
        HashSet::new()
    };
    let _lock = lock_state(&out_dir)?;
    let local_cache = LocalCache::open(&out_dir)?;
    run_clean_stale_locked(
        &out_dir,
        &local_cache,
        days,
        cas_retention,
        &immutable_repos,
        start,
    )
}

pub(super) fn run_clean_stale_locked(
    out_dir: &Path,
    local_cache: &LocalCache,
    days: u32,
    cas_retention: CasRetention,
    immutable_repos: &HashSet<RepoId>,
    start: Instant,
) -> Result<CommandOutput> {
    let swept = if days == 0 {
        let db_path = out_dir.join("graph.db");
        let live_refs = if cas_retention == CasRetention::Frontier {
            collect_frontier_cas_refs_from_db(&db_path, immutable_repos)?
        } else {
            collect_live_cas_refs_from_db(&db_path)?
        };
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

pub(super) fn resolve_stale_clean_policy(
    repo_root: &Path,
    stale_arg: StaleCleanArg,
) -> Result<(u32, CasRetention)> {
    let storage = load_effective_storage_config(repo_root, user_config_path().as_deref())?;
    let days = match stale_arg {
        StaleCleanArg::Days(days) => days,
        StaleCleanArg::ConfigDefault => storage.stale_cas_days,
    };
    Ok((days, storage.cas_retention))
}

pub(super) fn collect_immutable_repos(graph: &RepoGraph) -> HashSet<RepoId> {
    graph
        .repos
        .keys()
        .filter(|repo| graph.is_immutable(repo))
        .cloned()
        .collect()
}

pub(super) fn run_lock(repo_root: &Path, args: &CliArgs, start: Instant) -> Result<CommandOutput> {
    resolve_and_write_lock(repo_root, args, RefreshDeps::None, "lock", start)
}

pub(super) fn run_update(
    repo_root: &Path,
    deps: &[String],
    args: &CliArgs,
    start: Instant,
) -> Result<CommandOutput> {
    ensure!(!args.locked, "cannot combine --locked with 'weld update'");
    let refresh_deps = if deps.is_empty() {
        RefreshDeps::All
    } else {
        RefreshDeps::Only(deps.iter().cloned().collect())
    };
    resolve_and_write_lock(repo_root, args, refresh_deps, "update", start)
}

fn resolve_and_write_lock(
    repo_root: &Path,
    args: &CliArgs,
    refresh_deps: RefreshDeps,
    command: &'static str,
    start: Instant,
) -> Result<CommandOutput> {
    let lock_path = repo_root.join(LOCK_FILE_NAME);
    let previous_revs = read_previous_lock_revs(&lock_path)?;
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
            refresh_deps: refresh_deps.clone(),
        },
    )?;
    validate_requested_update_deps(&refresh_deps, &graph)?;
    let mut locked = Vec::new();
    let mut updated = Vec::new();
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
        let key = (normalize_git_origin(&origin), subdir.clone());
        let previous_rev = previous_revs.get(&key).cloned();
        if previous_rev.as_deref() != Some(rev.as_str()) {
            updated.push(LockChange {
                name: id.as_str().to_string(),
                previous_rev,
                new_rev: rev.clone(),
            });
        }
        locked.push(LockedRepo {
            name: id.as_str().to_string(),
            origin,
            subdir,
            rev: rev.clone(),
        });
    }
    let total = locked.len();
    let formatted = format_lock_file(&LockFile {
        version: LOCK_VERSION,
        repos: locked,
    });
    atomic_write_bytes(&lock_path, formatted.as_bytes(), false)?;
    Ok(CommandOutput {
        lock_report: Some(LockReport { total, updated }),
        stats: timed_stats(start),
        ..ok_output(command)
    })
}

fn read_previous_lock_revs(lock_path: &Path) -> Result<BTreeMap<(String, Option<String>), String>> {
    if !lock_path.is_file() {
        return Ok(BTreeMap::new());
    }
    let content = fs::read_to_string(lock_path)?;
    let parsed = parse_lock_file(&content)?;
    build_locked_revs(&parsed)
}

fn validate_requested_update_deps(refresh_deps: &RefreshDeps, graph: &RepoGraph) -> Result<()> {
    let RefreshDeps::Only(selected) = refresh_deps else {
        return Ok(());
    };
    let root_aliases = graph.get(&graph.root).map(|entry| &entry.manifest.deps);
    for dep in selected {
        let known_alias = root_aliases.is_some_and(|deps| deps.contains_key(dep));
        let known_repo = graph
            .repos
            .keys()
            .any(|id| !id.is_root() && id.as_str() == dep);
        if !known_alias && !known_repo {
            bail!("unknown dependency '{dep}' in {MANIFEST_FILE}");
        }
    }
    Ok(())
}

fn classify_install(
    cmd_spec: &CmdArgsSpec,
    resolved: BTreeMap<ArtifactId, ArtifactValue>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    target_display: &str,
) -> Result<PreparedInstall> {
    let probe_root = Path::new("__WELD_INSTALL_PROBE__");
    let argv_probe = cmd_spec
        .with_absolute()
        .render_args(Some(probe_root), resolve_tset)?;
    if argv_probe.is_empty() {
        bail!("executable '{target_display}' expanded to empty command");
    }
    if argv_probe.len() == 1
        && resolved.len() == 1
        && let Some((only_id, ArtifactValue::File { digest, executable })) = resolved.iter().next()
        && (!cfg!(unix) || *executable)
    {
        let rel_path = normalize_rel_path(&only_id.canonical_rel_path())?;
        if Path::new(&argv_probe[0]) == probe_root.join(&rel_path) {
            return Ok(PreparedInstall::File {
                rel_path,
                digest: digest.clone(),
                executable: *executable,
            });
        }
    }
    Ok(PreparedInstall::Bundle {
        cmd_spec: cmd_spec.clone(),
        artifacts: resolved,
    })
}

fn default_install_name(label: &CanonicalLabel, subtarget: Option<&str>) -> String {
    subtarget
        .and_then(|sub| sub.rsplit('/').find(|seg| !seg.is_empty()))
        .unwrap_or(&label.name)
        .to_string()
}

fn format_target_display(label: &CanonicalLabel, subtarget: Option<&str>) -> String {
    match subtarget {
        Some(sub) => format!("{}[{sub}]", label.canonical()),
        None => label.canonical(),
    }
}

pub(crate) fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Build { .. } => "build",
        Command::Test { .. } => "test",
        Command::Run { .. } => "run",
        Command::Install { .. } => "install",
        Command::Uninstall { .. } => "uninstall",
        Command::Uquery { .. } => "uquery",
        Command::Cquery { .. } => "cquery",
        Command::Aquery { .. } => "aquery",
        Command::Clean { .. } => "clean",
        Command::Lock => "lock",
        Command::Update { .. } => "update",
        Command::Repo(_) => "repo",
        Command::Workspace(_) => "workspace",
        Command::State(_) => "state",
        Command::Daemon(_) => "daemon",
    }
}

pub(crate) fn should_commit(cmd: &Command) -> bool {
    match cmd {
        Command::Build { .. }
        | Command::Run { .. }
        | Command::Test { .. }
        | Command::Install {
            git: None,
            list: false,
            ..
        } => true,
        Command::Install { .. }
        | Command::Uninstall { .. }
        | Command::Uquery { .. }
        | Command::Cquery { .. }
        | Command::Aquery { .. }
        | Command::Clean { .. }
        | Command::Lock
        | Command::Update { .. }
        | Command::Repo(_)
        | Command::Workspace(_)
        | Command::State(_)
        | Command::Daemon(_) => false,
    }
}

pub(crate) fn failed_output(command: &str, error: String) -> CommandOutput {
    CommandOutput {
        ok: false,
        error: Some(error),
        ..ok_output(command)
    }
}

pub(crate) fn failed_output_from_error(command: &str, err: &Error) -> CommandOutput {
    CommandOutput {
        failure: err.downcast_ref::<ActionFailure>().cloned(),
        ..failed_output(command, format!("{err:#}"))
    }
}

fn checked_out_dir(repo_root: &Path, action: &str) -> Result<PathBuf> {
    let out_dir = repo_root.join("weld-out");
    if fs::symlink_metadata(&out_dir).is_ok_and(|meta| is_symlink_or_reparse(&meta)) {
        bail!(
            "refusing to {action} symlinked output dir {}",
            out_dir.display()
        );
    }
    Ok(out_dir)
}

fn clean_stale_output(swept: SweepStats, start: Instant) -> CommandOutput {
    CommandOutput {
        clean_report: Some(CleanReport {
            entries_removed: swept.entries_removed,
            bytes_removed: swept.bytes_removed,
        }),
        stats: timed_stats(start),
        ..ok_output("clean")
    }
}

fn ok_output(command: &str) -> CommandOutput {
    CommandOutput {
        command: command.to_string(),
        ok: true,
        error: None,
        failure: None,
        targets: Vec::new(),
        aquery_actions: Vec::new(),
        materialized: Vec::new(),
        test_reports: Vec::new(),
        clean_report: None,
        lock_report: None,
        install_report: None,
        run_exit_code: None,
        stats: Stats::default(),
    }
}

fn timed_stats(start: Instant) -> Stats {
    Stats {
        schema_version: SCHEMA_VERSION,
        semantics_version: SEMANTICS_VERSION,
        duration_ms: start.elapsed().as_millis() as u64,
        ..Stats::default()
    }
}
