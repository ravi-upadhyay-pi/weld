use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use anyhow::Result;
use anyhow::bail;

use super::Engine;
use super::graph::edge;
use super::testing::MAP_NAME_CASES;
use crate::executor::ActionExecResult;
use crate::executor::StagedCommand;
use crate::executor::StagedInput;
use crate::executor::compute_action_digest;
use crate::executor::is_abs_host_path;
use crate::executor::load_safe_source_input;
use crate::executor::run_genrule;
use crate::executor::unwrap_location_ref;
use crate::label::LabelRef;
use crate::label::TargetLabel;
use crate::label::normalize_rel_path;
use crate::model::Artifact;
use crate::model::Edge;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::TargetBuildValue;
use crate::model::TargetDecl;
use crate::model::Value;

pub(super) fn target_build_dep_labels(decl: &TargetDecl, package: &str) -> Result<Vec<String>> {
    match decl {
        TargetDecl::ExportFile { .. } => Ok(Vec::new()),
        TargetDecl::Filegroup { deps, .. } => collect_dep_labels(deps, &[], package),
        TargetDecl::Alias { actual, .. } => {
            Ok(vec![LabelRef::parse(actual, package)?.label.canonical()])
        }
        TargetDecl::Genrule {
            deps, tools, cmd, ..
        } => {
            let mut tool_refs: Vec<&str> = tools.iter().map(String::as_str).collect();
            if let Some(first) = cmd.first() {
                tool_refs.push(first.as_str());
            }
            collect_dep_labels(deps, &tool_refs, package)
        }
        TargetDecl::TestRule { tool, deps, .. } => {
            collect_dep_labels(deps, &[tool.as_str()], package)
        }
        TargetDecl::MappedTestRule {
            discover_tool,
            run_tool,
            deps,
            ..
        } => collect_dep_labels(deps, &[discover_tool.as_str(), run_tool.as_str()], package),
    }
}

impl Engine {
    pub(super) fn compute_target_build_from_decl(
        &mut self,
        label: &str,
        decl_rec: NodeRecord,
        decl: TargetDecl,
        dep_records: &HashMap<String, NodeRecord>,
    ) -> Result<(Value, Vec<Edge>)> {
        self.stats.targets_analyzed += 1;
        let parsed = TargetLabel::parse(label, "")?;
        let producer_key = Key::TargetBuild {
            label: label.to_string(),
        }
        .encode();
        let mut edges = vec![edge(0, &decl_rec)];
        let build = match decl {
            TargetDecl::ExportFile {
                src, executable, ..
            } => self.build_export_file(
                label,
                &parsed.package,
                &src,
                executable,
                producer_key,
                &mut edges,
            )?,
            TargetDecl::Filegroup { srcs, deps, .. } => self.build_filegroup(
                &parsed,
                &srcs,
                &deps,
                &producer_key,
                dep_records,
                &mut edges,
            )?,
            TargetDecl::Alias { actual, .. } => {
                self.build_alias(label, &parsed.package, &actual, dep_records, &mut edges)?
            }
            TargetDecl::Genrule { .. } => self.build_genrule(
                label,
                &parsed.package,
                producer_key,
                decl,
                dep_records,
                &mut edges,
            )?,
            TargetDecl::TestRule { .. } | TargetDecl::MappedTestRule { .. } => {
                self.build_test_prereqs(&parsed, decl, dep_records, &mut edges)?
            }
        };
        Ok((Value::TargetBuild(build), edges))
    }

    fn build_export_file(
        &mut self,
        label: &str,
        package: &str,
        src: &str,
        executable: bool,
        producer_key: String,
        edges: &mut Vec<Edge>,
    ) -> Result<TargetBuildValue> {
        let rel_path = src.rsplit('/').next().unwrap_or(src).to_string();
        let art =
            self.stage_source_artifact(src, package, rel_path, executable, producer_key, edges)?;
        let run_executable = art.executable.then(|| art.clone());
        Ok(TargetBuildValue {
            outputs: vec![art],
            run_executable,
            ..empty_target_build(label, false)
        })
    }

    fn build_filegroup(
        &mut self,
        parsed: &TargetLabel,
        srcs: &[String],
        deps: &[String],
        producer_key: &str,
        dep_records: &HashMap<String, NodeRecord>,
        edges: &mut Vec<Edge>,
    ) -> Result<TargetBuildValue> {
        let mut outputs = Vec::new();
        for src in srcs {
            let art = self.stage_source_artifact(
                src,
                &parsed.package,
                src.clone(),
                false,
                producer_key.to_string(),
                edges,
            )?;
            outputs.push(art);
        }
        for dep in deps {
            let dep_ref = LabelRef::parse(dep, &parsed.package)?;
            let (dep_rec, dep_arts) = self.demand_dep_ref(&dep_ref, Some(dep_records))?;
            edges.push(edge(edges.len(), &dep_rec));
            outputs.extend(dep_arts);
        }
        // The same artifact can reach a filegroup along several dependency paths.
        let mut seen = BTreeSet::new();
        outputs.retain(|art| seen.insert((art.producer_key.clone(), art.rel_path.clone())));
        Ok(TargetBuildValue {
            outputs,
            ..empty_target_build(&parsed.canonical(), false)
        })
    }

