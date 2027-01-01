use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::bail;
use serde_json::Value as JsonValue;
use serde_json::json;

use crate::config::ConfigId;
use crate::config::PlatformSpec;
use crate::engine::CommandSession;
use crate::engine::exec_action::collect_cmd_env_inputs;
use crate::engine::mapped_test::encode_map_item_key;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::make_edge;
use crate::exec::canonical_cmd_args;
use crate::exec::local::SubprocessOutput;
use crate::exec::local::render_cmd_args_with_tsets;
use crate::exec::local::render_cmd_string_with_tsets;
use crate::exec::local::run_subprocess;
use crate::exec::staging::ExecSandbox;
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
use crate::model::FileObservation;
use crate::model::KeyKind;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::ProviderValue;
use crate::model::TSetNode;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::Value;

/// Options controlling `weld test` execution.
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    pub case_filter: Option<String>,
    pub substring_filter: Option<String>,
    pub rerun: bool,
}

impl CommandSession<'_> {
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
        let (analysis, analysis_rec) = self.demand_target_analysis(&configured, stack)?;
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
            self.execute_single_test(&configured, &analysis_rec, test_info, options.rerun, stack)?,
            false,
        ))
    }

    pub(super) fn promote_reused_verdict(
        &self,
        encoded: &[u8],
        prev: &NodeRecord,
        edges: &[Edge],
    ) -> Result<()> {
        let prev_edges = self.store.get_forward_edges(encoded)?;
        if prev_edges.as_ref() != edges {
            let promoted = NodeRecord {
                state: NodeState::Valid,
                error: None,
                updated_run_id: self.store.run_id(),
                ..prev.clone()
            };
            self.store.put_node(promoted, Some(edges.into()))?;
        } else if prev.state != NodeState::Valid {
            self.store
                .promote_node_valid(encoded, self.store.run_id())?;
        }
        Ok(())
    }

    fn execute_single_test(
        &self,
        configured: &ConfiguredLabel,
        analysis_rec: &NodeRecord,
        test_info: &BTreeMap<String, ProviderValue>,
        rerun: bool,
        stack: &CallStack,
    ) -> Result<TargetTestReport> {
        let encoded = encode_map_item_key(configured, "default", "main");
        if !rerun
            && let Some(prev) = self.store.get_node(&encoded)?
            && prev.state == NodeState::Valid
            && let Some(Value::MapItem(verdict)) = prev.value.as_deref()
            && verdict.outcome == TestOutcome::Pass
        {
            self.counters
                .map_items_reused
                .fetch_add(1, Ordering::Relaxed);
            return Ok(target_test_report(
                &configured.target.canonical(),
                vec![case_report_from_verdict(verdict.clone(), true)],
            ));
        }
        let Some(ProviderValue::CmdArgs(cmd_spec)) = test_info.get("command") else {
            bail!(
                "test target '{}' has no TestInfo.command",
                configured.target.canonical()
            );
        };
        let env_specs = extract_env_specs(test_info);
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let (inputs, host_obs, edges) = self.resolve_single_test_inputs(
            analysis_rec,
            cmd_spec,
            &env_specs,
            &resolve_tset,
            stack,
        )?;
        let input_digest = compute_single_test_digest(
            cmd_spec,
            &env_specs,
            &inputs,
            &host_obs,
            &self.config.exec_platform,
            &resolve_tset,
        )?;
        if !rerun
            && let Some(prev) = self.store.get_node(&encoded)?
            && let Some(verdict) = reusable_pass_verdict(Some(&prev), &input_digest)
        {
            self.counters
                .map_items_reused
                .fetch_add(1, Ordering::Relaxed);
            self.promote_reused_verdict(&encoded, &prev, &edges)?;
            return Ok(target_test_report(
                &configured.target.canonical(),
                vec![case_report_from_verdict(verdict.clone(), true)],
            ));
        }
        let output =
            self.run_single_test_sandboxed(cmd_spec, &env_specs, &inputs, &resolve_tset, stack)?;
        let verdict = self.record_single_test_verdict(encoded, input_digest, output, edges)?;
        Ok(target_test_report(
            &configured.target.canonical(),
            vec![case_report_from_verdict(verdict, false)],
        ))
    }

    fn resolve_single_test_inputs(
        &self,
        analysis_rec: &NodeRecord,
        cmd_spec: &CmdArgsSpec,
        env_specs: &BTreeMap<String, CmdArgsSpec>,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
        stack: &CallStack,
    ) -> Result<(
        BTreeMap<ArtifactId, ArtifactValue>,
        BTreeMap<String, FileObservation>,
        Vec<Edge>,
    )> {
        let mut needed_artifacts = Vec::new();
        let mut host_paths = Vec::new();
        collect_cmd_env_inputs(
            cmd_spec,
            env_specs,
            resolve_tset,
            &mut needed_artifacts,
            &mut host_paths,
        );
        let mut edges = vec![make_edge(0, analysis_rec)];
        let inputs = self.resolve_inputs_deferred(needed_artifacts, stack, &mut edges)?;
        let host_obs = self.collect_host_observations(host_paths, stack, &mut edges)?;
        Ok((inputs, host_obs, edges))
    }

    fn run_single_test_sandboxed(
        &self,
        cmd_spec: &CmdArgsSpec,
        env_specs: &BTreeMap<String, CmdArgsSpec>,
        inputs: &BTreeMap<ArtifactId, ArtifactValue>,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
        stack: &CallStack,
    ) -> Result<SubprocessOutput> {
        self.ensure_inputs_local_or_recover(inputs, stack)?;
        let sandbox = ExecSandbox::new_in(&self.runtime.exec_tmp_root)?;
        stage_inputs(sandbox.root(), inputs, &self.cache)?;
        let argv = render_cmd_args_with_tsets(cmd_spec, sandbox.root(), resolve_tset)?;
        let env_map = render_env_map(env_specs, sandbox.root(), resolve_tset)?;
        let output = run_subprocess(
            sandbox.root(),
            sandbox.tmp_dir(),
            &argv,
            &env_map,
            sandbox.root(),
        )?;
        self.counters
            .map_items_executed
            .fetch_add(1, Ordering::Relaxed);
        Ok(output)
    }

    fn record_single_test_verdict(
        &self,
        encoded: Vec<u8>,
        input_digest: String,
        output: SubprocessOutput,
        edges: Vec<Edge>,
    ) -> Result<TestVerdict> {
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
                kind: KeyKind::MapItem,
                state,
                value_rev: self.store.alloc_rev(),
                value: Some(Arc::new(Value::MapItem(verdict.clone()))),
                error: (outcome == TestOutcome::Fail).then(|| verdict.diagnostics.clone()),
                updated_run_id: self.store.run_id(),
            },
            Some(edges.into()),
        )?;
        Ok(verdict)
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
        if seen.contains(&canonical) {
            visiting.remove(&canonical);
            return Ok(());
        }
        let (analysis, _) = self.demand_target_analysis(
            &ConfiguredLabel {
                target: label.clone(),
                config: config.clone(),
            },
            stack,
        )?;
        let is_suite = analysis
            .providers
            .get(&CanonicalProviderId::test_info())
            .is_some_and(|info| matches!(info.get("type"), Some(ProviderValue::Str(kind)) if kind == "suite"));
        if is_suite
            && let Some(ProviderValue::List(member_tests)) = analysis
                .providers
                .get(&CanonicalProviderId::test_info())
                .and_then(|info| info.get("suite_tests"))
        {
            for member in member_tests {
                let ProviderValue::Label {
                    label: member_label,
                    ..
                } = member
                else {
                    continue;
                };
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
        visiting.remove(&canonical);
        if seen.insert(canonical) && !is_suite {
            expanded.push(label.clone());
        }
        Ok(())
    }
}

