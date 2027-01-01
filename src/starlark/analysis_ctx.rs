use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::sync::Arc;

use allocative::Allocative;
use allocative::Visitor;
use anyhow::anyhow;
use starlark::any::ProvidesStaticType;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::AllocValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::Dict;
use starlark::values::dict::DictRef;
use starlark::values::starlark_value;

use crate::starlark::actions::AnalysisCollector;
use crate::starlark::actions::StarlarkActions;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::cmd_args::CmdArgsValue;
use crate::starlark::eval::require_eval_extra;
use crate::starlark::expand::PreparedExpandInputs;

const CTX_ATTRS: &[&str] = &["label", "attrs", "actions"];

/// Unified Starlark `ctx` object passed to `rule(impl = ...)` and `dynamic_output` callbacks.
#[derive(Debug, ProvidesStaticType, NoSerialize)]
pub struct StarlarkAnalysisCtx<'v> {
    pub label: StarlarkLabel,
    pub attrs_val: Value<'v>,
    pub collector: Arc<AnalysisCollector>,
}

impl<'v> StarlarkAnalysisCtx<'v> {
    /// Creates an analysis context exposing `label`, `attrs`, and `actions`.
    pub fn new(
        label: StarlarkLabel,
        attrs_val: Value<'v>,
        collector: Arc<AnalysisCollector>,
    ) -> Self {
        Self {
            label,
            attrs_val,
            collector,
        }
    }
}

impl Display for StarlarkAnalysisCtx<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "ctx({})", self.label.display_string())
    }
}

#[starlark_value(type = "analysis_ctx")]
impl<'v> StarlarkValue<'v> for StarlarkAnalysisCtx<'v> {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "label" => Some(heap.alloc(self.label.clone())),
            "attrs" => Some(self.attrs_val),
            "actions" => Some(heap.alloc(StarlarkActions {
                collector: self.collector.clone(),
            })),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        CTX_ATTRS.contains(&attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        CTX_ATTRS.iter().map(|name| (*name).to_string()).collect()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("analysis_ctx", ctx_methods);
        Some(RES.methods())
    }
}

impl Allocative for StarlarkAnalysisCtx<'_> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl<'v> AllocValue<'v> for StarlarkAnalysisCtx<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

unsafe impl<'v> Trace<'v> for StarlarkAnalysisCtx<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        self.attrs_val.trace(tracer);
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
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let ctx = require_analysis_ctx(this)?;
        let extra = require_eval_extra(eval)?;
        let spec = PreparedExpandInputs::new(
            &ctx.label.label,
            &ctx.collector,
            extra.host,
            srcs,
            deps,
            tools,
            outs,
            ordered_outs,
        )
        .expand(cmd, true, true)
        .map_err(starlark::Error::new_other)?;
        Ok(eval.heap().alloc(CmdArgsValue::from_spec(spec)))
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
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let ctx = require_analysis_ctx(this)?;
        let extra = require_eval_extra(eval)?;
        let dict = DictRef::from_value(env)
            .ok_or_else(|| starlark::Error::new_other(anyhow!("env must be a dict")))?;
        let mut out_dict = Dict::default();
        if dict.is_empty() {
            return Ok(eval.heap().alloc(out_dict));
        }
        let prepared = PreparedExpandInputs::new(
            &ctx.label.label,
            &ctx.collector,
            extra.host,
            srcs,
            deps,
            tools,
            outs,
            ordered_outs,
        );
        for (hashed, val) in dict.iter_hashed() {
            if hashed.key().unpack_str().is_none() {
                return Err(starlark::Error::new_other(anyhow!(
                    "env key must be string"
                )));
            }
            let spec = prepared
                .expand(val, false, false)
                .map_err(starlark::Error::new_other)?;
            out_dict.insert_hashed(hashed, eval.heap().alloc(CmdArgsValue::from_spec(spec)));
        }
        Ok(eval.heap().alloc(out_dict))
    }
}

fn require_analysis_ctx<'v>(value: Value<'v>) -> starlark::Result<&'v StarlarkAnalysisCtx<'v>> {
    value
        .downcast_ref::<StarlarkAnalysisCtx<'v>>()
        .ok_or_else(|| {
            starlark::Error::new_other(anyhow!("expected analysis ctx, got '{}'", value.get_type()))
        })
}
