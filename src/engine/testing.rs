use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use tempfile::TempDir;

use crate::engine::Session;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::exec::local::is_abs_host_path;
use crate::exec::local::render_cmd_args;
use crate::exec::local::render_cmd_string;
use crate::exec::local::run_subprocess;
use crate::exec::map_protocol::BatchReportEntry;
use crate::exec::map_protocol::compute_map_item_digest;
use crate::exec::map_protocol::run_discover;
use crate::exec::map_protocol::run_test_batch;
use crate::exec::map_protocol::verdict_from_batch_entry;
use crate::exec::staging::stage_inputs;
use crate::fs_util::sha256_bytes;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::Key;
use crate::model::MapDiscoverValue;
use crate::model::MapSpec;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::Value;
use crate::starlark::value_conv::collect_cmd_inputs;

/// Options controlling `weld test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    pub case_filter: Option<String>,
    pub substring_filter: Option<String>,
    pub rerun: bool,
}

impl Session {
    /// Expands `test_suite` targets recursively into concrete test targets, rejecting cycles.
    pub fn expand_test_targets(
        &self,
        labels: &[CanonicalLabel],
        stack: &CallStack,
    ) -> Result<Vec<CanonicalLabel>> {
        let config_id = self.target_config_id();
        let mut expanded = Vec::new();
        let mut seen = BTreeSet::new();
        let mut visiting = BTreeSet::new();
        for label in labels {
            self.expand_test_target_inner(
                label,
                &config_id,
                stack,
                &mut visiting,
                &mut seen,
                &mut expanded,
            )?;
        }
        Ok(expanded)
    }

