use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;

use allocative::Allocative;
use allocative::Visitor;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::values::AllocFrozenValue;
use starlark::values::AllocValue;
use starlark::values::Freeze;
use starlark::values::FreezeResult;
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
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;
use starlark::values::tuple::UnpackTuple;

use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::conv_cmd_json::append_cmd_arg;
use crate::starlark::conv_cmd_json::collect_hidden_artifacts;

/// Declarative command-line argument builder supporting `.add`, `.hidden`, `.relative_to`, `.absolute_suffix`, and `.copy`.
#[derive(Debug, ProvidesStaticType, NoSerialize)]
pub struct CmdArgsValue {
    spec: Mutex<CmdArgsSpec>,
    frozen: bool,
}

impl Clone for CmdArgsValue {
    fn clone(&self) -> Self {
        Self::from_spec(self.to_spec())
    }
}

impl CmdArgsValue {
    /// Creates a `CmdArgsValue` from an existing `CmdArgsSpec`.
    pub fn from_spec(spec: CmdArgsSpec) -> Self {
        Self {
            spec: Mutex::new(spec),
            frozen: false,
        }
    }

    /// Clones the current `CmdArgsSpec`.
    pub fn to_spec(&self) -> CmdArgsSpec {
        self.spec.lock().clone()
    }

    fn check_mutable(&self) -> starlark::Result<()> {
        if self.frozen {
            return Err(starlark::Error::new_other(anyhow!(
                "cannot mutate frozen cmd_args; call .copy() first"
            )));
        }
        Ok(())
    }
}

impl Display for CmdArgsValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "cmd_args({:?})", self.spec.lock().parts)
    }
}

#[starlark_value(type = "cmd_args")]
impl<'v> StarlarkValue<'v> for CmdArgsValue {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("cmd_args", cmd_args_methods);
        Some(RES.methods())
    }
}

impl Allocative for CmdArgsValue {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl AllocFrozenValue for CmdArgsValue {
    fn alloc_frozen_value(self, heap: &FrozenHeap) -> FrozenValue {
        heap.alloc_simple(Self {
            spec: self.spec,
            frozen: true,
        })
    }
}

impl<'v> AllocValue<'v> for CmdArgsValue {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl Freeze for CmdArgsValue {
    type Frozen = Self;
    fn freeze(self, _freezer: &Freezer) -> FreezeResult<Self> {
        Ok(Self {
            spec: self.spec,
            frozen: true,
        })
    }
}

unsafe impl<'v> Trace<'v> for CmdArgsValue {
    fn trace(&mut self, _tracer: &Tracer<'v>) {}
}

/// Extracts a normalized `relative_to` base path from a string or `StarlarkArtifact`.
pub fn unpack_relative_to(dir: Value<'_>) -> Result<String> {
    if let Some(text) = dir.unpack_str() {
        return Ok(text.to_string());
    }
    if let Some(art) = dir.downcast_ref::<StarlarkArtifact>() {
        return Ok(art.id.canonical_rel_path());
    }
    bail!("relative_to expects string or artifact")
}

#[starlark_module]
fn cmd_args_methods(builder: &mut MethodsBuilder) {
    fn add<'v>(
        this: Value<'v>,
        #[starlark(args)] items: UnpackTuple<Value<'v>>,
        #[starlark(default = NoneOr::None)] format: NoneOr<String>,
        #[starlark(default = NoneOr::None)] prepend: NoneOr<String>,
        #[starlark(default = NoneOr::None)] delimiter: NoneOr<String>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        cmd.check_mutable()?;
        let format = format.into_option();
        let prepend = prepend.into_option();
        let delimiter = delimiter.into_option();
        let mut added = Vec::with_capacity(items.items.len());
        for item in items.items {
            append_cmd_arg(item, &mut added).map_err(starlark::Error::new_other)?;
        }
        let mut spec = cmd.spec.lock();
        if format.is_some() || prepend.is_some() || delimiter.is_some() {
            spec.parts.push(CmdArgPart::Nested(CmdArgsSpec {
                parts: added,
                format,
                prepend,
                delimiter,
                ..CmdArgsSpec::default()
            }));
        } else {
            spec.parts.extend(added);
        }
        drop(spec);
        Ok(this)
    }

    fn hidden<'v>(
        this: Value<'v>,
        #[starlark(args)] items: UnpackTuple<Value<'v>>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        cmd.check_mutable()?;
        let mut staged = CmdArgsSpec::default();
        for item in items.items {
            collect_hidden_artifacts(item, &mut staged).map_err(starlark::Error::new_other)?;
        }
        let mut spec = cmd.spec.lock();
        spec.hidden.extend(staged.hidden);
        spec.hidden_projections.extend(staged.hidden_projections);
        drop(spec);
        Ok(this)
    }

    fn relative_to<'v>(this: Value<'v>, dir: Value<'v>) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        cmd.check_mutable()?;
        let base = unpack_relative_to(dir).map_err(starlark::Error::new_other)?;
        cmd.spec.lock().relative_to = Some(base);
        Ok(this)
    }

    fn absolute_suffix<'v>(
        this: Value<'v>,
        suffix: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        let mut spec = cmd.to_spec();
        if !suffix.is_empty() {
            spec.absolute_suffix = Some(match spec.absolute_suffix {
                Some(existing) => format!("{existing}{suffix}"),
                None => suffix.to_string(),
            });
        }
        Ok(heap.alloc(CmdArgsValue::from_spec(spec)))
    }

    fn copy<'v>(this: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let cmd = this
            .downcast_ref::<CmdArgsValue>()
            .expect("receiver is cmd_args");
        Ok(heap.alloc(CmdArgsValue::from_spec(cmd.to_spec())))
    }
}
