use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::ProviderValue;
use crate::model::TSetNode;
use crate::model::WriteContent;
use crate::model::compute_tset_node_id;

/// Rewrites declared artifact `action_idx` fields strictly for artifacts owned by `current_owner`,
/// updating newly created `TSetNode` IDs bottom-up and returning only nodes reachable from `analysis`.
pub fn normalize_declared_action_indices(
    analysis: &mut AnalysisResult,
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
    current_owner: &ConfiguredLabel,
) {
    let mut owner_idx = collect_action_output_indices(&analysis.actions);
    for dyn_spec in &analysis.dynamics {
        for (short_path, idx) in &dyn_spec.output_action_indices {
            owner_idx.insert(short_path.clone(), *idx);
        }
    }
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, current_owner, &owner_idx);
    let id_remap = normalize_tset_nodes(tset_nodes, current_owner, &owner_idx, &rewrite);
    for fields in analysis.providers.0.values_mut() {
        for value in fields.values_mut() {
            rewrite_provider_artifacts(value, &rewrite, &id_remap);
        }
    }
    for map in &mut analysis.maps {
        for id in &mut map.inputs {
            rewrite(id);
        }
        for id in &mut map.fingerprint_covered_inputs {
            rewrite(id);
        }
        rewrite_cmd_artifacts(&mut map.discover_cmd, &rewrite, &id_remap);
        rewrite_cmd_artifacts(&mut map.run_cmd, &rewrite, &id_remap);
        for spec in map.env.values_mut() {
            rewrite_cmd_artifacts(spec, &rewrite, &id_remap);
        }
    }
    for dyn_spec in &mut analysis.dynamics {
        for id in &mut dyn_spec.inputs {
            rewrite(id);
        }
        for val in dyn_spec.captured_args.values_mut() {
            rewrite_provider_artifacts(val, &rewrite, &id_remap);
        }
    }
    for action in &mut analysis.actions {
        rewrite_action_artifacts(&mut action.kind, &rewrite, &id_remap);
    }
    retain_reachable_tset_nodes(analysis, tset_nodes);
}

/// Normalizes artifact `action_idx` references and newly created `TSetNode`s emitted by a `dynamic_output` callback.
pub fn normalize_dynamic_tset_nodes(
    actions: &mut [ActionSpec],
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
    current_owner: &ConfiguredLabel,
) {
    let owner_idx = collect_action_output_indices(actions);
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, current_owner, &owner_idx);
    let id_remap = normalize_tset_nodes(tset_nodes, current_owner, &owner_idx, &rewrite);
    for action in actions.iter_mut() {
        rewrite_action_artifacts(&mut action.kind, &rewrite, &id_remap);
    }
    if tset_nodes.is_empty() {
        return;
    }
    let mut roots = Vec::new();
    for action in actions.iter() {
        collect_action_tset_roots(&action.kind, &mut roots);
    }
    retain_reachable_from_roots(roots, tset_nodes);
}

fn collect_action_output_indices(actions: &[ActionSpec]) -> BTreeMap<String, u32> {
    let mut owner_idx = BTreeMap::new();
    for action in actions {
        for output in &action.outputs {
            owner_idx.insert(output.short_path.clone(), action.idx);
        }
    }
    owner_idx
}

fn remap_tset_id(id: &mut String, id_remap: &BTreeMap<String, String>) {
    if let Some(new_id) = id_remap.get(id.as_str()) {
        *id = new_id.clone();
    }
}

fn rewrite_action_artifacts(
    kind: &mut ActionKind,
    rewrite: &impl Fn(&mut ArtifactId),
    id_remap: &BTreeMap<String, String>,
) {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => {
            rewrite_cmd_artifacts(cmd, rewrite, id_remap);
            for spec in env.values_mut() {
                rewrite_cmd_artifacts(spec, rewrite, id_remap);
            }
            if let Some(id) = cwd {
                rewrite(id);
            }
        }
        ActionKind::Write { content, .. } => {
            if let WriteContent::CmdArgs(spec) = content {
                rewrite_cmd_artifacts(spec, rewrite, id_remap);
            }
        }
        ActionKind::WriteJson { inputs, .. } => {
            for id in inputs {
                rewrite(id);
            }
        }
        ActionKind::CopyFile { src, .. } => rewrite(src),
        ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
            for id in entries.values_mut() {
                rewrite(id);
            }
        }
        ActionKind::FilteredDir { src_dir, .. } => rewrite(src_dir),
        ActionKind::MergedDir { dirs, .. } => {
            for id in dirs {
                rewrite(id);
            }
        }
        ActionKind::ExtractArchive { archive, .. } => rewrite(archive),
        ActionKind::DownloadFile { .. } => {}
    }
}

