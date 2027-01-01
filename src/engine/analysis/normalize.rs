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
    if owner_idx.is_empty() {
        retain_reachable_tset_nodes(tset_nodes, |roots| analysis.collect_tset_ids(roots));
        return;
    }
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, current_owner, &owner_idx);
    let id_remap = normalize_tset_nodes(tset_nodes, &rewrite);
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
    retain_reachable_tset_nodes(tset_nodes, |roots| analysis.collect_tset_ids(roots));
}

/// Normalizes artifact `action_idx` references and newly created `TSetNode`s emitted by a `dynamic_output` callback.
pub fn normalize_dynamic_tset_nodes(
    actions: &mut [ActionSpec],
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
    current_owner: &ConfiguredLabel,
) {
    let owner_idx = collect_action_output_indices(actions);
    if owner_idx.is_empty() {
        retain_reachable_tset_nodes(tset_nodes, |roots| {
            for action in actions.iter() {
                action.kind.collect_tset_ids(roots);
            }
        });
        return;
    }
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, current_owner, &owner_idx);
    let id_remap = normalize_tset_nodes(tset_nodes, &rewrite);
    for action in actions.iter_mut() {
        rewrite_action_artifacts(&mut action.kind, &rewrite, &id_remap);
    }
    retain_reachable_tset_nodes(tset_nodes, |roots| {
        for action in actions.iter() {
            action.kind.collect_tset_ids(roots);
        }
    });
}

fn collect_action_output_indices(actions: &[ActionSpec]) -> HashMap<String, u32> {
    let mut owner_idx = HashMap::new();
    for action in actions {
        for output in &action.outputs {
            owner_idx.insert(output.short_path.clone(), action.idx);
        }
    }
    owner_idx
}

fn normalize_tset_nodes(
    tset_nodes: &mut [(String, Arc<TSetNode>)],
    rewrite: &impl Fn(&mut ArtifactId) -> bool,
) -> HashMap<String, String> {
    let mut id_remap: HashMap<String, String> = HashMap::new();
    for (old_id, node_arc) in tset_nodes.iter_mut() {
        let updated = Arc::make_mut(node_arc);
        let mut changed = false;
        for dep in &mut updated.deps {
            changed |= remap_tset_id(dep, &id_remap);
        }
        if let Some(val) = updated.value.as_deref_mut() {
            changed |= rewrite_provider_artifacts(val, rewrite, &id_remap);
        }
        for spec in updated.args_projections.values_mut() {
            changed |= rewrite_cmd_artifacts(spec, rewrite, &id_remap);
        }
        for inputs in updated.json_projection_inputs.values_mut() {
            for id in inputs {
                changed |= rewrite(id);
            }
        }
        if !changed {
            continue;
        }
        let new_id = compute_tset_node_id(updated);
        if new_id != *old_id {
            id_remap.insert(old_id.clone(), new_id.clone());
            *old_id = new_id;
        }
    }
    id_remap
}

fn rewrite_action_artifacts(
    kind: &mut ActionKind,
    rewrite: &impl Fn(&mut ArtifactId) -> bool,
    id_remap: &HashMap<String, String>,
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
        ActionKind::Write {
            content: WriteContent::CmdArgs(spec),
            ..
        } => {
            rewrite_cmd_artifacts(spec, rewrite, id_remap);
        }
        ActionKind::WriteJson { inputs, .. } => {
            for id in inputs {
                rewrite(id);
            }
        }
        ActionKind::CopyFile { src, .. } => {
            rewrite(src);
        }
        ActionKind::SymlinkedDir { entries, .. } | ActionKind::CopiedDir { entries, .. } => {
            for id in entries.values_mut() {
                rewrite(id);
            }
        }
        ActionKind::FilteredDir { src_dir, .. } => {
            rewrite(src_dir);
        }
        ActionKind::MergedDir { dirs, .. } => {
            for id in dirs {
                rewrite(id);
            }
        }
        ActionKind::ExtractArchive { archive, .. } => {
            rewrite(archive);
        }
        ActionKind::Write { .. } | ActionKind::DownloadFile { .. } => {}
    }
}

fn rewrite_provider_artifacts(
    value: &mut ProviderValue,
    rewrite: &impl Fn(&mut ArtifactId) -> bool,
    id_remap: &HashMap<String, String>,
) -> bool {
    let mut changed = false;
    match value {
        ProviderValue::Artifact(id) => changed |= rewrite(id),
        ProviderValue::CmdArgs(spec) => changed |= rewrite_cmd_artifacts(spec, rewrite, id_remap),
        ProviderValue::TSet(tset) => changed |= remap_tset_id(&mut tset.root_id, id_remap),
        ProviderValue::List(items) | ProviderValue::Tuple(items) => {
            for item in items {
                changed |= rewrite_provider_artifacts(item, rewrite, id_remap);
            }
        }
        ProviderValue::Dict(entries)
        | ProviderValue::Struct(entries)
        | ProviderValue::Provider {
            fields: entries, ..
        } => {
            for item in entries.values_mut() {
                changed |= rewrite_provider_artifacts(item, rewrite, id_remap);
            }
        }
        _ => {}
    }
    changed
}

fn rewrite_cmd_artifacts(
    spec: &mut CmdArgsSpec,
    rewrite: &impl Fn(&mut ArtifactId) -> bool,
    id_remap: &HashMap<String, String>,
) -> bool {
    let mut changed = false;
    for part in &mut spec.parts {
        match part {
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => changed |= rewrite(id),
            CmdArgPart::Nested(inner) => {
                changed |= rewrite_cmd_artifacts(inner, rewrite, id_remap);
            }
            CmdArgPart::TSetProjection { root_id, .. } => {
                changed |= remap_tset_id(root_id, id_remap);
            }
            CmdArgPart::Literal(_) => {}
        }
    }
    for hidden in &mut spec.hidden {
        changed |= rewrite(hidden);
    }
    for proj in &mut spec.hidden_projections {
        changed |= remap_tset_id(&mut proj.root_id, id_remap);
    }
    changed
}

fn rewrite_artifact_owner_idx(
    id: &mut ArtifactId,
    current_owner: &ConfiguredLabel,
    owner_idx: &HashMap<String, u32>,
) -> bool {
    match id {
        ArtifactId::Declared {
            owner,
            action_idx,
            short_path,
            ..
        } if owner == current_owner => {
            let Some(&actual) = owner_idx.get(short_path) else {
                return false;
            };
            if *action_idx == actual {
                return false;
            }
            *action_idx = actual;
            true
        }
        ArtifactId::Projected { base, .. } => {
            rewrite_artifact_owner_idx(base, current_owner, owner_idx)
        }
        ArtifactId::Declared { .. } | ArtifactId::Source { .. } => false,
    }
}

fn remap_tset_id(id: &mut String, id_remap: &HashMap<String, String>) -> bool {
    let Some(new_id) = id_remap.get(id.as_str()) else {
        return false;
    };
    *id = new_id.clone();
    true
}

fn retain_reachable_tset_nodes(
    tset_nodes: &mut Vec<(String, Arc<TSetNode>)>,
    collect_roots: impl FnOnce(&mut Vec<String>),
) {
    if tset_nodes.is_empty() {
        return;
    }
    let mut stack = Vec::new();
    collect_roots(&mut stack);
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
        node.collect_nested_tset_ids(&mut stack);
    }
    tset_nodes.retain(|(id, _)| keep.contains(id.as_str()));
}
