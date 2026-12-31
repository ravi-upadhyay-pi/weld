use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::AllocFrozenValue;
use starlark::values::AllocValue;
use starlark::values::Freeze;
use starlark::values::Freezer;
use starlark::values::FrozenHeap;
use starlark::values::FrozenValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

use crate::exec::local::is_abs_host_path;
use crate::model::ActionKind;
use crate::model::ActionSpec;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::DeclaredOutput;
use crate::model::DynamicSpec;
use crate::model::LabelRef;
use crate::model::MapSpec;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RuleId;
use crate::model::WriteContent;
use crate::model::label::normalize_rel_path;
use crate::model::label::unwrap_location_ref;
use crate::starlark::types::CmdArgsValue;
use crate::starlark::types::ProviderInstance;
use crate::starlark::types::ProviderType;
use crate::starlark::types::TSetType;
use crate::starlark::types::TSetValue;
use crate::starlark::types::build_tset_node;
use crate::starlark::types::value_to_cmd_args_spec;
use crate::starlark::value_conv::collect_cmd_inputs;
use crate::starlark::value_conv::collect_cmd_outputs;
use crate::starlark::value_conv::starlark_to_json;
use crate::starlark::value_conv::starlark_to_provider_value;

/// Starlark wrapper around a source, declared, or projected `ArtifactId`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkArtifact {
    pub id: ArtifactId,
    pub as_output: bool,
}

/// Starlark wrapper around a canonical target label with optional subtarget.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkLabel {
    pub label: CanonicalLabel,
    pub sub_target: Option<String>,
}

/// Starlark wrapper representing a resolved dependency and its providers.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkDep {
    pub label: CanonicalLabel,
    pub sub_target: Option<String>,
    pub providers: ProviderMap,
}

/// Mutable action accumulator attached to `Evaluator::extra` during rule analysis.
#[derive(Debug)]
pub struct AnalysisCollector {
    pub owner: ConfiguredLabel,
    pub rule_id: RuleId,
    pub actions: Mutex<Vec<ActionSpec>>,
    pub maps: Mutex<Vec<MapSpec>>,
    pub dynamics: Mutex<Vec<DynamicSpec>>,
    pub host_files: Mutex<Vec<String>>,
    pub next_action_idx: Mutex<u32>,
    pub next_dynamic_idx: Mutex<u32>,
}

/// Starlark `ctx` object passed to `rule(impl = ...)`.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkAnalysisCtx {
    pub label: StarlarkLabel,
    pub collector: Arc<AnalysisCollector>,
}

/// Starlark `ctx.actions` namespace registering build actions, tsets, maps, and dynamics.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize)]
pub struct StarlarkActions {
    pub collector: Arc<AnalysisCollector>,
}

impl StarlarkArtifact {
    /// Wraps `id` as an input artifact.
    pub fn new(id: ArtifactId) -> Self {
        Self {
            id,
            as_output: false,
        }
    }

    fn short_path(&self) -> &str {
        match &self.id {
            ArtifactId::Source { path, .. } => path.as_str(),
            ArtifactId::Declared { short_path, .. } => short_path.as_str(),
            ArtifactId::Projected { sub_path, .. } => sub_path.as_str(),
        }
    }

    fn basename(&self) -> &str {
        let path = self.short_path();
        path.rsplit('/').next().unwrap_or(path)
    }

    fn extension(&self) -> &str {
        let base = self.basename();
        match base.rfind('.') {
            Some(idx) if idx > 0 => &base[idx..],
            _ => "",
        }
    }
}

impl StarlarkLabel {
    /// Creates a new `StarlarkLabel` with an optional subtarget name.
    pub fn new(label: CanonicalLabel, sub_target: Option<String>) -> Self {
        Self { label, sub_target }
    }

    /// Formats this label in canonical `//pkg:name` or `//pkg:name[sub]` form.
    pub fn display_string(&self) -> String {
        match &self.sub_target {
            Some(sub) => format!("{}[{sub}]", self.label.canonical()),
            None => self.label.canonical(),
        }
    }
}

