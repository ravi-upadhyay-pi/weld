use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use starlark::any::ProvidesStaticType;
use starlark::environment::FrozenModule;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::DynamicSpec;
use crate::model::MapSpec;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::TSetNode;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::builtins::unpack_string_list;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::starlark_to_provider_value;
use crate::starlark::conv_cmd_json::collect_cmd_host_paths_with_tsets;
use crate::starlark::conv_cmd_json::collect_cmd_outputs;
use crate::starlark::conv_cmd_json::is_host_env_tracked;
use crate::starlark::conv_cmd_json::starlark_to_json;
use crate::starlark::conv_cmd_json::try_for_each_projected_spec;
use crate::starlark::conv_cmd_json::value_to_cmd_args_spec;
use crate::starlark::eval::CALLBACK_SLOT_PREFIX;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::impl_simple_alloc;
use crate::starlark::providers::TSetType;
use crate::starlark::providers::TSetValue;
use crate::starlark::providers::build_tset_node;

/// Mutable action accumulator attached to `StarlarkAnalysisCtx` during rule or dynamic analysis.
#[derive(Debug)]
pub struct AnalysisCollector {
    pub owner: ConfiguredLabel,
    pub rule_id: RuleId,
    pub bzl_module: Option<FrozenModule>,
    pub actions: Mutex<Vec<ActionSpec>>,
    pub maps: Mutex<Vec<MapSpec>>,
    pub dynamics: Mutex<Vec<DynamicSpec>>,
    pub host_files: Mutex<Vec<String>>,
    pub bound_outputs: Mutex<BTreeSet<String>>,
    pub next_action_idx: Mutex<u32>,
    pub next_dynamic_idx: Mutex<u32>,
    is_dynamic: bool,
}

/// Starlark `ctx.actions` namespace registering build actions, tsets, maps, and dynamics.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkActions {
    pub collector: Arc<AnalysisCollector>,
}

impl AnalysisCollector {
    /// Creates an empty collector for `owner` executing `rule_id`.
    pub fn new(owner: ConfiguredLabel, rule_id: RuleId, bzl_module: Option<FrozenModule>) -> Self {
        Self {
            owner,
            rule_id,
            bzl_module,
            actions: Mutex::new(Vec::new()),
            maps: Mutex::new(Vec::new()),
            dynamics: Mutex::new(Vec::new()),
            host_files: Mutex::new(Vec::new()),
            bound_outputs: Mutex::new(BTreeSet::new()),
            next_action_idx: Mutex::new(0),
            next_dynamic_idx: Mutex::new(0),
            is_dynamic: false,
        }
    }

    /// Creates a collector for a `dynamic_output` callback starting past static action indices.
    pub fn for_dynamic(
        owner: ConfiguredLabel,
        rule_id: RuleId,
        bzl_module: Option<FrozenModule>,
        next_action_idx: u32,
    ) -> Self {
        Self {
            next_action_idx: Mutex::new(next_action_idx),
            is_dynamic: true,
            ..Self::new(owner, rule_id, bzl_module)
        }
    }

    /// Records a host executable or file path referenced by an action.
    pub fn record_host_file(&self, path: &str) {
        let mut files = self.host_files.lock();
        if !files.iter().any(|existing| existing == path) {
            files.push(path.to_string());
        }
    }

    fn declare_output(&self, short_path: &str, is_dir: bool) -> Result<ArtifactId> {
        let norm = normalize_rel_path(short_path)?;
        let mut next = self.next_action_idx.lock();
        let action_idx = *next;
        *next += 1;
        Ok(ArtifactId::Declared {
            owner: self.owner.clone(),
            action_idx,
            short_path: norm,
            is_dir,
        })
    }

    fn claim_outputs(&self, outputs: &[DeclaredOutput]) -> Result<()> {
        let mut bound = self.bound_outputs.lock();
        for output in outputs {
            if !bound.insert(output.short_path.clone()) {
                bail!(
                    "declared output '{}' is already bound by another action on '{}'",
                    output.short_path,
                    self.owner.target.canonical()
                );
            }
        }
        Ok(())
    }

    fn push_action(
        &self,
        category: String,
        identifier: String,
        outputs: Vec<DeclaredOutput>,
        kind: ActionKind,
        explicit_idx: Option<u32>,
    ) -> Result<()> {
        self.claim_outputs(&outputs)?;
        let idx = explicit_idx.unwrap_or_else(|| {
            let mut next = self.next_action_idx.lock();
            let current = *next;
            *next += 1;
            current
        });
        self.actions.lock().push(ActionSpec {
            idx,
            category,
            identifier,
            outputs,
            kind,
        });
        Ok(())
    }
}