pub(super) fn render_env_map(
    specs: &BTreeMap<String, CmdArgsSpec>,
    exec_root: &Path,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (key, spec) in specs {
        map.insert(
            key.clone(),
            render_cmd_string_with_tsets(spec, exec_root, resolve_tset)?,
        );
    }
    Ok(map)
}

pub(super) fn reusable_pass_verdict<'a>(
    prev: Option<&'a NodeRecord>,
    input_digest: &str,
) -> Option<&'a TestVerdict> {
    let Value::MapItem(verdict) = prev?.value.as_deref()? else {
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

pub(super) fn extract_env_specs(
    fields: &BTreeMap<String, ProviderValue>,
) -> BTreeMap<String, CmdArgsSpec> {
    let mut map = BTreeMap::new();
    let Some(ProviderValue::Dict(entries)) = fields.get("env") else {
        return map;
    };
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
    map
}

fn compute_single_test_digest(
    cmd: &CmdArgsSpec,
    env: &BTreeMap<String, CmdArgsSpec>,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    host_obs: &BTreeMap<String, FileObservation>,
    platform: &PlatformSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<String> {
    let input_summaries: BTreeMap<String, JsonValue> = inputs
        .iter()
        .map(|(id, val)| (id.canonical_rel_path(), val.digest_summary()))
        .collect();
    let env_canon: BTreeMap<&str, JsonValue> = env
        .iter()
        .map(|(k, v)| (k.as_str(), canonical_cmd_args(v, resolve_tset)))
        .collect();
    let payload = json!({
        "cmd": canonical_cmd_args(cmd, resolve_tset),
        "env": env_canon,
        "inputs": input_summaries,
        "host": host_obs,
        "platform": platform,
    });
    Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
}