impl AnalysisCollector {
    /// Creates an empty collector for `owner` executing `rule_id`.
    pub fn new(owner: ConfiguredLabel, rule_id: RuleId) -> Self {
        Self {
            owner,
            rule_id,
            actions: Mutex::new(Vec::new()),
            maps: Mutex::new(Vec::new()),
            dynamics: Mutex::new(Vec::new()),
            host_files: Mutex::new(Vec::new()),
            next_action_idx: Mutex::new(0),
            next_dynamic_idx: Mutex::new(0),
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

    fn push_action(
        &self,
        category: String,
        identifier: String,
        outputs: Vec<DeclaredOutput>,
        kind: ActionKind,
        explicit_idx: Option<u32>,
    ) -> u32 {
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
        idx
    }

    fn record_host_file(&self, path: &str) {
        let mut files = self.host_files.lock();
        if !files.iter().any(|existing| existing == path) {
            files.push(path.to_string());
        }
    }
}

impl Display for StarlarkArtifact {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "artifact({})", self.id.canonical_rel_path())
    }
}

impl Display for StarlarkLabel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_string())
    }
}

impl Display for StarlarkDep {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.sub_target {
            Some(sub) => write!(f, "dep({}[{sub}])", self.label.canonical()),
            None => write!(f, "dep({})", self.label.canonical()),
        }
    }
}

impl Display for StarlarkAnalysisCtx {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "ctx({})", self.label.display_string())
    }
}

impl Display for StarlarkActions {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("actions")
    }
}

#[starlark_value(type = "artifact")]
impl<'v> StarlarkValue<'v> for StarlarkArtifact {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "short_path" => Some(heap.alloc(self.short_path())),
            "basename" => Some(heap.alloc(self.basename())),
            "extension" => Some(heap.alloc(self.extension())),
            "is_source" => Some(Value::new_bool(matches!(
                self.id,
                ArtifactId::Source { .. }
            ))),
            "owner" => match &self.id {
                ArtifactId::Declared { owner, .. } => {
                    Some(heap.alloc(StarlarkLabel::new(owner.target.clone(), None)))
                }
                _ => Some(Value::new_none()),
            },
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(
            attribute,
            "short_path" | "basename" | "extension" | "is_source" | "owner"
        )
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("artifact", artifact_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "label")]
impl<'v> StarlarkValue<'v> for StarlarkLabel {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "name" => Some(heap.alloc(self.label.name.as_str())),
            "package" => Some(heap.alloc(self.label.package.as_str())),
            "repo" => Some(heap.alloc(self.label.repo.as_str())),
            "sub_target" => match &self.sub_target {
                Some(sub) => Some(heap.alloc(sub.as_str())),
                None => Some(Value::new_none()),
            },
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "name" | "package" | "repo" | "sub_target")
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("label", label_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "dependency")]
impl<'v> StarlarkValue<'v> for StarlarkDep {
    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let prov_id = provider_id_from_key(index).map_err(starlark::Error::new_other)?;
        let Some(fields) = self.providers.get(&prov_id) else {
            return Err(starlark::Error::new_other(anyhow!(
                "dependency '{}' does not provide {prov_id}",
                self.label.canonical()
            )));
        };
        Ok(heap.alloc(ProviderInstance::from_id(prov_id, fields.clone())))
    }

    fn is_in(&self, other: Value<'v>) -> starlark::Result<bool> {
        let prov_id = provider_id_from_key(other).map_err(starlark::Error::new_other)?;
        Ok(self.providers.contains(&prov_id))
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "label" => Some(heap.alloc(StarlarkLabel::new(
                self.label.clone(),
                self.sub_target.clone(),
            ))),
            "providers" => {
                let list: Vec<Value<'v>> = self
                    .providers
                    .iter()
                    .map(|(id, fields)| {
                        heap.alloc(ProviderInstance::from_id(id.clone(), fields.clone()))
                    })
                    .collect();
                Some(heap.alloc(list))
            }
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "label" | "providers")
    }
}