    fn build_alias(
        &mut self,
        label: &str,
        package: &str,
        actual: &str,
        dep_records: &HashMap<String, NodeRecord>,
        edges: &mut Vec<Edge>,
    ) -> Result<TargetBuildValue> {
        let actual_ref = LabelRef::parse(actual, package)?;
        let has_subtarget = actual_ref.subtarget.is_some();
        let (actual_rec, actual_arts) = self.demand_dep_ref(&actual_ref, Some(dep_records))?;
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
        Ok(TargetBuildValue {
            outputs: actual_arts,
            subtargets,
            run_executable,
            map_name,
            ..empty_target_build(label, is_test)
        })
    }

    fn build_genrule(
        &mut self,
        label: &str,
        package: &str,
        producer_key: String,
        decl: TargetDecl,
        dep_records: &HashMap<String, NodeRecord>,
        edges: &mut Vec<Edge>,
    ) -> Result<TargetBuildValue> {
        let TargetDecl::Genrule {
            srcs,
            deps,
            tools,
            outs,
            cmd,
            env,
            executable,
            ..
        } = decl
        else {
            unreachable!();
        };
        let mut tool_refs: Vec<&str> = tools.iter().map(String::as_str).collect();
        if let Some(first) = cmd.first() {
            tool_refs.push(first.as_str());
        }
        let (staged_srcs, staged_deps) =
            self.collect_rule_inputs(&srcs, &deps, &tool_refs, package, Some(dep_records), edges)?;
        let mut host_tools = Vec::new();
        for tool in tool_refs {
            if let Some(observation) = self.host_tool_obs(tool)? {
                host_tools.push((tool, observation));
            }
        }
        let staged = StagedCommand {
            scratch_root: &self.scratch_root,
            package,
            argv: &cmd,
            srcs: &staged_srcs,
            deps: &staged_deps,
            env: &env,
        };
        let action_digest = compute_action_digest(label, &staged, &outs, executable, &host_tools)?;
        self.stats.action_cache_lookups += 1;
        let cached = self.store.action_outputs(&action_digest)?;
        let exec = if let Some(outputs) = cached
            && outputs.iter().map(|a| &a.rel_path).eq(&outs)
            && outputs.iter().all(|a| a.producer_key == producer_key)
            && self.cas.contains_all(&outputs)?
        {
            self.stats.action_cache_hits += 1;
            ActionExecResult {
                outputs,
                isolation: "staged_local",
            }
        } else {
            let result = run_genrule(&staged, &self.cas, &producer_key, &outs, executable)?;
            self.stats.actions_executed += 1;
            self.store.record_action(&action_digest, &result.outputs)?;
            result
        };
        let subtargets = exec
            .outputs
            .iter()
            .map(|art| (art.rel_path.clone(), vec![art.clone()]))
            .collect();
        let run_executable = exec.outputs.iter().find(|a| a.executable).cloned();
        Ok(TargetBuildValue {
            outputs: exec.outputs,
            subtargets,
            run_executable,
            action_digest: Some(action_digest),
            isolation: Some(exec.isolation.to_string()),
            ..empty_target_build(label, false)
        })
    }

    fn build_test_prereqs(
        &mut self,
        parsed: &TargetLabel,
        decl: TargetDecl,
        dep_records: &HashMap<String, NodeRecord>,
        edges: &mut Vec<Edge>,
    ) -> Result<TargetBuildValue> {
        let (srcs, deps, tool_refs, map_name) = match &decl {
            TargetDecl::TestRule {
                tool, srcs, deps, ..
            } => (srcs.as_slice(), deps.as_slice(), vec![tool.as_str()], None),
            TargetDecl::MappedTestRule {
                discover_tool,
                run_tool,
                srcs,
                deps,
                ..
            } => (
                srcs.as_slice(),
                deps.as_slice(),
                vec![discover_tool.as_str(), run_tool.as_str()],
                Some(MAP_NAME_CASES),
            ),
            _ => unreachable!(),
        };
        let _ = self.collect_rule_inputs(
            srcs,
            deps,
            &tool_refs,
            &parsed.package,
            Some(dep_records),
            edges,
        )?;
        Ok(TargetBuildValue {
            map_name: map_name.map(str::to_string),
            isolation: Some("staged_local".to_string()),
            ..empty_target_build(&parsed.canonical(), true)
        })
    }

    fn stage_source_artifact(
        &mut self,
        src: &str,
        package: &str,
        rel_path: String,
        force_exec: bool,
        producer_key: String,
        edges: &mut Vec<Edge>,
    ) -> Result<Artifact> {
        let src_rec = self.demand_key(&Key::SourceFile {
            path: src.to_string(),
        })?;
        edges.push(edge(edges.len(), &src_rec));
        let input = load_safe_source_input(&self.repo_root, &self.canon_repo_root, src, package)?;
        let (sha256, size) = self.cas.put_bytes(&input.source_bytes)?;
        Ok(Artifact {
            rel_path,
            sha256,
            size,
            executable: force_exec || input.executable,
            producer_key,
        })
    }