fn rewrite_artifact_owner_idx(
    id: &mut ArtifactId,
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
) {
    match id {
        ArtifactId::Declared {
            owner,
            action_idx,
            short_path,
            ..
        } if owner == current_owner => {
            if let Some(actual) = owner_idx.get(short_path) {
                *action_idx = *actual;
            }
        }
        ArtifactId::Projected { base, .. } => {
            rewrite_artifact_owner_idx(base, current_owner, owner_idx);
        }
        ArtifactId::Declared { .. } | ArtifactId::Source { .. } => {}
    }
}

fn rewrite_cmd_artifacts(
    spec: &mut CmdArgsSpec,
    rewrite: &impl Fn(&mut ArtifactId),
    id_remap: &BTreeMap<String, String>,
) {
    for part in &mut spec.parts {
        match part {
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => rewrite(id),
            CmdArgPart::Nested(inner) => rewrite_cmd_artifacts(inner, rewrite, id_remap),
            CmdArgPart::TSetProjection { root_id, .. } => remap_tset_id(root_id, id_remap),
            CmdArgPart::Literal(_) => {}
        }
    }
    for hidden in &mut spec.hidden {
        rewrite(hidden);
    }
    for proj in &mut spec.hidden_projections {
        remap_tset_id(&mut proj.root_id, id_remap);
    }
}

fn rewrite_provider_artifacts(
    value: &mut ProviderValue,
    rewrite: &impl Fn(&mut ArtifactId),
    id_remap: &BTreeMap<String, String>,
) {
    match value {
        ProviderValue::Artifact(id) => rewrite(id),
        ProviderValue::CmdArgs(spec) => rewrite_cmd_artifacts(spec, rewrite, id_remap),
        ProviderValue::TSet(tset) => remap_tset_id(&mut tset.root_id, id_remap),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                rewrite_provider_artifacts(item, rewrite, id_remap);
            }
        }
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            for item in entries.values_mut() {
                rewrite_provider_artifacts(item, rewrite, id_remap);
            }
        }
        ProviderValue::Provider { fields, .. } => {
            for item in fields.values_mut() {
                rewrite_provider_artifacts(item, rewrite, id_remap);
            }
        }
        _ => {}
    }
}

fn normalize_tset_nodes(
    tset_nodes: &mut [(String, Arc<TSetNode>)],
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
    rewrite: &impl Fn(&mut ArtifactId),
) -> BTreeMap<String, String> {
    let mut id_remap: BTreeMap<String, String> = BTreeMap::new();
    for (old_id, node_arc) in tset_nodes.iter_mut() {
        if !tset_node_needs_rewrite(node_arc, current_owner, owner_idx, &id_remap) {
            continue;
        }
        let mut updated = node_arc.as_ref().clone();
        for dep in &mut updated.deps {
            remap_tset_id(dep, &id_remap);
        }
        if let Some(val) = updated.value.as_deref_mut() {
            rewrite_provider_artifacts(val, rewrite, &id_remap);
        }
        for spec in updated.args_projections.values_mut() {
            rewrite_cmd_artifacts(spec, rewrite, &id_remap);
        }
        for inputs in updated.json_projection_inputs.values_mut() {
            for id in inputs {
                rewrite(id);
            }
        }
        let new_id = compute_tset_node_id(&updated);
        if new_id != *old_id {
            id_remap.insert(old_id.clone(), new_id.clone());
            *old_id = new_id;
        }
        *node_arc = Arc::new(updated);
    }
    id_remap
}

fn tset_node_needs_rewrite(
    node: &TSetNode,
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
    id_remap: &BTreeMap<String, String>,
) -> bool {
    node.deps.iter().any(|dep| id_remap.contains_key(dep))
        || node
            .value
            .as_deref()
            .is_some_and(|val| provider_needs_rewrite(val, current_owner, owner_idx, id_remap))
        || node
            .args_projections
            .values()
            .any(|spec| cmd_needs_rewrite(spec, current_owner, owner_idx, id_remap))
        || node.json_projection_inputs.values().any(|inputs| {
            inputs
                .iter()
                .any(|id| artifact_needs_rewrite(id, current_owner, owner_idx))
        })
}

fn artifact_needs_rewrite(
    id: &ArtifactId,
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
) -> bool {
    match id {
        ArtifactId::Declared {
            owner,
            action_idx,
            short_path,
            ..
        } if owner == current_owner => owner_idx
            .get(short_path)
            .is_some_and(|actual| actual != action_idx),
        ArtifactId::Projected { base, .. } => {
            artifact_needs_rewrite(base, current_owner, owner_idx)
        }
        ArtifactId::Declared { .. } | ArtifactId::Source { .. } => false,
    }
}