    /// Runs a single concrete test target (`TestInfo` single or mapped).
    pub fn execute_test_target(
        &self,
        label: &CanonicalLabel,
        options: &TestOptions,
        stack: &CallStack,
    ) -> Result<TargetTestReport> {
        let configured = ConfiguredLabel {
            target: label.clone(),
            config: self.target_config_id(),
        };
        let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
        if analysis.incompatible {
            return Ok(TargetTestReport {
                label: label.canonical(),
                passed: true,
                cases: Vec::new(),
            });
        }
        // Build all prerequisites and validations first so broken targets block cached pass verdicts.
        self.enforce_validations(&analysis, stack)?;
        let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info()) else {
            bail!(
                "target '{}' is not a test target (missing TestInfo)",
                label.canonical()
            );
        };
        if let Some(map_spec) = analysis.maps.iter().find(|spec| spec.is_test) {
            return self.execute_mapped_test(&configured, map_spec, options, stack);
        }
        if options.case_filter.is_some() {
            bail!(
                "--case is only supported for mapped test targets ('{}')",
                label.canonical()
            );
        }
        self.execute_single_test(&configured, test_info, options.rerun, stack)
    }

    pub(super) fn compute_map_discover(
        &self,
        owner: &ConfiguredLabel,
        map_name: &str,
        stack: &CallStack,
    ) -> Result<ComputedNode> {
        let (analysis, analysis_rec) = self.demand_target_analysis(owner, stack)?;
        let spec = analysis
            .maps
            .iter()
            .find(|item| item.map_name == map_name)
            .ok_or_else(|| {
                anyhow!(
                    "map '{map_name}' not found on '{}'",
                    owner.target.canonical()
                )
            })?
            .clone();
        let mut edges = vec![make_edge(0, &analysis_rec)];
        let (inputs, host_paths) =
            self.collect_map_inputs(&spec, &spec.discover_cmd, stack, &mut edges)?;
        for path in host_paths {
            let rec = self.demand_node(&Key::HostFile { path }, stack)?;
            edges.push(make_edge(edges.len(), &rec));
        }
        let exec_root = TempDir::new_in(&self.exec_tmp_root)?;
        stage_inputs(exec_root.path(), &inputs, &self.cache)?;
        let argv = render_cmd_args(&spec.discover_cmd, exec_root.path())?;
        let env_map = render_env_map(&spec.env, exec_root.path())?;
        let known_inputs: BTreeSet<String> =
            inputs.keys().map(ArtifactId::canonical_rel_path).collect();
        let (cases, manifest_digest) =
            run_discover(exec_root.path(), &argv, &env_map, &known_inputs)?;
        self.counters
            .actions_executed
            .fetch_add(1, Ordering::Relaxed);
        Ok(ComputedNode {
            value: Value::MapDiscover(MapDiscoverValue {
                cases,
                manifest_digest,
            }),
            edges,
        })
    }

    fn execute_single_test(
        &self,
        configured: &ConfiguredLabel,
        test_info: &BTreeMap<String, ProviderValue>,
        rerun: bool,
        stack: &CallStack,
    ) -> Result<TargetTestReport> {
        let (test_info_opt, _) = {
            let item_key = Key::MapItem {
                owner: configured.clone(),
                map_name: "default".to_string(),
                item_id: "main".to_string(),
            };
            let encoded = item_key.encode();
            if !rerun
                && let Some(prev) = self.store.get_node(&encoded)?
                && prev.state == NodeState::Valid
                && let Some(Value::MapItem(verdict)) = prev.value
                && verdict.outcome == TestOutcome::Pass
            {
                self.counters
                    .map_items_reused
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(target_test_report(
                    &configured.target.canonical(),
                    vec![case_report_from_verdict(verdict, true)],
                ));
            }
            (Some(encoded), ())
        };
        let _ = test_info_opt;
        let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") else {
            bail!(
                "test target '{}' has no TestInfo.command",
                configured.target.canonical()
            );
        };
        let env_specs = extract_env_specs(test_info);
        let mut edges = Vec::new();
        let mut needed_artifacts = Vec::new();
        let mut host_paths = Vec::new();
        collect_cmd_inputs(cmd_spec, &mut needed_artifacts);
        collect_cmd_host_paths(cmd_spec, &mut host_paths);
        for spec in env_specs.values() {
            collect_cmd_inputs(spec, &mut needed_artifacts);
            collect_cmd_host_paths(spec, &mut host_paths);
        }
        let (_, analysis_rec) = self.demand_target_analysis(configured, stack)?;
        edges.push(make_edge(0, &analysis_rec));
        let mut inputs = BTreeMap::new();
        for id in needed_artifacts {
            let val = self.resolve_artifact_value(&id, stack, &mut edges)?;
            inputs.insert(id, val);
        }
        let mut host_obs = BTreeMap::new();
        for path in host_paths {
            let rec = self.demand_node(&Key::HostFile { path: path.clone() }, stack)?;
            if let Some(Value::HostFile(obs)) = rec.value.as_ref() {
                host_obs.insert(path, obs.clone());
            }
            edges.push(make_edge(edges.len(), &rec));
        }
        let input_digest = compute_single_test_digest(
            cmd_spec,
            &env_specs,
            &inputs,
            &host_obs,
            &self.config.exec_platform,
        )?;
        let item_key = Key::MapItem {
            owner: configured.clone(),
            map_name: "default".to_string(),
            item_id: "main".to_string(),
        };
        let encoded = item_key.encode();
        if !rerun
            && let Some(prev) = self.store.get_node(&encoded)?
            && let Some(verdict) = reusable_pass_verdict(Some(&prev), &input_digest)
        {
            self.counters
                .map_items_reused
                .fetch_add(1, Ordering::Relaxed);
            return Ok(target_test_report(
                &configured.target.canonical(),
                vec![case_report_from_verdict(verdict.clone(), true)],
            ));
        }
        let exec_root = TempDir::new_in(&self.exec_tmp_root)?;
        stage_inputs(exec_root.path(), &inputs, &self.cache)?;
        let argv = render_cmd_args(cmd_spec, exec_root.path())?;
        let env_map = render_env_map(&env_specs, exec_root.path())?;
        let output = run_subprocess(exec_root.path(), &argv, &env_map, exec_root.path())?;
        self.counters
            .map_items_executed
            .fetch_add(1, Ordering::Relaxed);
        let outcome = if output.exit_code == 0 {
            TestOutcome::Pass
        } else {
            self.counters
                .map_items_failed
                .fetch_add(1, Ordering::Relaxed);
            TestOutcome::Fail
        };
        let verdict = TestVerdict {
            id: "main".to_string(),
            outcome,
            input_digest,
            diagnostics: if outcome == TestOutcome::Fail {
                format!("exit code {}", output.exit_code)
            } else {
                String::new()
            },
            stdout: output.stdout,
            stderr: output.stderr,
            duration_ms: output.duration_ms,
            origin_run_id: self.store.run_id(),
        };
        let state = if outcome == TestOutcome::Pass {
            NodeState::Valid
        } else {
            NodeState::Failed
        };
        self.store.put_node(
            NodeRecord {
                key: encoded,
                kind: "map_item".to_string(),
                state,
                value_rev: self.store.alloc_rev(),
                value: Some(Value::MapItem(verdict.clone())),
                error: (outcome == TestOutcome::Fail).then(|| verdict.diagnostics.clone()),
                updated_run_id: self.store.run_id(),
            },
            Some(edges),
        )?;
        Ok(target_test_report(
            &configured.target.canonical(),
            vec![case_report_from_verdict(verdict, false)],
        ))
    }

    fn execute_mapped_test(
        &self,
        configured: &ConfiguredLabel,
        spec: &MapSpec,
        options: &TestOptions,
        stack: &CallStack,
    ) -> Result<TargetTestReport> {
        let disc_rec = self.demand_node(
            &Key::MapDiscover {
                owner: configured.clone(),
                map_name: spec.map_name.clone(),
            },
            stack,
        )?;
        let Some(Value::MapDiscover(discover)) = disc_rec.value.as_ref() else {
            bail!(
                "missing discovery output for '{}'",
                configured.target.canonical()
            );
        };
        let selected = select_cases(&configured.target, &discover.cases, options)?;
        if !options.rerun
            && let Some(clean_cases) =
                self.try_reuse_clean_cases(configured, &spec.map_name, &selected)?
        {
            self.counters
                .map_items_reused
                .fetch_add(clean_cases.len() as u64, Ordering::Relaxed);
            return Ok(target_test_report(
                &configured.target.canonical(),
                clean_cases,
            ));
        }
        let mut common_edges = vec![make_edge(0, &disc_rec)];
        let (inputs, host_paths) =
            self.collect_map_inputs(spec, &spec.run_cmd, stack, &mut common_edges)?;
        for path in host_paths {
            let rec = self.demand_node(&Key::HostFile { path }, stack)?;
            common_edges.push(make_edge(common_edges.len(), &rec));
        }
        let mut reports = BTreeMap::new();
        let mut misses = Vec::new();
        for case in selected {
            let input_digest =
                compute_map_item_digest(spec, &case, &inputs, &self.config.exec_platform)?;
            let item_key = Key::MapItem {
                owner: configured.clone(),
                map_name: spec.map_name.clone(),
                item_id: case.id.clone(),
            };
            let encoded = item_key.encode();
            let prev = self.store.get_node(&encoded)?;
            if !options.rerun
                && let Some(prev_rec) = prev.as_ref()
                && let Some(verdict) = reusable_pass_verdict(Some(prev_rec), &input_digest)
            {
                self.counters
                    .map_items_reused
                    .fetch_add(1, Ordering::Relaxed);
                let prev_edges = self.store.get_forward_edges(&encoded)?;
                if prev_rec.state != NodeState::Valid || prev_edges != common_edges {
                    let promoted = NodeRecord {
                        state: NodeState::Valid,
                        error: None,
                        updated_run_id: self.store.run_id(),
                        ..prev_rec.clone()
                    };
                    self.store.put_node(promoted, Some(common_edges.clone()))?;
                }
                reports.insert(case.id, case_report_from_verdict(verdict.clone(), true));
                continue;
            }
            misses.push(MappedCaseMiss {
                case,
                input_digest,
                prev,
            });
        }
        let chunk_size = if !spec.batch {
            1
        } else if spec.max_batch_size == 0 {
            misses.len().max(1)
        } else {
            spec.max_batch_size
        };
        for chunk in misses.chunks(chunk_size) {
            let exec_root = TempDir::new_in(&self.exec_tmp_root)?;
            stage_inputs(exec_root.path(), &inputs, &self.cache)?;
            let argv = render_cmd_args(&spec.run_cmd, exec_root.path())?;
            let env_map = render_env_map(&spec.env, exec_root.path())?;
            let batch_specs: Vec<TestCaseSpec> = chunk.iter().map(|m| m.case.clone()).collect();
            let results = run_test_batch(exec_root.path(), &argv, &env_map, &batch_specs)?;
            self.counters
                .map_batches_executed
                .fetch_add(1, Ordering::Relaxed);
            self.record_batch_results(
                configured,
                &spec.map_name,
                &common_edges,
                chunk,
                results,
                &mut reports,
            )?;
        }
        Ok(target_test_report(
            &configured.target.canonical(),
            reports.into_values().collect(),
        ))
    }

    fn expand_test_target_inner(
        &self,
        label: &CanonicalLabel,
        config: &crate::config::ConfigId,
        stack: &CallStack,
        visiting: &mut BTreeSet<String>,
        seen: &mut BTreeSet<String>,
        expanded: &mut Vec<CanonicalLabel>,
    ) -> Result<()> {
        let canonical = label.canonical();
        if !visiting.insert(canonical.clone()) {
            bail!("test_suite cycle detected involving '{canonical}'");
        }
        let (analysis, _) = self.demand_target_analysis(
            &ConfiguredLabel {
                target: label.clone(),
                config: config.clone(),
            },
            stack,
        )?;
        if let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info())
            && let Some(ProviderValue::List(children)) = test_info.get("suite_tests")
            && !children.is_empty()
        {
            for child in children {
                if let ProviderValue::Label(child_label) = child {
                    self.expand_test_target_inner(
                        child_label,
                        config,
                        stack,
                        visiting,
                        seen,
                        expanded,
                    )?;
                }
            }
            visiting.remove(&canonical);
            return Ok(());
        }
        visiting.remove(&canonical);
        if seen.insert(canonical) {
            expanded.push(label.clone());
        }
        Ok(())
    }

    fn try_reuse_clean_cases(
        &self,
        configured: &ConfiguredLabel,
        map_name: &str,
        selected: &[TestCaseSpec],
    ) -> Result<Option<Vec<TestCaseReport>>> {
        let mut reports = Vec::with_capacity(selected.len());
        for case in selected {
            let encoded = Key::MapItem {
                owner: configured.clone(),
                map_name: map_name.to_string(),
                item_id: case.id.clone(),
            }
            .encode();
            let Some(rec) = self.store.get_node(&encoded)? else {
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
            reports.push(case_report_from_verdict(verdict, true));
        }
        Ok(Some(reports))
    }

    fn record_batch_results(
        &self,
        configured: &ConfiguredLabel,
        map_name: &str,
        common_edges: &[Edge],
        chunk: &[MappedCaseMiss],
        mut batch_results: BTreeMap<String, BatchReportEntry>,
        reports: &mut BTreeMap<String, TestCaseReport>,
    ) -> Result<()> {
        for miss in chunk {
            let entry = batch_results
                .remove(&miss.case.id)
                .ok_or_else(|| anyhow!("missing batch result for '{}'", miss.case.id))?;
            let verdict =
                verdict_from_batch_entry(entry, miss.input_digest.clone(), self.store.run_id());
            self.counters
                .map_items_executed
                .fetch_add(1, Ordering::Relaxed);
            let (state, error) = if verdict.outcome == TestOutcome::Fail {
                self.counters
                    .map_items_failed
                    .fetch_add(1, Ordering::Relaxed);
                (NodeState::Failed, Some(verdict.diagnostics.clone()))
            } else {
                (NodeState::Valid, None)
            };
            let new_val = Value::MapItem(verdict.clone());
            let rev = match miss
                .prev
                .as_ref()
                .and_then(|rec| rec.value.as_ref().map(|v| (rec.value_rev, v)))
            {
                Some((prev_rev, prev_val)) if prev_val.semantic_eq(&new_val) => prev_rev,
                _ => self.store.alloc_rev(),
            };
            self.store.put_node(
                NodeRecord {
                    key: Key::MapItem {
                        owner: configured.clone(),
                        map_name: map_name.to_string(),
                        item_id: miss.case.id.clone(),
                    }
                    .encode(),
                    kind: "map_item".to_string(),
                    state,
                    value_rev: rev,
                    value: Some(new_val),
                    error,
                    updated_run_id: self.store.run_id(),
                },
                Some(common_edges.to_vec()),
            )?;
            reports.insert(verdict.id.clone(), case_report_from_verdict(verdict, false));
        }
        Ok(())
    }

    fn collect_map_inputs(
        &self,
        spec: &MapSpec,
        cmd: &CmdArgsSpec,
        stack: &CallStack,
        edges: &mut Vec<Edge>,
    ) -> Result<(BTreeMap<ArtifactId, ArtifactValue>, Vec<String>)> {
        let mut needed = spec.inputs.clone();
        collect_cmd_inputs(cmd, &mut needed);
        let mut host_paths = Vec::new();
        collect_cmd_host_paths(cmd, &mut host_paths);
        for env_spec in spec.env.values() {
            collect_cmd_inputs(env_spec, &mut needed);
            collect_cmd_host_paths(env_spec, &mut host_paths);
        }
        let mut resolved = BTreeMap::new();
        for id in needed {
            if resolved.contains_key(&id) {
                continue;
            }
            let val = self.resolve_artifact_value(&id, stack, edges)?;
            resolved.insert(id, val);
        }
        Ok((resolved, host_paths))
    }
}