impl Display for StarlarkActions {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("actions")
    }
}

#[starlark_value(type = "actions")]
impl<'v> StarlarkValue<'v> for StarlarkActions {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("actions", actions_methods);
        Some(RES.methods())
    }
}

impl_simple_alloc!(StarlarkActions);

#[starlark_module]
fn actions_methods(builder: &mut MethodsBuilder) {
    fn declare_output<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = false)] dir: bool,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let id = actions
            .collector
            .declare_output(name, dir)
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(id)))
    }

    fn write<'v>(
        this: Value<'v>,
        output: Value<'v>,
        content: Value<'v>,
        #[starlark(default = false)] is_executable: bool,
        #[starlark(default = false)] with_inputs: bool,
        #[starlark(default = false)] allow_args: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let extra = require_eval_extra(eval)?;
        let write_content = if let Some(text) = content.unpack_str() {
            WriteContent::Text(text.to_string())
        } else if allow_args
            || with_inputs
            || content.downcast_ref::<CmdArgsValue>().is_some()
            || ListRef::from_value(content).is_some()
        {
            let spec = value_to_cmd_args_spec(content).map_err(starlark::Error::new_other)?;
            if spec_uses_absolute(&spec, &|id| extra.resolve_tset_node(id)) {
                return Err(starlark::Error::new_other(anyhow!(
                    "actions.write disallows cmd_args(absolute = True)"
                )));
            }
            WriteContent::CmdArgs(spec)
        } else {
            return Err(starlark::Error::new_other(anyhow!(
                "actions.write expects str (or cmd_args with allow_args=True)"
            )));
        };
        push_single_output_action(
            this,
            output,
            false,
            "write",
            ActionKind::Write {
                output_idx: 0,
                content: write_content,
                executable: is_executable,
                with_inputs,
            },
            eval.heap(),
        )
    }

    fn write_json<'v>(
        this: Value<'v>,
        output: Value<'v>,
        value: Value<'v>,
        #[starlark(default = false)] with_inputs: bool,
        #[starlark(default = false)] pretty: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let extra = require_eval_extra(eval)?;
        let mut inputs = Vec::new();
        let encoded = starlark_to_json(value, with_inputs.then_some(&mut inputs), &|id| {
            extra.resolve_tset_node(id)
        })
        .map_err(starlark::Error::new_other)?;
        let rendered = if pretty {
            serde_json::to_string_pretty(&encoded)
        } else {
            serde_json::to_string(&encoded)
        }
        .map_err(starlark::Error::new_other)?;
        push_single_output_action(
            this,
            output,
            false,
            "write_json",
            ActionKind::WriteJson {
                output_idx: 0,
                value: rendered,
                inputs,
                pretty,
            },
            eval.heap(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run<'v>(
        this: Value<'v>,
        cmd: Value<'v>,
        #[starlark(default = NoneOr::None)] env: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] category: NoneOr<String>,
        #[starlark(default = NoneOr::None)] identifier: NoneOr<String>,
        #[starlark(default = NoneOr::None)] cwd: NoneOr<Value<'v>>,
        #[starlark(default = false)] local_only: bool,
        #[starlark(default = true)] allow_cache_upload: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let extra = require_eval_extra(eval)?;
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let cmd_spec = value_to_cmd_args_spec(cmd).map_err(starlark::Error::new_other)?;
        let env_map =
            unpack_env_specs(env, "actions.run env").map_err(starlark::Error::new_other)?;
        let mut raw_outputs = Vec::new();
        collect_cmd_outputs(&cmd_spec, &mut raw_outputs);
        for spec in env_map.values() {
            collect_cmd_outputs(spec, &mut raw_outputs);
        }
        let mut outputs = Vec::new();
        let mut seen = BTreeSet::new();
        let mut action_idx = None;
        for out in raw_outputs {
            let (declared, idx) = declared_output_and_idx(&out, &actions.collector.owner)
                .map_err(starlark::Error::new_other)?;
            if seen.insert(declared.short_path.clone()) {
                if action_idx.is_none() {
                    action_idx = Some(idx);
                }
                outputs.push(declared);
            }
        }
        let cwd_id = cwd
            .into_option()
            .map(|val| require_artifact(val, "actions.run cwd"))
            .transpose()
            .map_err(starlark::Error::new_other)?;
        let resolve_tset = |id: &str| extra.resolve_tset_node(id);
        record_cmd_host_tools(&actions.collector, &cmd_spec, &resolve_tset);
        record_env_host_tools(&actions.collector, &env_map, &resolve_tset);
        actions
            .collector
            .push_action(
                category.into_option().unwrap_or_else(|| "run".to_string()),
                identifier.into_option().unwrap_or_default(),
                outputs,
                ActionKind::Run {
                    cmd: cmd_spec,
                    env: env_map,
                    cwd: cwd_id,
                    local_only,
                    allow_cache_upload,
                },
                action_idx,
            )
            .map_err(starlark::Error::new_other)?;
        Ok(NoneType)
    }

    fn copy_file<'v>(
        this: Value<'v>,
        output: Value<'v>,
        src: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let src_id = require_artifact(src, "copy_file src").map_err(starlark::Error::new_other)?;
        push_single_output_action(
            this,
            output,
            false,
            "copy_file",
            ActionKind::CopyFile {
                src: src_id,
                output_idx: 0,
            },
            heap,
        )
    }

    fn symlinked_dir<'v>(
        this: Value<'v>,
        output: Value<'v>,
        srcs: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        register_dir_action(this, output, srcs, true, heap)
    }

    fn copied_dir<'v>(
        this: Value<'v>,
        output: Value<'v>,
        srcs: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        register_dir_action(this, output, srcs, false, heap)
    }

    fn filtered_dir<'v>(
        this: Value<'v>,
        output: Value<'v>,
        src_dir: Value<'v>,
        #[starlark(default = "")] subdir: &str,
        #[starlark(default = NoneOr::None)] include: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] exclude: NoneOr<Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let src_id = require_artifact(src_dir, "filtered_dir src_dir")
            .map_err(starlark::Error::new_other)?;
        let kind = ActionKind::FilteredDir {
            src_dir: src_id,
            subdir: subdir.to_string(),
            include: unpack_string_list(include, "filtered_dir include")
                .map_err(starlark::Error::new_other)?,
            exclude: unpack_string_list(exclude, "filtered_dir exclude")
                .map_err(starlark::Error::new_other)?,
            output_idx: 0,
        };
        push_single_output_action(this, output, true, "filtered_dir", kind, heap)
    }

    fn merged_dir<'v>(
        this: Value<'v>,
        output: Value<'v>,
        dirs: Value<'v>,
        #[starlark(default = NoneOr::None)] exclude: NoneOr<Value<'v>>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let dir_ids = unpack_artifact_list(NoneOr::Other(dirs), "merged_dir dirs")
            .map_err(starlark::Error::new_other)?;
        let kind = ActionKind::MergedDir {
            dirs: dir_ids,
            exclude: unpack_string_list(exclude, "merged_dir exclude")
                .map_err(starlark::Error::new_other)?,
            output_idx: 0,
        };
        push_single_output_action(this, output, true, "merged_dir", kind, heap)
    }

    #[allow(clippy::too_many_arguments)]
    fn download_file<'v>(
        this: Value<'v>,
        output: Value<'v>,
        #[starlark(default = NoneOr::None)] url: NoneOr<String>,
        #[starlark(default = NoneOr::None)] urls: NoneOr<Value<'v>>,
        #[starlark(default = "")] sha256: &str,
        #[starlark(default = NoneOr::None)] size_bytes: NoneOr<i64>,
        #[starlark(default = false)] is_executable: bool,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let mut all_urls =
            unpack_string_list(urls, "download_file urls").map_err(starlark::Error::new_other)?;
        if let Some(single) = url.into_option() {
            all_urls.insert(0, single);
        }
        if all_urls.is_empty() {
            return Err(starlark::Error::new_other(anyhow!(
                "download_file requires at least one url"
            )));
        }
        let parsed_size_bytes = size_bytes
            .into_option()
            .map(|n| {
                u64::try_from(n).map_err(|_| {
                    starlark::Error::new_other(anyhow!(
                        "download_file size_bytes cannot be negative"
                    ))
                })
            })
            .transpose()?;
        let kind = ActionKind::DownloadFile {
            urls: all_urls,
            sha256: sha256.to_string(),
            size_bytes: parsed_size_bytes,
            executable: is_executable,
            output_idx: 0,
        };
        push_single_output_action(this, output, false, "download_file", kind, heap)
    }

    fn extract_archive<'v>(
        this: Value<'v>,
        output: Value<'v>,
        archive: Value<'v>,
        #[starlark(default = "")] strip_prefix: &str,
        #[starlark(default = NoneOr::None)] format: NoneOr<String>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let archive_id = require_artifact(archive, "extract_archive archive")
            .map_err(starlark::Error::new_other)?;
        let kind = ActionKind::ExtractArchive {
            archive: archive_id,
            strip_prefix: strip_prefix.to_string(),
            format: format.into_option(),
            output_idx: 0,
        };
        push_single_output_action(this, output, true, "extract_archive", kind, heap)
    }

    fn tset<'v>(
        #[starlark(this)] _this: Value<'v>,
        tset_type: Value<'v>,
        #[starlark(default = NoneOr::None)] value: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] children: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let spec = tset_type.downcast_ref::<TSetType>().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("actions.tset expects a transitive_set type"))
        })?;
        let member_vals = match children {
            NoneOr::None => Vec::new(),
            NoneOr::Other(raw) => ListRef::from_value(raw)
                .ok_or_else(|| starlark::Error::new_other(anyhow!("tset children must be a list")))?
                .iter()
                .collect(),
        };
        let tset = build_tset_node(spec, value.into_option(), member_vals, eval)
            .map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(TSetValue::new(tset)))
    }

    #[allow(clippy::too_many_arguments)]
    fn map<'v>(
        this: Value<'v>,
        name: &str,
        discover: Value<'v>,
        run: Value<'v>,
        #[starlark(default = NoneOr::None)] env: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] inputs: NoneOr<Value<'v>>,
        #[starlark(default = NoneOr::None)] fingerprint_covered_inputs: NoneOr<Value<'v>>,
        #[starlark(default = true)] batch: bool,
        #[starlark(default = 0)] max_batch_size: i64,
        #[starlark(default = false)] is_test: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let extra = require_eval_extra(eval)?;
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        if actions.collector.is_dynamic {
            return Err(starlark::Error::new_other(anyhow!(
                "actions.map cannot be called inside dynamic_output"
            )));
        }
        let parsed_max_batch_size = usize::try_from(max_batch_size).map_err(|_| {
            starlark::Error::new_other(anyhow!("actions.map max_batch_size cannot be negative"))
        })?;
        let discover_cmd = value_to_cmd_args_spec(discover).map_err(starlark::Error::new_other)?;
        let run_cmd = value_to_cmd_args_spec(run).map_err(starlark::Error::new_other)?;
        let env_map =
            unpack_env_specs(env, "actions.map env").map_err(starlark::Error::new_other)?;
        let resolve_tset = |id: &str| extra.resolve_tset_node(id);
        record_cmd_host_tools(&actions.collector, &discover_cmd, &resolve_tset);
        record_cmd_host_tools(&actions.collector, &run_cmd, &resolve_tset);
        record_env_host_tools(&actions.collector, &env_map, &resolve_tset);
        actions.collector.maps.lock().push(MapSpec {
            map_name: name.to_string(),
            discover_cmd,
            run_cmd,
            env: env_map,
            inputs: unpack_artifact_list(inputs, "actions.map inputs")
                .map_err(starlark::Error::new_other)?,
            fingerprint_covered_inputs: unpack_artifact_list(
                fingerprint_covered_inputs,
                "actions.map fingerprint_covered_inputs",
            )
            .map_err(starlark::Error::new_other)?,
            batch,
            max_batch_size: parsed_max_batch_size,
            is_test,
        });
        Ok(NoneType)
    }

    fn dynamic_output<'v>(
        this: Value<'v>,
        #[starlark(require = named)] dynamic: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] inputs: NoneOr<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] outputs: NoneOr<Value<'v>>,
        #[starlark(require = named)] f: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] args: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        if actions.collector.is_dynamic {
            return Err(starlark::Error::new_other(anyhow!(
                "actions.dynamic_output cannot be called inside dynamic_output"
            )));
        }
        let mut dyn_inputs = unpack_artifact_list(NoneOr::Other(dynamic), "dynamic_output dynamic")
            .map_err(starlark::Error::new_other)?;
        dyn_inputs.extend(
            unpack_artifact_list(inputs, "dynamic_output inputs")
                .map_err(starlark::Error::new_other)?,
        );
        let out_artifacts = unpack_artifact_list(outputs, "dynamic_output outputs")
            .map_err(starlark::Error::new_other)?;
        let mut declared_outputs = Vec::with_capacity(out_artifacts.len());
        let mut output_action_indices = BTreeMap::new();
        for id in out_artifacts {
            let (declared, action_idx) = declared_output_and_idx(&id, &actions.collector.owner)
                .map_err(starlark::Error::new_other)?;
            output_action_indices.insert(declared.short_path.clone(), action_idx);
            declared_outputs.push(declared);
        }
        actions
            .collector
            .claim_outputs(&declared_outputs)
            .map_err(starlark::Error::new_other)?;
        let (callback_repo, callback_bzl_path, callback_id) =
            resolve_callback_target(&actions.collector, f, eval)
                .map_err(starlark::Error::new_other)?;
        let mut captured_args = BTreeMap::new();
        if let NoneOr::Other(raw_args) = args {
            let dict = DictRef::from_value(raw_args).ok_or_else(|| {
                starlark::Error::new_other(anyhow!("dynamic_output args must be dict"))
            })?;
            for (k, v) in dict.iter() {
                let key = k.unpack_str().ok_or_else(|| {
                    starlark::Error::new_other(anyhow!("args key must be string"))
                })?;
                captured_args.insert(
                    key.to_string(),
                    starlark_to_provider_value(v).map_err(starlark::Error::new_other)?,
                );
            }
        }
        let mut next_dyn = actions.collector.next_dynamic_idx.lock();
        let dynamic_idx = *next_dyn;
        *next_dyn += 1;
        drop(next_dyn);
        actions.collector.dynamics.lock().push(DynamicSpec {
            dynamic_idx,
            inputs: dyn_inputs,
            outputs: declared_outputs,
            output_action_indices,
            callback_id,
            bzl_path: callback_bzl_path,
            repo: callback_repo,
            captured_args,
        });
        Ok(NoneType)
    }
}

