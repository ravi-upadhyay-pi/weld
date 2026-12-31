pub mod actions_api;
pub mod builtins;
pub mod eval;
pub mod glob;
pub mod types;
pub mod value_conv;

pub use actions_api::AnalysisCollector;
pub use actions_api::StarlarkActions;
pub use actions_api::StarlarkAnalysisCtx;
pub use actions_api::StarlarkArtifact;
pub use actions_api::StarlarkDep;
pub use actions_api::StarlarkLabel;
pub use eval::BuildEvalOutput;
pub use eval::EvalHost;
pub use eval::PRELUDE_BZL_PATH;
pub use eval::build_globals;
pub use eval::bzl_globals;
pub use eval::eval_build_file;
pub use eval::eval_bzl_module;
pub use eval::eval_rule_impl;
pub use eval::lookup_bzl_rule;
pub use eval::lookup_prelude_rule;
pub use eval::parse_module;
pub use eval::prelude_module;
pub use glob::GlobResult;
pub use glob::run_glob;
pub use types::AttrKind;
pub use types::AttrSpec;
pub use types::CmdArgsValue;
pub use types::ProviderInstance;
pub use types::ProviderType;
pub use types::RuleValue;
pub use types::SelectValue;
pub use types::TSetType;
pub use types::TSetValue;

#[cfg(test)]
#[path = "../../tests/unit_starlark.rs"]
mod tests;