#[starlark_value(type = "analysis_ctx")]
impl<'v> StarlarkValue<'v> for StarlarkAnalysisCtx {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "label" => Some(heap.alloc(self.label.clone())),
            "actions" => Some(heap.alloc(StarlarkActions {
                collector: self.collector.clone(),
            })),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "label" | "actions")
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("analysis_ctx", ctx_methods);
        Some(RES.methods())
    }
}

#[starlark_value(type = "actions")]
impl<'v> StarlarkValue<'v> for StarlarkActions {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("actions", actions_methods);
        Some(RES.methods())
    }
}

macro_rules! impl_simple_alloc {
    ($($ty:ty),* $(,)?) => {
        $(
            impl allocative::Allocative for $ty {
                fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
                    visitor.visit_simple_sized::<Self>();
                }
            }
            impl AllocFrozenValue for $ty {
                fn alloc_frozen_value(self, heap: &FrozenHeap) -> FrozenValue {
                    heap.alloc_simple(self)
                }
            }
            impl<'v> AllocValue<'v> for $ty {
                fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
                    heap.alloc_simple(self)
                }
            }
            impl Freeze for $ty {
                type Frozen = Self;
                fn freeze(self, _freezer: &Freezer) -> starlark::values::FreezeResult<Self> {
                    Ok(self)
                }
            }
            unsafe impl<'v> Trace<'v> for $ty {
                fn trace(&mut self, _tracer: &Tracer<'v>) {}
            }
        )*
    };
}

impl_simple_alloc!(
    StarlarkArtifact,
    StarlarkLabel,
    StarlarkDep,
    StarlarkAnalysisCtx,
    StarlarkActions,
);

#[starlark_module]
fn artifact_methods(builder: &mut MethodsBuilder) {
    fn as_output<'v>(this: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let art = this.downcast_ref::<StarlarkArtifact>().expect("artifact");
        Ok(heap.alloc(StarlarkArtifact {
            id: art.id.clone(),
            as_output: true,
        }))
    }

    fn project<'v>(this: Value<'v>, sub_path: &str, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let art = this.downcast_ref::<StarlarkArtifact>().expect("artifact");
        let norm = normalize_rel_path(sub_path).map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(StarlarkArtifact::new(ArtifactId::Projected {
            base: Box::new(art.id.clone()),
            sub_path: norm,
        })))
    }
}

#[starlark_module]
fn label_methods(builder: &mut MethodsBuilder) {
    fn raw_target(this: Value<'_>) -> starlark::Result<String> {
        let label = this.downcast_ref::<StarlarkLabel>().expect("label");
        Ok(label.label.canonical())
    }
}