struct MappedCaseMiss {
    case: TestCaseSpec,
    input_digest: String,
    prev: Option<NodeRecord>,
}

fn select_cases(
    label: &CanonicalLabel,
    cases: &BTreeMap<String, TestCaseSpec>,
    options: &TestOptions,
) -> Result<Vec<TestCaseSpec>> {
    if let Some(wanted) = &options.case_filter {
        let spec = cases.get(wanted).ok_or_else(|| {
            anyhow!(
                "unknown test case '{wanted}' in target '{}'",
                label.canonical()
            )
        })?;
        return Ok(vec![spec.clone()]);
    }
    Ok(cases
        .values()
        .filter(|case| match &options.substring_filter {
            Some(substr) => case.id.contains(substr),
            None => true,
        })
        .cloned()
        .collect())
}

fn render_env_map(
    specs: &BTreeMap<String, CmdArgsSpec>,
    exec_root: &std::path::Path,
) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (key, spec) in specs {
        map.insert(key.clone(), render_cmd_string(spec, exec_root)?);
    }
    Ok(map)
}

fn extract_env_specs(fields: &BTreeMap<String, ProviderValue>) -> BTreeMap<String, CmdArgsSpec> {
    let mut map = BTreeMap::new();
    if let Some(ProviderValue::Dict(entries)) = fields.get("env") {
        for (key, val) in entries {
            match val {
                ProviderValue::CmdArgs(spec) => {
                    map.insert(key.clone(), spec.clone());
                }
                ProviderValue::Str(text) => {
                    map.insert(
                        key.clone(),
                        CmdArgsSpec {
                            parts: vec![CmdArgPart::Literal(text.clone())],
                            ..CmdArgsSpec::default()
                        },
                    );
                }
                _ => {}
            }
        }
    }
    map
}