fn push_single_output_action<'v>(
    this: Value<'v>,
    output: Value<'v>,
    is_dir: bool,
    category: &str,
    kind: ActionKind,
    heap: Heap<'v>,
) -> starlark::Result<Value<'v>> {
    let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
    let (out_id, declared, action_idx) = resolve_single_output(&actions.collector, output, is_dir)
        .map_err(starlark::Error::new_other)?;
    actions
        .collector
        .push_action(
            category.to_string(),
            declared.short_path.clone(),
            vec![declared],
            kind,
            Some(action_idx),
        )
        .map_err(starlark::Error::new_other)?;
    Ok(heap.alloc(StarlarkArtifact::new(out_id)))
}

fn register_dir_action<'v>(
    this: Value<'v>,
    output: Value<'v>,
    srcs: Value<'v>,
    symlinked: bool,
    heap: Heap<'v>,
) -> starlark::Result<Value<'v>> {
    let dict = DictRef::from_value(srcs)
        .ok_or_else(|| starlark::Error::new_other(anyhow!("dir entries must be a dict")))?;
    let mut entries = BTreeMap::new();
    for (k, v) in dict.iter() {
        let rel = k
            .unpack_str()
            .ok_or_else(|| starlark::Error::new_other(anyhow!("dir entry key must be string")))?;
        let norm = normalize_rel_path(rel).map_err(starlark::Error::new_other)?;
        entries.insert(
            norm,
            require_artifact(v, "dir entry").map_err(starlark::Error::new_other)?,
        );
    }
    let (category, kind) = if symlinked {
        (
            "symlinked_dir",
            ActionKind::SymlinkedDir {
                entries,
                output_idx: 0,
            },
        )
    } else {
        (
            "copied_dir",
            ActionKind::CopiedDir {
                entries,
                output_idx: 0,
            },
        )
    };
    push_single_output_action(this, output, true, category, kind, heap)
}

