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
use crate::model::RuleId;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::conv_attr::starlark_to_provider_value;
use crate::starlark::conv_cmd_json::collect_cmd_host_paths;
use crate::starlark::conv_cmd_json::collect_cmd_outputs;
use crate::starlark::conv_cmd_json::starlark_to_json;
use crate::starlark::conv_cmd_json::value_to_cmd_args_spec;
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
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, false)
            .map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        let write_content = if let Some(text) = content.unpack_str() {
            WriteContent::Text(text.to_string())
        } else if allow_args
            || with_inputs
            || content.downcast_ref::<CmdArgsValue>().is_some()
            || ListRef::from_value(content).is_some()
        {
            let spec = value_to_cmd_args_spec(content).map_err(starlark::Error::new_other)?;
            if spec_uses_absolute(&spec) {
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
        actions
            .collector
            .push_action(
                "write".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::Write {
                    output_idx: 0,
                    content: write_content,
                    executable: is_executable,
                    with_inputs,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    fn write_json<'v>(
        this: Value<'v>,
        output: Value<'v>,
        value: Value<'v>,
        #[starlark(default = false)] with_inputs: bool,
        #[starlark(default = false)] pretty: bool,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, false)
            .map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        let mut inputs = Vec::new();
        let encoded = starlark_to_json(value, &mut inputs).map_err(starlark::Error::new_other)?;
        if !with_inputs {
            inputs.clear();
        }
        actions
            .collector
            .push_action(
                "write_json".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::WriteJson {
                    output_idx: 0,
                    value: encoded,
                    inputs,
                    pretty,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        this: Value<'_>,
        cmd: Value<'_>,
        #[starlark(default = NoneType)] env: Value<'_>,
        #[starlark(default = "run")] category: &str,
        #[starlark(default = "")] identifier: &str,
        #[starlark(default = NoneType)] cwd: Value<'_>,
        #[starlark(default = false)] local_only: bool,
        #[starlark(default = true)] allow_cache_upload: bool,
    ) -> starlark::Result<NoneType> {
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
            let (declared, idx) =
                declared_output_and_idx(&out).map_err(starlark::Error::new_other)?;
            if seen.insert(declared.short_path.clone()) {
                if action_idx.is_none() {
                    action_idx = Some(idx);
                }
                outputs.push(declared);
            }
        }
        let cwd_id = if cwd.is_none() {
            None
        } else {
            Some(require_artifact(cwd, "actions.run cwd").map_err(starlark::Error::new_other)?)
        };
        record_cmd_host_tools(&actions.collector, &cmd_spec);
        for spec in env_map.values() {
            record_cmd_host_tools(&actions.collector, spec);
        }
        actions
            .collector
            .push_action(
                category.to_string(),
                identifier.to_string(),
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
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, false)
            .map_err(starlark::Error::new_other)?;
        let src_id = require_artifact(src, "copy_file src").map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        actions
            .collector
            .push_action(
                "copy_file".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::CopyFile {
                    src: src_id,
                    output_idx: 0,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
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
        #[starlark(default = NoneType)] include: Value<'v>,
        #[starlark(default = NoneType)] exclude: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, true)
            .map_err(starlark::Error::new_other)?;
        let src_id = require_artifact(src_dir, "filtered_dir src_dir")
            .map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        actions
            .collector
            .push_action(
                "filtered_dir".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::FilteredDir {
                    src_dir: src_id,
                    subdir: subdir.to_string(),
                    include: unpack_string_list(include).map_err(starlark::Error::new_other)?,
                    exclude: unpack_string_list(exclude).map_err(starlark::Error::new_other)?,
                    output_idx: 0,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    fn merged_dir<'v>(
        this: Value<'v>,
        output: Value<'v>,
        dirs: Value<'v>,
        #[starlark(default = NoneType)] exclude: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, true)
            .map_err(starlark::Error::new_other)?;
        let dir_ids =
            unpack_artifact_list(dirs, "merged_dir dirs").map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        actions
            .collector
            .push_action(
                "merged_dir".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::MergedDir {
                    dirs: dir_ids,
                    exclude: unpack_string_list(exclude).map_err(starlark::Error::new_other)?,
                    output_idx: 0,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    #[allow(clippy::too_many_arguments)]
    fn download_file<'v>(
        this: Value<'v>,
        output: Value<'v>,
        url: Option<String>,
        #[starlark(default = NoneType)] urls: Value<'v>,
        #[starlark(default = "")] sha256: &str,
        size_bytes: Option<i64>,
        #[starlark(default = false)] is_executable: bool,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, false)
            .map_err(starlark::Error::new_other)?;
        let mut all_urls = unpack_string_list(urls).map_err(starlark::Error::new_other)?;
        if let Some(single) = url {
            all_urls.insert(0, single);
        }
        if all_urls.is_empty() {
            return Err(starlark::Error::new_other(anyhow!(
                "download_file requires at least one url"
            )));
        }
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        actions
            .collector
            .push_action(
                "download_file".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::DownloadFile {
                    urls: all_urls,
                    sha256: sha256.to_string(),
                    size_bytes: size_bytes.map(|n| n.max(0) as u64),
                    executable: is_executable,
                    output_idx: 0,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    fn extract_archive<'v>(
        this: Value<'v>,
        output: Value<'v>,
        archive: Value<'v>,
        #[starlark(default = "")] strip_prefix: &str,
        format: Option<String>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let out_id = resolve_or_declare_output(&actions.collector, output, true)
            .map_err(starlark::Error::new_other)?;
        let archive_id = require_artifact(archive, "extract_archive archive")
            .map_err(starlark::Error::new_other)?;
        let (declared, action_idx) =
            declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
        actions
            .collector
            .push_action(
                "extract_archive".to_string(),
                declared.short_path.clone(),
                vec![declared],
                ActionKind::ExtractArchive {
                    archive: archive_id,
                    strip_prefix: strip_prefix.to_string(),
                    format,
                    output_idx: 0,
                },
                Some(action_idx),
            )
            .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(out_id)))
    }

    fn tset<'v>(
        #[starlark(this)] _this: Value<'v>,
        tset_type: Value<'v>,
        #[starlark(default = NoneType)] value: Value<'v>,
        #[starlark(default = NoneType)] children: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let spec = tset_type.downcast_ref::<TSetType>().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("actions.tset expects a transitive_set type"))
        })?;
        let member_vals = if children.is_none() {
            Vec::new()
        } else {
            ListRef::from_value(children)
                .ok_or_else(|| starlark::Error::new_other(anyhow!("tset children must be a list")))?
                .iter()
                .collect()
        };
        let opt_value = if value.is_none() { None } else { Some(value) };
        let tset = build_tset_node(spec, opt_value, member_vals, eval)
            .map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(TSetValue::new(tset)))
    }

    #[allow(clippy::too_many_arguments)]
    fn map(
        this: Value<'_>,
        name: &str,
        discover: Value<'_>,
        run: Value<'_>,
        #[starlark(default = NoneType)] env: Value<'_>,
        #[starlark(default = NoneType)] inputs: Value<'_>,
        #[starlark(default = NoneType)] fingerprint_covered_inputs: Value<'_>,
        #[starlark(default = true)] batch: bool,
        #[starlark(default = 0)] max_batch_size: i64,
        #[starlark(default = false)] is_test: bool,
    ) -> starlark::Result<NoneType> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let discover_cmd = value_to_cmd_args_spec(discover).map_err(starlark::Error::new_other)?;
        let run_cmd = value_to_cmd_args_spec(run).map_err(starlark::Error::new_other)?;
        let env_map =
            unpack_env_specs(env, "actions.map env").map_err(starlark::Error::new_other)?;
        record_cmd_host_tools(&actions.collector, &discover_cmd);
        record_cmd_host_tools(&actions.collector, &run_cmd);
        for spec in env_map.values() {
            record_cmd_host_tools(&actions.collector, spec);
        }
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
            max_batch_size: max_batch_size.max(0) as usize,
            is_test,
        });
        Ok(NoneType)
    }

    fn dynamic_output(
        this: Value<'_>,
        #[starlark(require = named)] dynamic: Value<'_>,
        #[starlark(require = named, default = NoneType)] inputs: Value<'_>,
        #[starlark(require = named, default = NoneType)] outputs: Value<'_>,
        #[starlark(require = named)] f: Value<'_>,
        #[starlark(require = named, default = NoneType)] args: Value<'_>,
    ) -> starlark::Result<NoneType> {
        let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
        let mut dyn_inputs = unpack_artifact_list(dynamic, "dynamic_output dynamic")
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
            let (declared, action_idx) =
                declared_output_and_idx(&id).map_err(starlark::Error::new_other)?;
            output_action_indices.insert(declared.short_path.clone(), action_idx);
            declared_outputs.push(declared);
        }
        actions
            .collector
            .claim_outputs(&declared_outputs)
            .map_err(starlark::Error::new_other)?;
        let callback_id = resolve_callback_name(&actions.collector, f);
        let mut captured_args = BTreeMap::new();
        if !args.is_none() {
            let dict = DictRef::from_value(args).ok_or_else(|| {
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
            bzl_path: actions.collector.rule_id.bzl_path.clone(),
            repo: actions.collector.rule_id.repo.clone(),
            captured_args,
        });
        Ok(NoneType)
    }
}

fn register_dir_action<'v>(
    this: Value<'v>,
    output: Value<'v>,
    srcs: Value<'v>,
    symlinked: bool,
    heap: Heap<'v>,
) -> starlark::Result<Value<'v>> {
    let actions = this.downcast_ref::<StarlarkActions>().expect("actions");
    let out_id = resolve_or_declare_output(&actions.collector, output, true)
        .map_err(starlark::Error::new_other)?;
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
    let (declared, action_idx) =
        declared_output_and_idx(&out_id).map_err(starlark::Error::new_other)?;
    let kind = if symlinked {
        ActionKind::SymlinkedDir {
            entries,
            output_idx: 0,
        }
    } else {
        ActionKind::CopiedDir {
            entries,
            output_idx: 0,
        }
    };
    let category = if symlinked {
        "symlinked_dir"
    } else {
        "copied_dir"
    };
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

fn resolve_callback_name(collector: &AnalysisCollector, func: Value<'_>) -> String {
    if let Some(module) = &collector.bzl_module {
        for name in module.names() {
            let text = name.as_str();
            if text.starts_with("__weld_cb_") {
                continue;
            }
            if let Ok((owned, _)) = module.get_any_visibility(text)
                && owned.value().ptr_eq(func)
            {
                return text.to_string();
            }
        }
    }
    let raw = func.to_str();
    let head = raw.split('(').next().unwrap_or(&raw).trim();
    head.rsplit_once('.')
        .map_or(head, |(_, name)| name)
        .to_string()
}

fn spec_uses_absolute(spec: &CmdArgsSpec) -> bool {
    if spec.absolute {
        return true;
    }
    spec.parts.iter().any(|part| match part {
        CmdArgPart::Nested(inner) => spec_uses_absolute(inner),
        _ => false,
    })
}

fn unpack_env_specs(value: Value<'_>, context: &str) -> Result<BTreeMap<String, CmdArgsSpec>> {
    let mut env_map = BTreeMap::new();
    if value.is_none() {
        return Ok(env_map);
    }
    let dict = DictRef::from_value(value).ok_or_else(|| anyhow!("{context} must be dict"))?;
    for (k, v) in dict.iter() {
        let key = k
            .unpack_str()
            .ok_or_else(|| anyhow!("{context} key must be string"))?;
        env_map.insert(key.to_string(), value_to_cmd_args_spec(v)?);
    }
    Ok(env_map)
}

fn resolve_or_declare_output(
    collector: &AnalysisCollector,
    output: Value<'_>,
    is_dir: bool,
) -> Result<ArtifactId> {
    if let Some(art) = output.downcast_ref::<StarlarkArtifact>() {
        return Ok(art.id.clone());
    }
    if let Some(path) = output.unpack_str() {
        return collector.declare_output(path, is_dir);
    }
    bail!(
        "output expects string or artifact, got '{}'",
        output.get_type()
    )
}

fn declared_output_and_idx(id: &ArtifactId) -> Result<(DeclaredOutput, u32)> {
    match id {
        ArtifactId::Declared {
            action_idx,
            short_path,
            is_dir,
            ..
        } => Ok((
            DeclaredOutput {
                short_path: short_path.clone(),
                is_dir: *is_dir,
            },
            *action_idx,
        )),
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

fn unpack_artifact_list(value: Value<'_>, context: &str) -> Result<Vec<ArtifactId>> {
    if value.is_none() {
        return Ok(Vec::new());
    }
    let list = ListRef::from_value(value).ok_or_else(|| anyhow!("{context} expects a list"))?;
    list.iter()
        .map(|item| require_artifact(item, context))
        .collect()
}

fn unpack_string_list(value: Value<'_>) -> Result<Vec<String>> {
    if value.is_none() {
        return Ok(Vec::new());
    }
    let list = ListRef::from_value(value).ok_or_else(|| anyhow!("expected list of strings"))?;
    let mut out = Vec::with_capacity(list.len());
    for item in list.iter() {
        let text = item
            .unpack_str()
            .ok_or_else(|| anyhow!("expected string entry, got '{}'", item.get_type()))?;
        out.push(text.to_string());
    }
    Ok(out)
}

fn record_cmd_host_tools(collector: &AnalysisCollector, spec: &CmdArgsSpec) {
    let mut paths = Vec::new();
    collect_cmd_host_paths(spec, &mut paths);
    for path in paths {
        collector.record_host_file(&path);
    }
}
