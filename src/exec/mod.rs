mod archive;
pub mod builtin_ops;
pub mod local;
pub mod map_protocol;
pub mod sandbox;
pub mod staging;

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Error;
use anyhow::Result;
use serde_json::Value as JsonValue;
use serde_json::json;

use crate::cache::CacheHitSource;
use crate::cache::LayeredCache;
use crate::config::PlatformSpec;
use crate::exec::builtin_ops::execute_builtin_action_with_tsets;
use crate::exec::local::render_cmd_args_with_tsets;
use crate::exec::local::render_cmd_string_with_tsets;
use crate::exec::local::run_subprocess_sandboxed;
use crate::exec::sandbox::SandboxContext;
use crate::exec::staging::capture_outputs;
use crate::exec::staging::prepare_output_dirs;
use crate::exec::staging::stage_inputs_with_writable_cwd;
use crate::fs_util::sha256_bytes;
use crate::model::ActionFailure;
use crate::model::ActionKind;
use crate::model::ActionResultValue;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::ArtifactValue;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::Digest;
use crate::model::SandboxMode;
use crate::model::TSet;
use crate::model::TSetNode;
use crate::model::TraversalOrder;
use crate::model::WriteContent;
use crate::model::canonical_output_prefix;
use crate::model::label::normalize_rel_path;

/// Inputs and context needed to execute one declared action.
pub struct ActionContext<'a> {
    pub owner: &'a ConfiguredLabel,
    pub action: &'a ActionSpec,
    pub inputs: &'a BTreeMap<ArtifactId, ArtifactValue>,
    pub exec_root: &'a Path,
    pub tmp_dir: &'a Path,
    pub cache: &'a LayeredCache,
    pub platform: &'a PlatformSpec,
    pub offline: bool,
    pub sandbox_mode: SandboxMode,
    pub workspace_roots: &'a [PathBuf],
}

/// Resolved local and remote action-cache policy for an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionCachePolicy {
    pub uses_local: bool,
    pub uses_remote: bool,
    pub allow_remote_upload: bool,
}

impl ActionCachePolicy {
    /// Derives action-cache flags from `kind`, folding `local_only` and `allow_cache_upload`.
    pub fn for_kind(kind: &ActionKind) -> Self {
        let (local_only, allow_cache_upload) = match kind {
            ActionKind::Run {
                local_only,
                allow_cache_upload,
                ..
            } => (*local_only, *allow_cache_upload),
            _ => (false, true),
        };
        Self {
            uses_local: kind.uses_local_action_cache() && !local_only,
            uses_remote: kind.uses_remote_action_cache() && !local_only,
            allow_remote_upload: allow_cache_upload,
        }
    }
}

/// Looks up a cached action result using the canonical local-or-remote cache policy.
pub fn lookup_cached_action(
    cache: &LayeredCache,
    digest: &Digest,
    owner: &ConfiguredLabel,
    outputs: &[DeclaredOutput],
    use_remote: bool,
) -> Result<Option<(ActionResultValue, CacheHitSource)>> {
    if use_remote {
        let owner_prefix = canonical_output_prefix(owner);
        let expected_short_paths: Vec<String> =
            outputs.iter().map(|out| out.short_path.clone()).collect();
        return cache.get_action_result_canonical(digest, &owner_prefix, &expected_short_paths);
    }
    Ok(cache
        .get_action_result_local_only(digest)?
        .map(|result| (result, CacheHitSource::Local)))
}

/// Stores an executed action result using canonical owner-prefix normalization.
pub fn store_cached_action(
    cache: &LayeredCache,
    digest: &Digest,
    owner: &ConfiguredLabel,
    result: &ActionResultValue,
    upload_remote: bool,
) -> Result<()> {
    let owner_prefix = canonical_output_prefix(owner);
    cache.put_action_result_canonical(digest, &owner_prefix, result, upload_remote)
}

