use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::bail;
use serde_json::json;
use tempfile::TempDir;

use crate::config::ConfigId;
use crate::config::PlatformSpec;
use crate::engine::Session;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::make_edge;
use crate::exec::local::render_cmd_args;
use crate::exec::local::render_cmd_string;
use crate::exec::local::run_subprocess;
use crate::exec::staging::stage_inputs;
use crate::fs_util::sha256_bytes;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::Value;
use crate::starlark::conv_cmd_json::collect_cmd_host_paths;
use crate::starlark::conv_cmd_json::collect_cmd_inputs;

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

    /// Runs a single concrete test target (`TestInfo` single or mapped), returning `(report, incompatible)`.
    pub fn execute_test_target(
        &self,
        label: &CanonicalLabel,
        options: &TestOptions,
        stack: &CallStack,
    ) -> Result<(TargetTestReport, bool)> {
        let configured = ConfiguredLabel {
            target: label.clone(),
            config: self.target_config_id(),
        };
        let (analysis, _) = self.demand_target_analysis(&configured, stack)?;
        if analysis.incompatible {
            return Ok((
                TargetTestReport {
                    label: label.canonical(),
                    passed: true,
                    cases: Vec::new(),
                },
                true,
            ));
        }
        self.enforce_validations_transitive(&configured, stack)?;
        let Some(test_info) = analysis.providers.get(&CanonicalProviderId::test_info()) else {
            bail!(
                "target '{}' is not a test target (missing TestInfo)",
                label.canonical()
            );
        };
        if let Some(map_spec) = analysis.maps.iter().find(|spec| spec.is_test) {
            return Ok((
                self.execute_mapped_test(&configured, map_spec, options, stack)?,
                false,
            ));
        }
        if options.case_filter.is_some() {
            bail!(
                "--case is only supported for mapped test targets ('{}')",
                label.canonical()
            );
        }
        Ok((
            self.execute_single_test(&configured, test_info, options.rerun, stack)?,
            false,
        ))
    }

    fn execute_single_test(
        &self,
        configured: &ConfiguredLabel,
        test_info: &BTreeMap<String, ProviderValue>,
        rerun: bool,
        stack: &CallStack,
    ) -> Result<TargetTestReport> {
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
        let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") else {
            bail!(
                "test target '{}' has no TestInfo.command",
                configured.target.canonical()
            );
        };
        let run_from_root = matches!(
            test_info.get("run_from_project_root"),
            Some(ProviderValue::Bool(true))
        );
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
        let mut visited_written = BTreeSet::new();
        for id in needed_artifacts {
            if !inputs.contains_key(&id) {
                let val = self.resolve_artifact_value(&id, stack, &mut edges)?;
                inputs.insert(id.clone(), val);
            }
            self.collect_transitive_written_inputs(
                &id,
                stack,
                &mut visited_written,
                &mut edges,
                &mut inputs,
            )?;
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
            run_from_root,
        )?;
        if !rerun
            && let Some(prev) = self.store.get_node(&encoded)?
            && let Some(verdict) = reusable_pass_verdict(Some(&prev), &input_digest)
        {
            self.counters
                .map_items_reused
                .fetch_add(1, Ordering::Relaxed);
            let prev_edges = self.store.get_forward_edges(&encoded)?;
            if prev.state != NodeState::Valid || prev_edges != edges {
                let promoted = NodeRecord {
                    state: NodeState::Valid,
                    error: None,
                    updated_run_id: self.store.run_id(),
                    ..prev.clone()
                };
                self.store.put_node(promoted, Some(edges))?;
            }
            return Ok(target_test_report(
                &configured.target.canonical(),
                vec![case_report_from_verdict(verdict.clone(), true)],
            ));
        }
        let exec_root = TempDir::new_in(&self.exec_tmp_root)?;
        stage_inputs(exec_root.path(), &inputs, &self.cache)?;
        let effective_cmd = if run_from_root {
            cmd_spec.with_absolute()
        } else {
            cmd_spec.clone()
        };
        let effective_env = if run_from_root {
            env_specs
                .iter()
                .map(|(key, spec)| (key.clone(), spec.with_absolute()))
                .collect()
        } else {
            env_specs
        };
        let cwd = if run_from_root {
            self.root_repo_dir.as_path()
        } else {
            exec_root.path()
        };
        let argv = render_cmd_args(&effective_cmd, exec_root.path())?;
        let env_map = render_env_map(&effective_env, exec_root.path())?;
        let output = run_subprocess(exec_root.path(), &argv, &env_map, cwd)?;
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

    fn expand_test_target_inner(
        &self,
        label: &CanonicalLabel,
        config: &ConfigId,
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
            && test_info.get("type") == Some(&ProviderValue::Str("suite".to_string()))
        {
            if let Some(ProviderValue::List(member_tests)) = test_info.get("suite_tests") {
                for member in member_tests {
                    if let ProviderValue::Label {
                        label: member_label,
                        ..
                    } = member
                    {
                        self.expand_test_target_inner(
                            member_label,
                            config,
                            stack,
                            visiting,
                            seen,
                            expanded,
                        )?;
                    }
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
}

pub(super) fn render_env_map(
    specs: &BTreeMap<String, CmdArgsSpec>,
    exec_root: &Path,
) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (key, spec) in specs {
        map.insert(key.clone(), render_cmd_string(spec, exec_root)?);
    }
    Ok(map)
}

pub(super) fn reusable_pass_verdict<'a>(
    prev: Option<&'a NodeRecord>,
    input_digest: &str,
) -> Option<&'a TestVerdict> {
    let Value::MapItem(verdict) = prev?.value.as_ref()? else {
        return None;
    };
    (verdict.outcome == TestOutcome::Pass && verdict.input_digest == input_digest)
        .then_some(verdict)
}

pub(super) fn case_report_from_verdict(verdict: TestVerdict, cached: bool) -> TestCaseReport {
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

pub(super) fn target_test_report(label: &str, cases: Vec<TestCaseReport>) -> TargetTestReport {
    let passed = cases.iter().all(|case| case.outcome == TestOutcome::Pass);
    TargetTestReport {
        label: label.to_string(),
        passed,
        cases,
    }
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

fn compute_single_test_digest(
    cmd: &CmdArgsSpec,
    env: &BTreeMap<String, CmdArgsSpec>,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    host_obs: &BTreeMap<String, FileObservation>,
    platform: &PlatformSpec,
    run_from_root: bool,
) -> Result<String> {
    let input_summaries: BTreeMap<String, &ArtifactValue> = inputs
        .iter()
        .map(|(id, val)| (id.canonical_rel_path(), val))
        .collect();
    let payload = json!({
        "cmd": cmd,
        "env": env,
        "inputs": input_summaries,
        "host": host_obs,
        "platform": platform,
        "run_from_root": run_from_root,
    });
    Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
}