fn collect_cmd_host_paths(spec: &CmdArgsSpec, out: &mut Vec<String>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) if is_abs_host_path(text) => {
                if !out.iter().any(|existing| existing == text) {
                    out.push(text.clone());
                }
            }
            CmdArgPart::Nested(inner) => collect_cmd_host_paths(inner, out),
            _ => {}
        }
    }
}

fn compute_single_test_digest(
    cmd: &CmdArgsSpec,
    env: &BTreeMap<String, CmdArgsSpec>,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    host_obs: &BTreeMap<String, crate::model::FileObservation>,
    platform: &crate::config::PlatformSpec,
) -> Result<String> {
    let input_summaries: BTreeMap<String, &ArtifactValue> = inputs
        .iter()
        .map(|(id, val)| (id.canonical_rel_path(), val))
        .collect();
    let payload = serde_json::json!({
        "cmd": cmd,
        "env": env,
        "inputs": input_summaries,
        "host": host_obs,
        "platform": platform,
    });
    Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
}

fn reusable_pass_verdict<'a>(
    prev: Option<&'a NodeRecord>,
    input_digest: &str,
) -> Option<&'a TestVerdict> {
    let Value::MapItem(verdict) = prev?.value.as_ref()? else {
        return None;
    };
    (verdict.outcome == TestOutcome::Pass && verdict.input_digest == input_digest)
        .then_some(verdict)
}

fn case_report_from_verdict(verdict: TestVerdict, cached: bool) -> TestCaseReport {
    TestCaseReport {
        id: verdict.id,
        outcome: verdict.outcome,
        cached,
        diagnostics: verdict.diagnostics,
        stdout: verdict.stdout,
        stderr: verdict.stderr,
        duration_ms: verdict.duration_ms,
        origin_run_id: verdict.origin_run_id,
    }
}

fn target_test_report(label: &str, cases: Vec<TestCaseReport>) -> TargetTestReport {
    let passed = cases.iter().all(|case| case.outcome == TestOutcome::Pass);
    TargetTestReport {
        label: label.to_string(),
        passed,
        cases,
    }
}
