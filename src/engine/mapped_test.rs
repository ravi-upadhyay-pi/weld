use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::engine::CommandSession;
use crate::engine::exec_action::collect_cmd_env_inputs;
use crate::engine::exec_action::fold_host_digest;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::make_edge;
use crate::engine::testing::TestOptions;
use crate::engine::testing::case_report_from_verdict;
use crate::engine::testing::render_env_map;
use crate::engine::testing::reusable_pass_verdict;
use crate::engine::testing::target_test_report;
use crate::exec::local::render_cmd_args_with_tsets;
use crate::exec::map_protocol::BatchReportEntry;
use crate::exec::map_protocol::PreparedMapDigest;
use crate::exec::map_protocol::run_discover;
use crate::exec::map_protocol::run_test_batch;
use crate::exec::map_protocol::verdict_from_batch_entry;
use crate::exec::staging::ExecSandbox;
use crate::exec::staging::stage_inputs;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CanonicalLabel;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::Edge;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::KeyKind;
use crate::model::MapDiscoverValue;
use crate::model::MapSpec;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::Value;

impl CommandSession<'_> {
    /// Computes `Key::MapDiscover` by executing the discovery command over staged inputs.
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
        let (inputs, _) = self.collect_map_inputs(&spec, &spec.discover_cmd, stack, &mut edges)?;
        self.ensure_inputs_local_or_recover(&inputs, stack)?;
        let sandbox = ExecSandbox::new_in(&self.runtime.exec_tmp_root)?;
        stage_inputs(sandbox.root(), &inputs, &self.cache)?;
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let argv = render_cmd_args_with_tsets(&spec.discover_cmd, sandbox.root(), &resolve_tset)?;
        let env_map = render_env_map(&spec.env, sandbox.root(), &resolve_tset)?;
        let known_inputs: BTreeSet<String> =
            inputs.keys().map(ArtifactId::canonical_rel_path).collect();
        let (cases, manifest_digest) = run_discover(
            sandbox.root(),
            sandbox.tmp_dir(),
            &argv,
            &env_map,
            &known_inputs,
        )?;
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

    /// Executes a mapped test target with per-case reuse, host-file digest folding, and batching.
    pub(super) fn execute_mapped_test(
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
        let Some(Value::MapDiscover(discover)) = disc_rec.value.as_deref() else {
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
        let (inputs, host_obs) =
            self.collect_map_inputs(spec, &spec.run_cmd, stack, &mut common_edges)?;
        let (mut reports, misses) = self.partition_mapped_cases(
            configured,
            spec,
            selected,
            &inputs,
            &host_obs,
            options.rerun,
            &common_edges,
        )?;
        if misses.is_empty() {
            return Ok(target_test_report(
                &configured.target.canonical(),
                reports.into_values().collect(),
            ));
        }
        self.execute_mapped_batches(
            configured,
            spec,
            &inputs,
            &common_edges,
            misses,
            &mut reports,
            stack,
        )?;
        Ok(target_test_report(
            &configured.target.canonical(),
            reports.into_values().collect(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn partition_mapped_cases(
        &self,
        configured: &ConfiguredLabel,
        spec: &MapSpec,
        selected: Vec<TestCaseSpec>,
        inputs: &BTreeMap<ArtifactId, ArtifactValue>,
        host_obs: &BTreeMap<String, FileObservation>,
        rerun: bool,
        common_edges: &[Edge],
    ) -> Result<(BTreeMap<String, TestCaseReport>, Vec<MappedCaseMiss>)> {
        let mut reports = BTreeMap::new();
        let mut misses = Vec::new();
        if selected.is_empty() {
            return Ok((reports, misses));
        }
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let prepared_digest =
            PreparedMapDigest::new(spec, inputs, &self.config.exec_platform, &resolve_tset)?;
        for case in selected {
            let base_digest = prepared_digest.compute_case_digest(&case)?;
            let input_digest = fold_host_digest(base_digest, host_obs)?;
            let encoded = encode_map_item_key(configured, &spec.map_name, &case.id);
            let prev = self.store.get_node(&encoded)?;
            if !rerun
                && let Some(prev_rec) = prev.as_ref()
                && let Some(verdict) = reusable_pass_verdict(Some(prev_rec), &input_digest)
            {
                self.counters
                    .map_items_reused
                    .fetch_add(1, Ordering::Relaxed);
                self.promote_reused_verdict(&encoded, prev_rec, common_edges)?;
                reports.insert(case.id, case_report_from_verdict(verdict.clone(), true));
                continue;
            }
            misses.push(MappedCaseMiss {
                case,
                input_digest,
                prev,
            });
        }
        Ok((reports, misses))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_mapped_batches(
        &self,
        configured: &ConfiguredLabel,
        spec: &MapSpec,
        inputs: &BTreeMap<ArtifactId, ArtifactValue>,
        common_edges: &[Edge],
        misses: Vec<MappedCaseMiss>,
        reports: &mut BTreeMap<String, TestCaseReport>,
        stack: &CallStack,
    ) -> Result<()> {
        self.ensure_inputs_local_or_recover(inputs, stack)?;
        let chunk_size = if !spec.batch {
            1
        } else if spec.max_batch_size == 0 {
            misses.len().max(1)
        } else {
            spec.max_batch_size
        };
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        let chunk_slices: Vec<&[MappedCaseMiss]> = misses.chunks(chunk_size).collect();
        let chunk_results = self.scheduler.map_parallel(chunk_slices, |chunk| {
            let sandbox = ExecSandbox::new_in(&self.runtime.exec_tmp_root)?;
            stage_inputs(sandbox.root(), inputs, &self.cache)?;
            let argv = render_cmd_args_with_tsets(&spec.run_cmd, sandbox.root(), &resolve_tset)?;
            let env_map = render_env_map(&spec.env, sandbox.root(), &resolve_tset)?;
            let batch_specs: Vec<TestCaseSpec> = chunk.iter().map(|m| m.case.clone()).collect();
            let results = run_test_batch(
                sandbox.root(),
                sandbox.tmp_dir(),
                &argv,
                &env_map,
                &batch_specs,
            )?;
            self.counters
                .map_batches_executed
                .fetch_add(1, Ordering::Relaxed);
            Ok((chunk, results))
        });
        for item in chunk_results {
            let (chunk, results) = item?;
            self.record_batch_results(
                configured,
                &spec.map_name,
                common_edges,
                chunk,
                results,
                reports,
            )?;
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
            let encoded = encode_map_item_key(configured, map_name, &case.id);
            let Some(rec) = self.store.get_node(&encoded)? else {
                return Ok(None);
            };
            if rec.state != NodeState::Valid {
                return Ok(None);
            }
            let Some(Value::MapItem(verdict)) = rec.value.as_deref() else {
                return Ok(None);
            };
            if verdict.outcome != TestOutcome::Pass {
                return Ok(None);
            }
            reports.push(case_report_from_verdict(verdict.clone(), true));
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
                .and_then(|rec| rec.value.as_deref().map(|v| (rec.value_rev, v)))
            {
                Some((prev_rev, prev_val)) if prev_val.semantic_eq(&new_val) => prev_rev,
                _ => self.store.alloc_rev(),
            };
            self.store.put_node(
                NodeRecord {
                    key: encode_map_item_key(configured, map_name, &miss.case.id),
                    kind: KeyKind::MapItem,
                    state,
                    value_rev: rev,
                    value: Some(Arc::new(new_val)),
                    error,
                    updated_run_id: self.store.run_id(),
                },
                Some(common_edges.into()),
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
    ) -> Result<(
        BTreeMap<ArtifactId, ArtifactValue>,
        BTreeMap<String, FileObservation>,
    )> {
        let mut needed = spec.inputs.clone();
        let mut host_paths = Vec::new();
        let resolve_tset = |id: &str| self.store.get_tset_node(id).ok().flatten();
        collect_cmd_env_inputs(cmd, &spec.env, &resolve_tset, &mut needed, &mut host_paths);
        let resolved = self.resolve_inputs_deferred(needed, stack, edges)?;
        let host_obs = self.collect_host_observations(host_paths, stack, edges)?;
        Ok((resolved, host_obs))
    }
}

pub(super) fn encode_map_item_key(
    configured: &ConfiguredLabel,
    map_name: &str,
    item_id: &str,
) -> Vec<u8> {
    Key::MapItem {
        owner: configured.clone(),
        map_name: map_name.to_string(),
        item_id: item_id.to_string(),
    }
    .encode()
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
