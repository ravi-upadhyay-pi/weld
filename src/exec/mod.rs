pub mod builtin_ops;
pub mod local;
pub mod map_protocol;
pub mod staging;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use anyhow::bail;

use crate::cache::ActionCache;
use crate::cache::LayeredCache;
use crate::config::PlatformSpec;
use crate::exec::builtin_ops::execute_builtin_action;
use crate::exec::local::render_cmd_args;
use crate::exec::local::render_cmd_string;
use crate::exec::local::run_subprocess;
use crate::exec::staging::capture_outputs;
use crate::exec::staging::prepare_output_dirs;
use crate::exec::staging::stage_inputs;
use crate::fs_util::sha256_bytes;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::ConfiguredLabel;
use crate::model::Digest;
use crate::model::label::normalize_rel_path;

/// Inputs and context needed to execute one declared action.
pub struct ActionContext<'a> {
    pub owner: &'a ConfiguredLabel,
    pub action: &'a ActionSpec,
    pub inputs: &'a BTreeMap<ArtifactId, ArtifactValue>,
    pub exec_root: &'a Path,
    pub cache: &'a LayeredCache,
    pub platform: &'a PlatformSpec,
}

/// Boundary trait executing a declared action and returning its content-addressed result.
pub trait ActionExecutor: Send + Sync {
    fn execute(&self, ctx: &ActionContext<'_>) -> Result<ActionResultValue>;
}

/// Default local action executor supporting built-in in-process ops, `Run`, and action caching.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalExecutor;

impl ActionExecutor for LocalExecutor {
    fn execute(&self, ctx: &ActionContext<'_>) -> Result<ActionResultValue> {
        let action_digest = compute_action_digest(ctx.action, ctx.inputs, ctx.platform)?;
        let (local_only, allow_cache_upload) = match &ctx.action.kind {
            ActionKind::Run {
                local_only,
                allow_cache_upload,
                ..
            } => (*local_only, *allow_cache_upload),
            _ => (false, true),
        };
        if !local_only
            && let Some(cached) = ctx.cache.get_action_result(&Digest {
                sha256: action_digest.clone(),
                size_bytes: 0,
            })?
        {
            return Ok(cached);
        }
        let outputs = match &ctx.action.kind {
            ActionKind::Run { cmd, env, cwd, .. } => {
                stage_inputs(ctx.exec_root, ctx.inputs, ctx.cache)?;
                prepare_output_dirs(
                    ctx.exec_root,
                    ctx.owner,
                    ctx.action.idx,
                    &ctx.action.outputs,
                )?;
                let argv = render_cmd_args(cmd, ctx.exec_root)?;
                let mut env_map = BTreeMap::new();
                for (key, spec) in env {
                    env_map.insert(key.clone(), render_cmd_string(spec, ctx.exec_root)?);
                }
                let run_cwd = match cwd {
                    Some(id) => ctx
                        .exec_root
                        .join(normalize_rel_path(&id.canonical_rel_path())?),
                    None => ctx.exec_root.to_path_buf(),
                };
                let outcome = run_subprocess(ctx.exec_root, &argv, &env_map, &run_cwd)?;
                if outcome.exit_code != 0 {
                    let detail = if outcome.stderr.trim().is_empty() {
                        outcome.stdout.trim()
                    } else {
                        outcome.stderr.trim()
                    };
                    bail!(
                        "action '{}' ({}) failed (exit {}): {detail}",
                        ctx.action.category,
                        ctx.action.identifier,
                        outcome.exit_code
                    );
                }
                capture_outputs(
                    ctx.exec_root,
                    ctx.owner,
                    ctx.action.idx,
                    &ctx.action.outputs,
                    ctx.cache,
                )?
            }
            _ => {
                execute_builtin_action(ctx.owner, ctx.action, ctx.inputs, ctx.exec_root, ctx.cache)?
            }
        };
        let result = ActionResultValue {
            action_digest: action_digest.clone(),
            outputs,
        };
        if !local_only && allow_cache_upload {
            ctx.cache.put_action_result(
                &Digest {
                    sha256: action_digest,
                    size_bytes: 0,
                },
                &result,
            )?;
        }
        Ok(result)
    }
}

/// Computes a deterministic, host-path-free action digest covering kind, outputs, inputs, and platform.
/// Omits owner label and action index so identical actions reuse cache entries across targets.
pub fn compute_action_digest(
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    platform: &PlatformSpec,
) -> Result<String> {
    let input_summaries: BTreeMap<String, &ArtifactValue> = inputs
        .iter()
        .map(|(id, value)| (id.canonical_rel_path(), value))
        .collect();
    let payload = serde_json::json!({
        "kind": action.kind,
        "outputs": action.outputs,
        "inputs": input_summaries,
        "platform": platform,
    });
    Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
}

#[cfg(test)]
#[path = "../../tests/unit_exec.rs"]
mod tests;
