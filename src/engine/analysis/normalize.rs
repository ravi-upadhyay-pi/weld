use std::collections::BTreeMap;

use crate::model::ActionKind;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::ProviderValue;
use crate::model::TSet;
use crate::model::WriteContent;

/// Rewrites declared artifact `action_idx` fields strictly for artifacts owned by `current_owner`.
pub fn normalize_declared_action_indices(
    analysis: &mut AnalysisResult,
    current_owner: &ConfiguredLabel,
) {
    let mut owner_idx: BTreeMap<String, u32> = BTreeMap::new();
    for action in &analysis.actions {
        for output in &action.outputs {
            owner_idx.insert(output.short_path.clone(), action.idx);
        }
    }
    for dyn_spec in &analysis.dynamics {
        for (short_path, idx) in &dyn_spec.output_action_indices {
            owner_idx.insert(short_path.clone(), *idx);
        }
    }
    let rewrite = |id: &mut ArtifactId| rewrite_artifact_owner_idx(id, current_owner, &owner_idx);
    for fields in analysis.providers.0.values_mut() {
        for value in fields.values_mut() {
            rewrite_provider_artifacts(value, &rewrite);
        }
    }
    for map in &mut analysis.maps {
        for id in &mut map.inputs {
            rewrite(id);
        }
        for id in &mut map.fingerprint_covered_inputs {
            rewrite(id);
        }
        rewrite_cmd_artifacts(&mut map.discover_cmd, &rewrite);
        rewrite_cmd_artifacts(&mut map.run_cmd, &rewrite);
        for spec in map.env.values_mut() {
            rewrite_cmd_artifacts(spec, &rewrite);
        }
    }
    for dyn_spec in &mut analysis.dynamics {
        for id in &mut dyn_spec.inputs {
            rewrite(id);
        }
        for val in dyn_spec.captured_args.values_mut() {
            rewrite_provider_artifacts(val, &rewrite);
        }
    }
    for action in &mut analysis.actions {
        rewrite_action_artifacts(&mut action.kind, &rewrite);
    }
}

fn rewrite_action_artifacts(kind: &mut ActionKind, rewrite: &impl Fn(&mut ArtifactId)) {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => {
            rewrite_cmd_artifacts(cmd, rewrite);
            for spec in env.values_mut() {
                rewrite_cmd_artifacts(spec, rewrite);
            }
            if let Some(id) = cwd {
                rewrite(id);
            }
        }
        ActionKind::Write { content, .. } => {
            if let WriteContent::CmdArgs(spec) = content {
                rewrite_cmd_artifacts(spec, rewrite);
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

fn rewrite_cmd_artifacts(spec: &mut CmdArgsSpec, rewrite: &impl Fn(&mut ArtifactId)) {
    for part in &mut spec.parts {
        match part {
            CmdArgPart::Artifact(id) | CmdArgPart::Output(id) => rewrite(id),
            CmdArgPart::Nested(inner) => rewrite_cmd_artifacts(inner, rewrite),
            CmdArgPart::Literal(_) => {}
        }
    }
    for hidden in &mut spec.hidden {
        rewrite(hidden);
    }
}

fn rewrite_provider_artifacts(value: &mut ProviderValue, rewrite: &impl Fn(&mut ArtifactId)) {
    match value {
        ProviderValue::Artifact(id) => rewrite(id),
        ProviderValue::CmdArgs(spec) => rewrite_cmd_artifacts(spec, rewrite),
        ProviderValue::TSet(tset) => rewrite_tset_artifacts(tset, rewrite),
        ProviderValue::List(items) => {
            for item in items {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        ProviderValue::Dict(entries) | ProviderValue::Struct(entries) => {
            for item in entries.values_mut() {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        ProviderValue::Provider { fields, .. } => {
            for item in fields.values_mut() {
                rewrite_provider_artifacts(item, rewrite);
            }
        }
        _ => {}
    }
}

fn rewrite_tset_artifacts(tset: &mut TSet, rewrite: &impl Fn(&mut ArtifactId)) {
    for node in tset.nodes.values_mut() {
        if let Some(val) = node.value.as_deref_mut() {
            rewrite_provider_artifacts(val, rewrite);
        }
        for spec in node.args_projections.values_mut() {
            rewrite_cmd_artifacts(spec, rewrite);
        }
        for inputs in node.json_projection_inputs.values_mut() {
            for id in inputs {
                rewrite(id);
            }
        }
    }
}