/// Boundary trait executing a declared action and returning its content-addressed result.
pub trait ActionExecutor: Send + Sync {
    fn execute(&self, ctx: &ActionContext<'_>) -> Result<ActionResultValue>;
}

/// Default local action executor supporting built-in in-process ops, `Run`, and action caching.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalExecutor;

impl LocalExecutor {
    /// Executes an action directly without consulting or writing the action cache.
    pub fn execute_uncached(
        &self,
        ctx: &ActionContext<'_>,
        action_digest: String,
    ) -> Result<ActionResultValue> {
        self.execute_uncached_with_tsets(ctx, action_digest, &|_| None)
    }

    /// Executes an action directly, lazily expanding `TSetProjection` nodes via `resolve_tset`.
    pub fn execute_uncached_with_tsets(
        &self,
        ctx: &ActionContext<'_>,
        action_digest: String,
        resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
    ) -> Result<ActionResultValue> {
        let start = Instant::now();
        let outputs = match &ctx.action.kind {
            ActionKind::Run { cmd, env, cwd, .. } => {
                execute_run_action(ctx, cmd, env, cwd.as_ref(), resolve_tset)?
            }
            _ => execute_builtin_action_with_tsets(
                ctx.action,
                ctx.inputs,
                ctx.exec_root,
                ctx.cache,
                ctx.offline,
                resolve_tset,
            )?,
        };
        Ok(ActionResultValue {
            action_digest,
            outputs,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }
}

impl ActionExecutor for LocalExecutor {
    /// Executes an action through the canonical action cache without resolving `TSetProjection` nodes.
    /// Callers with transitive sets must use `compute_action_digest_with_tsets` and `execute_uncached_with_tsets`.
    fn execute(&self, ctx: &ActionContext<'_>) -> Result<ActionResultValue> {
        let action_digest = compute_action_digest(ctx.action, ctx.inputs, ctx.platform)?;
        let policy = ActionCachePolicy::for_kind(&ctx.action.kind);
        if !policy.uses_local {
            return self.execute_uncached(ctx, action_digest);
        }
        let digest_obj = Digest {
            sha256: action_digest.clone(),
            size_bytes: 0,
        };
        if let Some((hit, _source)) = lookup_cached_action(
            ctx.cache,
            &digest_obj,
            ctx.owner,
            &ctx.action.outputs,
            policy.uses_remote,
        )? {
            return Ok(hit);
        }
        let result = self.execute_uncached(ctx, action_digest)?;
        store_cached_action(
            ctx.cache,
            &digest_obj,
            ctx.owner,
            &result,
            policy.uses_remote && policy.allow_remote_upload,
        )?;
        Ok(result)
    }
}

/// Computes a deterministic, host-path-free action digest covering canonicalized kind, outputs,
/// inputs, and platform so identical actions reuse cache entries across targets and cache flags.
pub fn compute_action_digest(
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    platform: &PlatformSpec,
) -> Result<String> {
    compute_action_digest_with_tsets(action, inputs, platform, &|_| None)
}

/// Computes a deterministic action digest, lazily expanding `TSetProjection` nodes via `resolve_tset`.
pub fn compute_action_digest_with_tsets(
    action: &ActionSpec,
    inputs: &BTreeMap<ArtifactId, ArtifactValue>,
    platform: &PlatformSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<String> {
    let input_summaries: BTreeMap<String, JsonValue> = inputs
        .iter()
        .map(|(id, value)| (id.canonical_rel_path(), value.digest_summary()))
        .collect();
    let payload = json!({
        "kind": canonical_action_kind(&action.kind, resolve_tset),
        "outputs": action.outputs,
        "inputs": input_summaries,
        "platform": platform,
    });
    Ok(sha256_bytes(&serde_json::to_vec(&payload)?))
}

/// Serializes `spec` canonically for action and test digests, expanding `TSetProjection` nodes.
pub(crate) fn canonical_cmd_args(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> JsonValue {
    let parts: Vec<JsonValue> = spec
        .parts
        .iter()
        .map(|part| match part {
            CmdArgPart::Literal(text) => json!({ "kind": "literal", "val": text }),
            CmdArgPart::Artifact(id) => {
                json!({ "kind": "artifact", "val": id.canonical_rel_path() })
            }
            CmdArgPart::Output(id) => json!({ "kind": "output", "val": id.canonical_rel_path() }),
            CmdArgPart::Nested(inner) => {
                json!({ "kind": "nested", "val": canonical_cmd_args(inner, resolve_tset) })
            }
            CmdArgPart::TSetProjection {
                root_id,
                name,
                order,
            } => canonical_tset_projection(root_id, name, *order, resolve_tset),
        })
        .collect();
    let hidden_projections: Vec<JsonValue> = spec
        .hidden_projections
        .iter()
        .map(|proj| canonical_tset_projection(&proj.root_id, &proj.name, proj.order, resolve_tset))
        .collect();
    let mut payload = json!({
        "parts": parts,
        "hidden": spec.hidden.iter().map(ArtifactId::canonical_rel_path).collect::<Vec<_>>(),
        "delimiter": spec.delimiter,
        "format": spec.format,
        "prepend": spec.prepend,
        "relative_to": spec.relative_to,
        "absolute_suffix": spec.absolute_suffix,
        "absolute": spec.absolute,
    });
    if !hidden_projections.is_empty() {
        payload["hidden_projections"] = JsonValue::Array(hidden_projections);
    }
    payload
}

/// Serializes a command environment map canonically for action and test digests.
pub(crate) fn canonical_cmd_env<'a>(
    env: &'a BTreeMap<String, CmdArgsSpec>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> BTreeMap<&'a str, JsonValue> {
    env.iter()
        .map(|(key, spec)| (key.as_str(), canonical_cmd_args(spec, resolve_tset)))
        .collect()
}

fn execute_run_action(
    ctx: &ActionContext<'_>,
    cmd: &CmdArgsSpec,
    env: &BTreeMap<String, CmdArgsSpec>,
    cwd: Option<&ArtifactId>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> Result<BTreeMap<String, ArtifactValue>> {
    let argv = render_cmd_args_with_tsets(cmd, ctx.exec_root, resolve_tset)?;
    let mut env_map = BTreeMap::new();
    for (key, spec) in env {
        env_map.insert(
            key.clone(),
            render_cmd_string_with_tsets(spec, ctx.exec_root, resolve_tset)?,
        );
    }
    let run_cwd = match cwd {
        Some(id) => ctx
            .exec_root
            .join(normalize_rel_path(&id.canonical_rel_path())?),
        None => ctx.exec_root.to_path_buf(),
    };
    stage_inputs_with_writable_cwd(ctx.exec_root, ctx.inputs, ctx.cache, cwd)?;
    prepare_output_dirs(ctx.exec_root, ctx.owner, &ctx.action.outputs)?;
    let sandbox = SandboxContext {
        mode: ctx.sandbox_mode,
        trees_root: Some(ctx.cache.local().trees_root()),
        cas_dir: Some(ctx.cache.local().cas_dir()),
        workspace_roots: ctx.workspace_roots,
    };
    let outcome = run_subprocess_sandboxed(
        ctx.exec_root,
        ctx.tmp_dir,
        &argv,
        &env_map,
        &run_cwd,
        Some(&sandbox),
    )?;
    if outcome.exit_code != 0 {
        return Err(Error::new(ActionFailure {
            target: ctx.owner.target.canonical(),
            category: ctx.action.category.clone(),
            identifier: ctx.action.identifier.clone(),
            command: argv,
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            duration_ms: outcome.duration_ms,
        }));
    }
    capture_outputs(ctx.exec_root, ctx.owner, &ctx.action.outputs, ctx.cache)
}

fn canonical_action_kind(
    kind: &ActionKind,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> JsonValue {
    match kind {
        ActionKind::Run { cmd, env, cwd, .. } => json!({
            "kind": "run",
            "cmd": canonical_cmd_args(cmd, resolve_tset),
            "env": canonical_cmd_env(env, resolve_tset),
            "cwd": cwd.as_ref().map(ArtifactId::canonical_rel_path),
        }),
        ActionKind::Write {
            output_idx,
            content,
            executable,
            with_inputs,
        } => {
            let content_canon = match content {
                WriteContent::Text(raw) => json!({ "kind": "text", "val": raw }),
                WriteContent::CmdArgs(spec) => {
                    json!({ "kind": "cmd_args", "val": canonical_cmd_args(spec, resolve_tset) })
                }
            };
            json!({
                "kind": "write",
                "output_idx": output_idx,
                "content": content_canon,
                "executable": executable,
                "with_inputs": with_inputs,
            })
        }
        ActionKind::WriteJson {
            output_idx,
            value,
            inputs,
            pretty,
        } => json!({
            "kind": "write_json",
            "output_idx": output_idx,
            "value": value,
            "inputs": inputs.iter().map(ArtifactId::canonical_rel_path).collect::<Vec<_>>(),
            "pretty": pretty,
        }),
        ActionKind::CopyFile { src, output_idx } => json!({
            "kind": "copy_file",
            "src": src.canonical_rel_path(),
            "output_idx": output_idx,
        }),
        ActionKind::SymlinkedDir {
            entries,
            output_idx,
        } => json!({
            "kind": "symlinked_dir",
            "entries": canonical_artifact_map(entries),
            "output_idx": output_idx,
        }),
        ActionKind::CopiedDir {
            entries,
            output_idx,
        } => json!({
            "kind": "copied_dir",
            "entries": canonical_artifact_map(entries),
            "output_idx": output_idx,
        }),
        ActionKind::FilteredDir {
            src_dir,
            subdir,
            include,
            exclude,
            output_idx,
        } => json!({
            "kind": "filtered_dir",
            "src_dir": src_dir.canonical_rel_path(),
            "subdir": subdir,
            "include": include,
            "exclude": exclude,
            "output_idx": output_idx,
        }),
        ActionKind::MergedDir {
            dirs,
            exclude,
            output_idx,
        } => json!({
            "kind": "merged_dir",
            "dirs": dirs.iter().map(ArtifactId::canonical_rel_path).collect::<Vec<_>>(),
            "exclude": exclude,
            "output_idx": output_idx,
        }),
        ActionKind::DownloadFile {
            urls,
            sha256,
            size_bytes,
            executable,
            output_idx,
        } => json!({
            "kind": "download_file",
            "urls": urls,
            "sha256": sha256,
            "size_bytes": size_bytes,
            "executable": executable,
            "output_idx": output_idx,
        }),
        ActionKind::ExtractArchive {
            archive,
            strip_prefix,
            format,
            output_idx,
        } => json!({
            "kind": "extract_archive",
            "archive": archive.canonical_rel_path(),
            "strip_prefix": strip_prefix,
            "format": format,
            "output_idx": output_idx,
        }),
    }
}

fn canonical_artifact_map(entries: &BTreeMap<String, ArtifactId>) -> BTreeMap<&str, String> {
    entries
        .iter()
        .map(|(name, id)| (name.as_str(), id.canonical_rel_path()))
        .collect()
}

fn canonical_tset_projection(
    root_id: &str,
    name: &str,
    order: TraversalOrder,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> JsonValue {
    let expanded: Vec<JsonValue> = TSet {
        root_id: root_id.to_string(),
    }
    .traverse(order, resolve_tset)
    .into_iter()
    .filter_map(|(_, node)| {
        node.args_projections
            .get(name)
            .map(|proj| canonical_cmd_args(proj, resolve_tset))
    })
    .collect();
    json!({ "kind": "tset_projection", "val": expanded })
}

#[cfg(test)]
#[path = "../../tests/unit_exec.rs"]
mod tests;