#[starlark_module]
fn ctx_methods(builder: &mut MethodsBuilder) {
    #[allow(clippy::too_many_arguments)]
    fn _expand_cmd<'v>(
        this: Value<'v>,
        cmd: Value<'v>,
        srcs: Value<'v>,
        deps: Value<'v>,
        tools: Value<'v>,
        outs: Value<'v>,
        ordered_outs: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let (label, collector) = crate::starlark::eval::require_analysis_ctx(this)?;
        let spec = expand_command_value(
            &label,
            &collector,
            cmd,
            srcs,
            deps,
            tools,
            outs,
            ordered_outs,
        )
        .map_err(starlark::Error::new_other)?;
        Ok(heap.alloc(CmdArgsValue::from_spec(spec)))
    }

    #[allow(clippy::too_many_arguments)]
    fn _expand_env<'v>(
        this: Value<'v>,
        env: Value<'v>,
        srcs: Value<'v>,
        deps: Value<'v>,
        tools: Value<'v>,
        outs: Value<'v>,
        ordered_outs: Value<'v>,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let (label, collector) = crate::starlark::eval::require_analysis_ctx(this)?;
        let dict = DictRef::from_value(env)
            .ok_or_else(|| starlark::Error::new_other(anyhow!("env must be a dict")))?;
        let mut out_dict = starlark::values::dict::Dict::default();
        for (key, val) in dict.iter() {
            let key_str = key
                .unpack_str()
                .ok_or_else(|| starlark::Error::new_other(anyhow!("env key must be string")))?;
            let spec = expand_command_value(
                &label,
                &collector,
                val,
                srcs,
                deps,
                tools,
                outs,
                ordered_outs,
            )
            .map_err(starlark::Error::new_other)?;
            let hashed = heap.alloc(key_str).get_hashed().expect("str hashes");
            out_dict.insert_hashed(hashed, heap.alloc(CmdArgsValue::from_spec(spec)));
        }
        Ok(heap.alloc(out_dict))
    }
}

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
            WriteContent::CmdArgs(
                value_to_cmd_args_spec(content).map_err(starlark::Error::new_other)?,
            )
        } else {
            return Err(starlark::Error::new_other(anyhow!(
                "actions.write expects str (or cmd_args with allow_args=True)"
            )));
        };
        actions.collector.push_action(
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
        );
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
        actions.collector.push_action(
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
        );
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
        let mut raw_outputs = Vec::new();
        collect_cmd_outputs(&cmd_spec, &mut raw_outputs);
        let mut outputs = Vec::new();
        let mut seen = BTreeMap::new();
        let mut action_idx = None;
        for out in raw_outputs {
            let (declared, idx) =
                declared_output_and_idx(&out).map_err(starlark::Error::new_other)?;
            if seen.insert(declared.short_path.clone(), ()).is_none() {
                if action_idx.is_none() {
                    action_idx = Some(idx);
                }
                outputs.push(declared);
            }
        }
        let mut env_map = BTreeMap::new();
        if !env.is_none() {
            let dict = DictRef::from_value(env).ok_or_else(|| {
                starlark::Error::new_other(anyhow!("actions.run env must be dict"))
            })?;
            for (k, v) in dict.iter() {
                let key = k
                    .unpack_str()
                    .ok_or_else(|| starlark::Error::new_other(anyhow!("env key must be string")))?;
                env_map.insert(
                    key.to_string(),
                    value_to_cmd_args_spec(v).map_err(starlark::Error::new_other)?,
                );
            }
        }
        let cwd_id = if cwd.is_none() {
            None
        } else {
            Some(require_artifact(cwd, "actions.run cwd").map_err(starlark::Error::new_other)?)
        };
        record_cmd_host_tools(&actions.collector, &cmd_spec);
        let assigned_idx = actions.collector.push_action(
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
        );
        // Rebind every output created for this run action to the single owning action_idx.
        let _ = assigned_idx;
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
        actions.collector.push_action(
            "copy_file".to_string(),
            declared.short_path.clone(),
            vec![declared],
            ActionKind::CopyFile {
                src: src_id,
                output_idx: 0,
            },
            Some(action_idx),
        );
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
        actions.collector.push_action(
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
        );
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
        actions.collector.push_action(
            "merged_dir".to_string(),
            declared.short_path.clone(),
            vec![declared],
            ActionKind::MergedDir {
                dirs: dir_ids,
                exclude: unpack_string_list(exclude).map_err(starlark::Error::new_other)?,
                output_idx: 0,
            },
            Some(action_idx),
        );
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
        actions.collector.push_action(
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
        );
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
        actions.collector.push_action(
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
        );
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
        let child_vals = if children.is_none() {
            Vec::new()
        } else {
            ListRef::from_value(children)
                .ok_or_else(|| starlark::Error::new_other(anyhow!("tset children must be a list")))?
                .iter()
                .collect()
        };
        let opt_value = if value.is_none() { None } else { Some(value) };
        let tset = build_tset_node(spec, opt_value, child_vals, eval)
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
        let mut env_map = BTreeMap::new();
        if !env.is_none() {
            let dict = DictRef::from_value(env).ok_or_else(|| {
                starlark::Error::new_other(anyhow!("actions.map env must be dict"))
            })?;
            for (k, v) in dict.iter() {
                let key = k
                    .unpack_str()
                    .ok_or_else(|| starlark::Error::new_other(anyhow!("env key must be string")))?;
                env_map.insert(
                    key.to_string(),
                    value_to_cmd_args_spec(v).map_err(starlark::Error::new_other)?,
                );
            }
        }
        record_cmd_host_tools(&actions.collector, &discover_cmd);
        record_cmd_host_tools(&actions.collector, &run_cmd);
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
        let declared_outputs: Vec<DeclaredOutput> = out_artifacts
            .into_iter()
            .filter_map(|id| match id {
                ArtifactId::Declared {
                    short_path, is_dir, ..
                } => Some(DeclaredOutput { short_path, is_dir }),
                _ => None,
            })
            .collect();
        let callback_id = f.to_string();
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
    actions.collector.push_action(
        if symlinked {
            "symlinked_dir"
        } else {
            "copied_dir"
        }
        .to_string(),
        declared.short_path.clone(),
        vec![declared],
        kind,
        Some(action_idx),
    );
    Ok(heap.alloc(StarlarkArtifact::new(out_id)))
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