fn resolve_callback_target<'v>(
    collector: &AnalysisCollector,
    func: Value<'v>,
    eval: &Evaluator<'v, '_, '_>,
) -> Result<(RepoId, String, String)> {
    if let Some(module) = &collector.bzl_module {
        for name in module.names() {
            let text = name.as_str();
            if text.starts_with(CALLBACK_SLOT_PREFIX) {
                continue;
            }
            if let Ok((owned, _)) = module.get_any_visibility(text)
                && owned.value().ptr_eq(func)
            {
                return Ok((
                    collector.rule_id.repo.clone(),
                    collector.rule_id.bzl_path.clone(),
                    text.to_string(),
                ));
            }
        }
    }
    if let Ok(extra) = require_eval_extra(eval)
        && let Some(found) =
            extra
                .host
                .resolve_callback(&collector.rule_id.repo, &collector.rule_id.bzl_path, func)
    {
        return Ok(found);
    }
    bail!(
        "dynamic_output callback '{}' must be a top-level function exported by '{}' or a loaded .bzl module",
        func.to_str(),
        collector.rule_id.bzl_path
    )
}

fn spec_uses_absolute(
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) -> bool {
    if spec.absolute {
        return true;
    }
    spec.parts.iter().any(|part| match part {
        CmdArgPart::Nested(inner) => spec_uses_absolute(inner, resolve_tset),
        CmdArgPart::TSetProjection {
            root_id,
            name,
            order,
        } => try_for_each_projected_spec(root_id, name, *order, resolve_tset, |proj| {
            if spec_uses_absolute(proj, resolve_tset) {
                bail!("uses absolute");
            }
            Ok(())
        })
        .is_err(),
        _ => false,
    })
}

