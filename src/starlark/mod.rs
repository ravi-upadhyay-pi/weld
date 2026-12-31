pub mod actions;
pub mod analysis_ctx;
pub mod artifact;
pub mod attr_schema;
pub mod builtins;
pub mod bzl_exports;
pub mod cmd_args;
pub mod conv_attr;
pub mod conv_cmd_json;
pub mod eval;
pub mod expand;
pub mod glob;
pub mod globals;
pub mod providers;
pub mod rule_types;

pub use actions::AnalysisCollector;
pub use actions::StarlarkActions;
pub use analysis_ctx::StarlarkAnalysisCtx;
pub use artifact::DynamicInputArtifact;
pub use artifact::StarlarkArtifact;
pub use artifact::StarlarkDep;
pub use artifact::StarlarkLabel;
pub use attr_schema::AttrKind;
pub use attr_schema::AttrSpec;
pub use attr_schema::ProviderRef;
pub use bzl_exports::BzlExportIndex;
pub use bzl_exports::ParsedLoad;
pub use bzl_exports::extract_bzl_exports;
pub use cmd_args::CmdArgsValue;
pub use eval::BuildEvalOutput;
pub use eval::DynamicEvalOutput;
pub use eval::EvalHost;
pub use eval::eval_build_file;
pub use eval::eval_bzl_module;
pub use eval::eval_bzl_module_with_names;
pub use eval::eval_dynamic_callback;
pub use eval::eval_json_module;
pub use eval::eval_rule_impl;
pub use eval::parse_module;
pub use glob::GlobResult;
pub use glob::run_glob;
pub use globals::PRELUDE_BZL_PATH;
pub use globals::build_globals;
pub use globals::bzl_globals;
pub use globals::lookup_bzl_callable;
pub use globals::lookup_bzl_rule;
pub use globals::lookup_prelude_rule;
pub use globals::prelude_module;
pub use providers::ProviderInstance;
pub use providers::ProviderType;
pub use providers::TSetJsonProjection;
pub use providers::TSetType;
pub use providers::TSetValue;
pub use rule_types::RuleValue;
pub use rule_types::SelectValue;

/// Implements standard `allocative` and `starlark` allocation/freeze/trace boilerplate for leaf values.
macro_rules! impl_simple_alloc {
    ($($ty:ty),* $(,)?) => {
        $(
            impl allocative::Allocative for $ty {
                fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
                    visitor.visit_simple_sized::<Self>();
                }
            }
            impl starlark::values::AllocFrozenValue for $ty {
                fn alloc_frozen_value(
                    self,
                    heap: &starlark::values::FrozenHeap,
                ) -> starlark::values::FrozenValue {
                    heap.alloc_simple(self)
                }
            }
            impl<'v> starlark::values::AllocValue<'v> for $ty {
                fn alloc_value(
                    self,
                    heap: starlark::values::Heap<'v>,
                ) -> starlark::values::Value<'v> {
                    heap.alloc_simple(self)
                }
            }
            impl starlark::values::Freeze for $ty {
                type Frozen = Self;
                fn freeze(
                    self,
                    _freezer: &starlark::values::Freezer,
                ) -> starlark::values::FreezeResult<Self> {
                    Ok(self)
                }
            }
            unsafe impl<'v> starlark::values::Trace<'v> for $ty {
                fn trace(&mut self, _tracer: &starlark::values::Tracer<'v>) {}
            }
        )*
    };
}

pub(crate) use impl_simple_alloc;

#[cfg(test)]
#[path = "../../tests/unit_starlark.rs"]
mod tests;