    pub(super) fn collect_rule_inputs(
        &mut self,
        srcs: &[String],
        deps: &[String],
        tool_refs: &[&str],
        package: &str,
        preloaded_deps: Option<&HashMap<String, NodeRecord>>,
        edges: &mut Vec<Edge>,
    ) -> Result<(Vec<StagedInput>, Vec<StagedInput>)> {
        let mut all_srcs = Vec::new();
        let mut seen_srcs = BTreeSet::new();
        for src in srcs {
            push_unique(&mut all_srcs, &mut seen_srcs, src.clone());
        }
        let mut all_deps = Vec::new();
        let mut seen_deps = BTreeSet::new();
        for dep in deps {
            push_unique(&mut all_deps, &mut seen_deps, dep.clone());
        }
        let mut extra_src_tools = Vec::new();
        let mut seen_src_tools = BTreeSet::new();
        let mut seen_hosts = BTreeSet::new();
        for raw_tool in tool_refs {
            let inner = unwrap_location_ref(raw_tool);
            if inner.starts_with("//") || inner.starts_with(':') {
                push_unique(&mut all_deps, &mut seen_deps, inner.to_string());
            } else if is_abs_host_path(inner) {
                if seen_hosts.insert(inner.to_string()) {
                    let host_rec = self.demand_key(&Key::HostFile {
                        path: inner.to_string(),
                    })?;
                    edges.push(edge(edges.len(), &host_rec));
                }
            } else {
                let resolved = normalize_rel_path(inner)?;
                if !seen_srcs.contains(&resolved) {
                    push_unique(&mut extra_src_tools, &mut seen_src_tools, resolved);
                }
            }
        }
        let staged_srcs = self.collect_src_inputs(&all_srcs, package, edges)?;
        let mut staged_deps = self.collect_src_inputs(&extra_src_tools, package, edges)?;
        staged_deps.extend(self.collect_dep_inputs(&all_deps, package, preloaded_deps, edges)?);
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
        preloaded_deps: Option<&HashMap<String, NodeRecord>>,
        edges: &mut Vec<Edge>,
    ) -> Result<Vec<StagedInput>> {
        let mut inputs = Vec::new();
        for raw_dep in deps {
            let parsed = LabelRef::parse(raw_dep, package)?;
            let canonical_dep = parsed.label.canonical();
            let (dep_rec, artifacts) = self.demand_dep_ref(&parsed, preloaded_deps)?;
            edges.push(edge(edges.len(), &dep_rec));
            let label_dir = parsed.label.out_rel_dir();
            let single_output = matches!(
                dep_rec.value.as_ref(),
                Some(Value::TargetBuild(tb)) if tb.outputs.len() == 1
            );
            for art in artifacts {
                let bytes = self.load_artifact_bytes_with_recovery(&art)?;
                let mut ref_keys = vec![format!("{canonical_dep}[{}]", art.rel_path)];
                if single_output {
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
        parsed: &LabelRef,
        preloaded_deps: Option<&HashMap<String, NodeRecord>>,
    ) -> Result<(NodeRecord, Vec<Artifact>)> {
        let label = parsed.label.canonical();
        let preloaded = preloaded_deps.and_then(|deps| deps.get(&label));
        if let Some(sub) = &parsed.subtarget {
            let rec = self.demand_target_subtarget_node(&label, sub, preloaded)?;
            let Some(Value::TargetSubtarget { artifacts }) = rec.value.clone() else {
                bail!("missing subtarget value for '{label}[{sub}]'");
            };
            return Ok((rec, artifacts));
        }
        let rec = match preloaded {
            Some(cached) => cached.clone(),
            None => self.demand_target_build_node(&label, false)?,
        };
        let Some(Value::TargetBuild(tb)) = rec.value.as_ref() else {
            bail!("missing build value for dependency '{label}'");
        };
        let outputs = tb.outputs.clone();
        Ok((rec, outputs))
    }
}

fn collect_dep_labels(deps: &[String], tool_refs: &[&str], package: &str) -> Result<Vec<String>> {
    let mut labels = Vec::new();
    let mut seen = BTreeSet::new();
    for dep in deps {
        let canonical = LabelRef::parse(dep, package)?.label.canonical();
        push_unique(&mut labels, &mut seen, canonical);
    }
    for raw_tool in tool_refs {
        let inner = unwrap_location_ref(raw_tool);
        if inner.starts_with("//") || inner.starts_with(':') {
            let canonical = LabelRef::parse(inner, package)?.label.canonical();
            push_unique(&mut labels, &mut seen, canonical);
        }
    }
    Ok(labels)
}

fn empty_target_build(label: &str, is_test: bool) -> TargetBuildValue {
    TargetBuildValue {
        label: label.to_string(),
        is_test,
        outputs: Vec::new(),
        subtargets: BTreeMap::new(),
        run_executable: None,
        map_name: None,
        action_digest: None,
        isolation: None,
    }
}

fn push_unique(list: &mut Vec<String>, seen: &mut BTreeSet<String>, value: String) {
    if seen.insert(value.clone()) {
        list.push(value);
    }
}