fn unpack_env_specs(
    value: NoneOr<Value<'_>>,
    context: &str,
) -> Result<BTreeMap<String, CmdArgsSpec>> {
    let mut env_map = BTreeMap::new();
    let NoneOr::Other(raw) = value else {
        return Ok(env_map);
    };
    let dict = DictRef::from_value(raw).ok_or_else(|| anyhow!("{context} must be dict"))?;
    for (k, v) in dict.iter() {
        let key = k
            .unpack_str()
            .ok_or_else(|| anyhow!("{context} key must be string"))?;
        env_map.insert(key.to_string(), value_to_cmd_args_spec(v)?);
    }
    Ok(env_map)
}

fn resolve_single_output(
    collector: &AnalysisCollector,
    output: Value<'_>,
    is_dir: bool,
) -> Result<(ArtifactId, DeclaredOutput, u32)> {
    let out_id = if let Some(art) = output.downcast_ref::<StarlarkArtifact>() {
        art.id.clone()
    } else if let Some(path) = output.unpack_str() {
        collector.declare_output(path, is_dir)?
    } else {
        bail!(
            "output expects string or artifact, got '{}'",
            output.get_type()
        );
    };
    let (declared, action_idx) = declared_output_and_idx(&out_id, &collector.owner)?;
    if declared.is_dir != is_dir {
        bail!(
            "output artifact '{}' declared with dir={}, expected dir={is_dir}",
            declared.short_path,
            declared.is_dir
        );
    }
    Ok((out_id, declared, action_idx))
}