fn provider_id_from_key(key: Value<'_>) -> Result<CanonicalProviderId> {
    if let Some(prov_type) = key.downcast_ref::<ProviderType>() {
        return prov_type.canonical_id();
    }
    bail!(
        "dependency indexing expects a provider type, got '{}'",
        key.get_type()
    )
}

fn record_cmd_host_tools(collector: &AnalysisCollector, spec: &CmdArgsSpec) {
    let mut inputs = Vec::new();
    collect_cmd_inputs(spec, &mut inputs);
    for part in &spec.parts {
        match part {
            CmdArgPart::Literal(text) if is_abs_host_path(text) => collector.record_host_file(text),
            CmdArgPart::Nested(inner) => record_cmd_host_tools(collector, inner),
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_command_value<'v>(
    owner: &CanonicalLabel,
    collector: &AnalysisCollector,
    cmd: Value<'v>,
    srcs: Value<'v>,
    deps: Value<'v>,
    tools: Value<'v>,
    outs: Value<'v>,
    ordered_outs: Value<'v>,
) -> Result<CmdArgsSpec> {
    let tokens = if let Some(single) = cmd.unpack_str() {
        vec![single.to_string()]
    } else {
        unpack_string_list(cmd)?
    };
    let src_list = ListRef::from_value(srcs)
        .map(|l| l.iter().collect::<Vec<_>>())
        .unwrap_or_default();
    let dep_list = ListRef::from_value(deps)
        .map(|l| l.iter().collect::<Vec<_>>())
        .unwrap_or_default();
    let tool_list = ListRef::from_value(tools)
        .map(|l| l.iter().collect::<Vec<_>>())
        .unwrap_or_default();
    let out_dict = DictRef::from_value(outs);
    let out_list = ListRef::from_value(ordered_outs)
        .map(|l| l.iter().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut parts = Vec::new();
    let mut hidden = Vec::new();
    for src in &src_list {
        if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
            hidden.push(art.id.clone());
        }
    }
    for dep in &dep_list {
        if let Some(dep_val) = dep.downcast_ref::<StarlarkDep>() {
            append_dep_default_outputs(dep_val, &mut hidden);
        }
    }
    for tool in &tool_list {
        if let Some(art) = tool.downcast_ref::<StarlarkArtifact>() {
            hidden.push(art.id.clone());
        } else if let Some(dep) = tool.downcast_ref::<StarlarkDep>() {
            append_dep_default_outputs(dep, &mut hidden);
        } else if let Some(path) = tool.unpack_str()
            && is_abs_host_path(path)
        {
            collector.record_host_file(path);
        }
    }
    for (idx, token) in tokens.into_iter().enumerate() {
        if token == "$(SRCS)" {
            for src in &src_list {
                if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
                    parts.push(CmdArgPart::Artifact(art.id.clone()));
                }
            }
            continue;
        }
        if token == "$(OUTS)" {
            for out in &out_list {
                if let Some(art) = out.downcast_ref::<StarlarkArtifact>() {
                    parts.push(CmdArgPart::Output(art.id.clone()));
                }
            }
            continue;
        }
        if let Some(out_name) = token
            .strip_prefix("$(OUT ")
            .and_then(|s| s.strip_suffix(')'))
        {
            let trimmed = out_name.trim();
            let art = out_dict
                .as_ref()
                .and_then(|dict| {
                    dict.iter()
                        .find(|(k, _)| k.unpack_str() == Some(trimmed))
                        .map(|(_, v)| v)
                })
                .and_then(|v| v.downcast_ref::<StarlarkArtifact>())
                .ok_or_else(|| anyhow!("unknown output '{trimmed}' in $(OUT {trimmed})"))?;
            parts.push(CmdArgPart::Output(art.id.clone()));
            continue;
        }
        if let Some(inner) = unwrap_location_ref(&token) {
            let resolved =
                resolve_location_artifact(owner, inner, &src_list, &dep_list, &tool_list)?;
            parts.push(CmdArgPart::Artifact(resolved));
            continue;
        }
        if idx == 0 && (token.starts_with(':') || token.starts_with("//") || token.starts_with('@'))
        {
            let resolved =
                resolve_location_artifact(owner, &token, &src_list, &dep_list, &tool_list)?;
            parts.push(CmdArgPart::Artifact(resolved));
            continue;
        }
        if is_abs_host_path(&token) {
            collector.record_host_file(&token);
        }
        parts.push(CmdArgPart::Literal(token));
    }
    Ok(CmdArgsSpec {
        parts,
        hidden,
        ..CmdArgsSpec::default()
    })
}

fn append_dep_default_outputs(dep_val: &StarlarkDep, out: &mut Vec<ArtifactId>) {
    let Some(default_info) = dep_val.providers.get(&CanonicalProviderId::default_info()) else {
        return;
    };
    if let Some(ProviderValue::List(items)) = default_info.get("default_outputs") {
        for item in items {
            if let ProviderValue::Artifact(id) = item {
                out.push(id.clone());
            }
        }
    }
}

fn resolve_location_artifact<'v>(
    owner: &CanonicalLabel,
    raw: &str,
    srcs: &[Value<'v>],
    deps: &[Value<'v>],
    tools: &[Value<'v>],
) -> Result<ArtifactId> {
    if raw.starts_with(':') || raw.starts_with("//") || raw.starts_with('@') {
        let parsed = LabelRef::parse(raw, &owner.repo, &owner.package)?;
        for candidate in deps.iter().chain(tools.iter()) {
            if let Some(dep) = candidate.downcast_ref::<StarlarkDep>()
                && dep.label == parsed.target
                && dep.sub_target == parsed.subtarget
            {
                return first_dep_output(dep);
            }
        }
        bail!(
            "$(location {raw}) target not found in deps or tools of '{}'",
            owner.canonical()
        );
    }
    for src in srcs.iter().chain(tools.iter()) {
        if let Some(art) = src.downcast_ref::<StarlarkArtifact>() {
            let short = art.short_path();
            if short == raw || short.ends_with(&format!("/{raw}")) {
                return Ok(art.id.clone());
            }
        }
    }
    bail!(
        "$(location {raw}) source not found in srcs or tools of '{}'",
        owner.canonical()
    )
}

fn first_dep_output(dep: &StarlarkDep) -> Result<ArtifactId> {
    let Some(default_info) = dep.providers.get(&CanonicalProviderId::default_info()) else {
        bail!("dependency '{}' has no DefaultInfo", dep.label.canonical());
    };
    if let Some(ProviderValue::Artifact(id)) = default_info.get("default_output") {
        return Ok(id.clone());
    }
    if let Some(ProviderValue::List(items)) = default_info.get("default_outputs")
        && let Some(ProviderValue::Artifact(id)) = items.first()
    {
        return Ok(id.clone());
    }
    bail!(
        "dependency '{}' exposes no default output",
        dep.label.canonical()
    )
}
