use std::collections::BTreeMap;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use super::Engine;
use super::graph::edge;
use super::graph::retained_value_rev;
use crate::executor::BatchReportEntry;
use crate::executor::StagedCommand;
use crate::executor::compute_action_digest;
use crate::executor::compute_map_item_digest;
use crate::executor::run_discover;
use crate::executor::run_single_test;
use crate::executor::run_test_batch;
use crate::executor::verdict_from_batch_entry;
use crate::label::TargetLabel;
use crate::model::Edge;
use crate::model::Key;
use crate::model::MapDiscoverValue;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::TargetDecl;
use crate::model::TargetTestReport;
use crate::model::TestCaseReport;
use crate::model::TestCaseSpec;
use crate::model::TestOutcome;
use crate::model::TestVerdict;
use crate::model::Value;

pub(super) const MAP_NAME_CASES: &str = "cases";

impl Engine {
    pub(super) fn compute_map_discover(
        &mut self,
        label: &str,
        _map_name: &str,
    ) -> Result<(Value, Vec<Edge>)> {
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
            None,
            &mut edges,
        )?;
        let argv = build_argv(&discover_tool, &discover_args);
        let staged = StagedCommand {
            scratch_root: &self.scratch_root,
            package: &parsed.package,
            argv: &argv,
            srcs: &staged_srcs,
            deps: &staged_deps,
            env: &env,
        };
        let (cases, manifest_digest) = run_discover(&staged)?;
        self.stats.actions_executed += 1;
        Ok((
            Value::MapDiscover(MapDiscoverValue {
                cases,
                manifest_digest,
            }),
            edges,
        ))
    }

    pub(super) fn compute_single_map_item(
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
        let TargetDecl::TestRule {
            tool,
            args,
            srcs,
            deps,
            env,
            ..
        } = decl
        else {
            bail!("single map item evaluation only supports test_rule for '{label}'");
        };
        let mut edges = vec![edge(0, &decl_rec)];
        let (staged_srcs, staged_deps) = self.collect_rule_inputs(
            &srcs,
            &deps,
            &[tool.as_str()],
            &parsed.package,
            None,
            &mut edges,
        )?;
        let host = self.host_tool_obs(&tool)?.map(|obs| (tool.as_str(), obs));
        let argv = build_argv(&tool, &args);
        let staged = StagedCommand {
            scratch_root: &self.scratch_root,
            package: &parsed.package,
            argv: &argv,
            srcs: &staged_srcs,
            deps: &staged_deps,
            env: &env,
        };
        let input_digest = compute_action_digest(label, &staged, &[], false, host.as_slice())?;
        let item_key = map_item_key(label, map_name, item_id).encode();
        if !self.run_test_rerun
            && let Some(prev) = self.store.get_node(&item_key, &mut self.stats)?
            && let Some(verdict) = reusable_pass_verdict(Some(&prev), &input_digest)
        {
            self.stats.map_items_reused += 1;
            return Ok((Value::MapItem(verdict.clone()), edges));
        }
        let res = run_single_test(&staged)?;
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

    pub(super) fn execute_single_test_target(
        &mut self,
        label: &str,
        rerun: bool,
    ) -> Result<TargetTestReport> {
        let _ = self.demand_target_build(label)?;
        let item_key = map_item_key(label, "default", "main");
        let before_reused = self.stats.map_items_reused;
        let rec = if rerun {
            let prev = self.store.get_node(&item_key.encode(), &mut self.stats)?;
            self.recompute_node(&item_key, prev)?
        } else {
            self.demand_key(&item_key)?
        };
        let Some(Value::MapItem(verdict)) = rec.value else {
            bail!("missing verdict for test target '{label}'");
        };
        let cached = self.stats.map_items_reused > before_reused
            || (!rerun && verdict.origin_run_id != self.store.run_id);
        Ok(target_test_report(
            label,
            vec![case_report_from_verdict(verdict, cached)],
        ))
    }

    pub(super) fn execute_mapped_test_target(
        &mut self,
        label: &str,
        case_filter: Option<&str>,
        rerun: bool,
    ) -> Result<TargetTestReport> {
        // Build all declared prerequisites first so broken binaries are never hidden by cached verdicts.
        let _ = self.demand_target_build(label)?;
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
        } = self.demand_target_decl(label)?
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
                let spec = discover
                    .cases
                    .get(wanted)
                    .ok_or_else(|| anyhow!("unknown test case '{wanted}' in target '{label}'"))?;
                vec![spec.clone()]
            }
            None => discover.cases.values().cloned().collect(),
        };
        if !rerun && let Some(clean_cases) = self.try_reuse_clean_mapped_cases(label, &selected)? {
            self.stats.map_items_reused += clean_cases.len() as u64;
            return Ok(target_test_report(label, clean_cases));
        }
        let parsed = TargetLabel::parse(label, "")?;
        let mut common_edges = vec![edge(0, &disc_rec)];
        let (staged_srcs, staged_deps) = self.collect_rule_inputs(
            &srcs,
            &deps,
            &[run_tool.as_str()],
            &parsed.package,
            None,
            &mut common_edges,
        )?;
        let host_obs = self.host_tool_obs(&run_tool)?;
        let argv = build_argv(&run_tool, &run_args);
        let scratch_root = self.scratch_root.clone();
        let staged = StagedCommand {
            scratch_root: &scratch_root,
            package: &parsed.package,
            argv: &argv,
            srcs: &staged_srcs,
            deps: &staged_deps,
            env: &env,
        };
        let mut reports = BTreeMap::new();
        let mut misses = Vec::new();
        for spec in selected {
            let input_digest = compute_map_item_digest(
                label,
                &staged,
                &spec,
                &fingerprint_covered_srcs,
                host_obs.as_ref(),
            )?;
            let item_key = map_item_key(label, MAP_NAME_CASES, &spec.id).encode();
            let prev = self.store.get_node(&item_key, &mut self.stats)?;
            if !rerun
                && let Some(prev_rec) = &prev
                && let Some(verdict) = reusable_pass_verdict(Some(prev_rec), &input_digest)
            {
                self.stats.map_items_reused += 1;
                let prev_edges = self.store.get_forward_edges(&item_key, &mut self.stats)?;
                if prev_rec.state != NodeState::Valid || prev_edges != common_edges {
                    let mut promoted = prev_rec.clone();
                    promoted.state = NodeState::Valid;
                    self.store
                        .put_node(promoted, Some(common_edges.clone()), &mut self.stats)?;
                }
                reports.insert(spec.id, case_report_from_verdict(verdict.clone(), true));
                continue;
            }
            misses.push(MappedCaseMiss {
                spec,
                input_digest,
                prev,
            });
        }
        let chunk_size = if !batch {
            1
        } else if max_batch_size == 0 {
            misses.len().max(1)
        } else {
            max_batch_size
        };
        for chunk in misses.chunks(chunk_size) {
            let specs: Vec<TestCaseSpec> = chunk.iter().map(|m| m.spec.clone()).collect();
            let batch_results = run_test_batch(&staged, &specs)?;
            self.stats.map_batches_executed += 1;
            self.record_mapped_batch_results(
                label,
                &common_edges,
                chunk,
                batch_results,
                &mut reports,
            )?;
        }
        Ok(target_test_report(label, reports.into_values().collect()))
    }

    fn try_reuse_clean_mapped_cases(
        &mut self,
        label: &str,
        selected: &[TestCaseSpec],
    ) -> Result<Option<Vec<TestCaseReport>>> {
        let mut cached_reports = Vec::with_capacity(selected.len());
        for spec in selected {
            let item_key = map_item_key(label, MAP_NAME_CASES, &spec.id).encode();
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
            cached_reports.push(case_report_from_verdict(verdict, true));
        }
        Ok(Some(cached_reports))
    }

    fn record_mapped_batch_results(
        &mut self,
        label: &str,
        common_edges: &[Edge],
        chunk: &[MappedCaseMiss],
        mut batch_results: BTreeMap<String, BatchReportEntry>,
        reports: &mut BTreeMap<String, TestCaseReport>,
    ) -> Result<()> {
        for miss in chunk {
            let entry = batch_results
                .remove(&miss.spec.id)
                .ok_or_else(|| anyhow!("missing batch result for '{}'", miss.spec.id))?;
            let verdict =
                verdict_from_batch_entry(entry, miss.input_digest.clone(), self.store.run_id);
            self.stats.map_items_executed += 1;
            let (state, error) = if verdict.outcome == TestOutcome::Fail {
                self.stats.map_items_failed += 1;
                (NodeState::Failed, Some(verdict.diagnostics.clone()))
            } else {
                (NodeState::Valid, None)
            };
            let new_val = Value::MapItem(verdict.clone());
            let rev = retained_value_rev(miss.prev.as_ref(), &new_val)
                .unwrap_or_else(|| self.store.alloc_rev());
            self.store.put_node(
                NodeRecord {
                    key: map_item_key(label, MAP_NAME_CASES, &miss.spec.id).encode(),
                    kind: "map_item".to_string(),
                    state,
                    value_rev: rev,
                    value: Some(new_val),
                    error,
                    updated_run_id: self.store.run_id,
                },
                Some(common_edges.to_vec()),
                &mut self.stats,
            )?;
            reports.insert(verdict.id.clone(), case_report_from_verdict(verdict, false));
        }
        Ok(())
    }
}

struct MappedCaseMiss {
    spec: TestCaseSpec,
    input_digest: String,
    prev: Option<NodeRecord>,
}

fn build_argv(tool: &str, args: &[String]) -> Vec<String> {
    let mut argv = Vec::with_capacity(1 + args.len());
    argv.push(tool.to_string());
    argv.extend(args.iter().cloned());
    argv
}

fn map_item_key(label: &str, map_name: &str, item_id: &str) -> Key {
    Key::MapItem {
        label: label.to_string(),
        map_name: map_name.to_string(),
        item_id: item_id.to_string(),
    }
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
    let passed = cases.iter().all(|c| c.outcome == TestOutcome::Pass);
    TargetTestReport {
        label: label.to_string(),
        passed,
        cases,
    }
}