fn declared_output_and_idx(
    id: &ArtifactId,
    expected_owner: &ConfiguredLabel,
) -> Result<(DeclaredOutput, u32)> {
    match id {
        ArtifactId::Declared {
            owner,
            action_idx,
            short_path,
            is_dir,
        } => {
            if owner != expected_owner {
                bail!(
                    "cannot bind output artifact '{}' owned by '{}' on target '{}'",
                    short_path,
                    owner.target.canonical(),
                    expected_owner.target.canonical()
                );
            }
            Ok((
                DeclaredOutput {
                    short_path: short_path.clone(),
                    is_dir: *is_dir,
                },
                *action_idx,
            ))
        }
        _ => bail!(
            "expected declared output artifact, got '{}'",
            id.canonical_rel_path()
        ),
    }
}

fn require_artifact(value: Value<'_>, context: &str) -> Result<ArtifactId> {
    value
        .downcast_ref::<StarlarkArtifact>()
        .map(|art| art.id.clone())
        .ok_or_else(|| anyhow!("{context} expects an artifact, got '{}'", value.get_type()))
}

fn unpack_artifact_list(value: NoneOr<Value<'_>>, context: &str) -> Result<Vec<ArtifactId>> {
    let NoneOr::Other(raw) = value else {
        return Ok(Vec::new());
    };
    let list = ListRef::from_value(raw).ok_or_else(|| anyhow!("{context} expects a list"))?;
    list.iter()
        .map(|item| require_artifact(item, context))
        .collect()
}

fn record_env_host_tools(
    collector: &AnalysisCollector,
    env_map: &BTreeMap<String, CmdArgsSpec>,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) {
    for (env_key, spec) in env_map {
        if is_host_env_tracked(env_key) {
            record_cmd_host_tools(collector, spec, resolve_tset);
        }
    }
}

fn record_cmd_host_tools(
    collector: &AnalysisCollector,
    spec: &CmdArgsSpec,
    resolve_tset: &impl Fn(&str) -> Option<Arc<TSetNode>>,
) {
    let mut paths = Vec::new();
    collect_cmd_host_paths_with_tsets(spec, resolve_tset, &mut paths);
    for path in paths {
        collector.record_host_file(&path);
    }
}