fn cmd_needs_rewrite(
    spec: &CmdArgsSpec,
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
    id_remap: &BTreeMap<String, String>,
) -> bool {
    spec.parts.iter().any(|part| match part {
        CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => {
            artifact_needs_rewrite(id, current_owner, owner_idx)
        }
        CmdArgPart::Nested(inner) => cmd_needs_rewrite(inner, current_owner, owner_idx, id_remap),
        CmdArgPart::TSetProjection { root_id, .. } => id_remap.contains_key(root_id.as_str()),
        CmdArgPart::Literal(_) => false,
    }) || spec
        .hidden
        .iter()
        .any(|id| artifact_needs_rewrite(id, current_owner, owner_idx))
        || spec
            .hidden_projections
            .iter()
            .any(|proj| id_remap.contains_key(proj.root_id.as_str()))
}

fn provider_needs_rewrite(
    value: &ProviderValue,
    current_owner: &ConfiguredLabel,
    owner_idx: &BTreeMap<String, u32>,
    id_remap: &BTreeMap<String, String>,
) -> bool {
    match value {
        ProviderValue::Artifact(id) => artifact_needs_rewrite(id, current_owner, owner_idx),
        ProviderValue::CmdArgs(spec) => cmd_needs_rewrite(spec, current_owner, owner_idx, id_remap),
        ProviderValue::TSet(tset) => id_remap.contains_key(&tset.root_id),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => items
            .iter()
            .any(|item| provider_needs_rewrite(item, current_owner, owner_idx, id_remap)),
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => entries
            .values()
            .any(|item| provider_needs_rewrite(item, current_owner, owner_idx, id_remap)),
        ProviderValue::Provider { fields, .. } => fields
            .values()
            .any(|item| provider_needs_rewrite(item, current_owner, owner_idx, id_remap)),
        _ => false,
    }
}

fn retain_reachable_tset_nodes(
    analysis: &AnalysisResult,
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
) {
    if tset_nodes.is_empty() {
        return;
    }
    let mut stack = Vec::new();
    for fields in analysis.providers.0.values() {
        for value in fields.values() {
            collect_provider_tset_roots(value, &mut stack);
        }
    }
    for dyn_spec in &analysis.dynamics {
        for val in dyn_spec.captured_args.values() {
            collect_provider_tset_roots(val, &mut stack);
        }
    }
    for action in &analysis.actions {
        collect_action_tset_roots(&action.kind, &mut stack);
    }
    for map in &analysis.maps {
        collect_cmd_tset_roots(&map.discover_cmd, &mut stack);
        collect_cmd_tset_roots(&map.run_cmd, &mut stack);
        for spec in map.env.values() {
            collect_cmd_tset_roots(spec, &mut stack);
        }
    }
    retain_reachable_from_roots(stack, tset_nodes);
}

fn retain_reachable_from_roots(
    mut stack: Vec<String>,
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
) {
    let pending: HashMap<&str, &TSetNode> = tset_nodes
        .iter()
        .map(|(id, node)| (id.as_str(), node.as_ref()))
        .collect();
    let mut keep = HashSet::new();
    while let Some(id) = stack.pop() {
        let Some(&node) = pending.get(id.as_str()) else {
            continue;
        };
        if !keep.insert(id) {
            continue;
        }
        for dep in &node.deps {
            stack.push(dep.clone());
        }
        if let Some(val) = node.value.as_deref() {
            collect_provider_tset_roots(val, &mut stack);
        }
        for spec in node.args_projections.values() {
            collect_cmd_tset_roots(spec, &mut stack);
        }
    }
    tset_nodes.retain(|(id, _)| keep.contains(id.as_str()));
}

fn collect_action_tset_roots(kind: &ActionKind, out: &mut Vec<String>) {
    match kind {
        ActionKind::Run { cmd, env, .. } => {
            collect_cmd_tset_roots(cmd, out);
            for spec in env.values() {
                collect_cmd_tset_roots(spec, out);
            }
        }
        ActionKind::Write {
            content: WriteContent::CmdArgs(spec),
            ..
        } => collect_cmd_tset_roots(spec, out),
        _ => {}
    }
}

fn collect_cmd_tset_roots(spec: &CmdArgsSpec, out: &mut Vec<String>) {
    for part in &spec.parts {
        match part {
            CmdArgPart::Nested(inner) => collect_cmd_tset_roots(inner, out),
            CmdArgPart::TSetProjection { root_id, .. } => out.push(root_id.clone()),
            CmdArgPart::Literal(_) | CmdArgPart::Artifact(_) | CmdArgPart::Output(_) => {}
        }
    }
    for proj in &spec.hidden_projections {
        out.push(proj.root_id.clone());
    }
}

fn collect_provider_tset_roots(value: &ProviderValue, out: &mut Vec<String>) {
    match value {
        ProviderValue::TSet(tset) => out.push(tset.root_id.clone()),
        ProviderValue::CmdArgs(spec) => collect_cmd_tset_roots(spec, out),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                collect_provider_tset_roots(item, out);
            }
        }
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            for item in entries.values() {
                collect_provider_tset_roots(item, out);
            }
        }
        ProviderValue::Provider { fields, .. } => {
            for item in fields.values() {
                collect_provider_tset_roots(item, out);
            }
        }
        _ => {}
    }
}
