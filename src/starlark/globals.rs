use std::sync::OnceLock;

use starlark::environment::FrozenModule;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::LibraryExtension;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::syntax::DialectTypes;
use starlark::values::OwnedFrozenValue;
use starlark::values::ValueLike;

use crate::model::RepoId;
use crate::starlark::builtins::register_builtin_providers;
use crate::starlark::builtins::register_weld_globals;
use crate::starlark::eval::EvalExtra;
use crate::starlark::eval::NullEvalHost;
use crate::starlark::eval::stamp_module_exports;
use crate::starlark::rule_types::RuleValue;

const PRELUDE_SOURCE: &str = include_str!("prelude.bzl");
pub const PRELUDE_BZL_PATH: &str = "<prelude>";

static BASE_BZL_GLOBALS: OnceLock<Globals> = OnceLock::new();
static BZL_GLOBALS: OnceLock<Globals> = OnceLock::new();
static PRELUDE_MODULE: OnceLock<FrozenModule> = OnceLock::new();
static BUILD_GLOBALS: OnceLock<Globals> = OnceLock::new();

/// Returns the cached Starlark globals for `.bzl` evaluation (including prelude rules and `Typing`).
pub fn bzl_globals() -> &'static Globals {
    BZL_GLOBALS.get_or_init(|| {
        let mut builder = GlobalsBuilder::extended_by(&[
            LibraryExtension::Pprint,
            LibraryExtension::Print,
            LibraryExtension::Typing,
        ])
        .with(register_weld_globals)
        .with(register_builtin_providers);
        inject_prelude_rules(&mut builder);
        builder.build()
    })
}

/// Returns the cached frozen `prelude.bzl` module exposing all built-in rules.
pub fn prelude_module() -> &'static FrozenModule {
    PRELUDE_MODULE.get_or_init(|| {
        let ast = AstModule::parse(PRELUDE_BZL_PATH, PRELUDE_SOURCE.to_string(), &bzl_dialect())
            .expect("embedded prelude.bzl parses cleanly");
        let host = NullEvalHost;
        let extra = EvalExtra::new(RepoId::root(), String::new(), None, &host, false);
        let frozen = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.extra = Some(&extra);
            eval.eval_module(ast, base_bzl_globals())
                .expect("embedded prelude.bzl evaluates cleanly");
            drop(eval);
            stamp_module_exports(&module, &RepoId::root(), PRELUDE_BZL_PATH);
            module
                .freeze()
                .expect("embedded prelude.bzl freezes cleanly")
        });
        extra
            .bind_frozen_callables(&frozen)
            .expect("bind prelude callbacks");
        frozen
    })
}

/// Returns the cached Starlark globals for `BUILD` evaluation (with prelude rules injected).
pub fn build_globals() -> &'static Globals {
    BUILD_GLOBALS.get_or_init(|| {
        let mut builder = GlobalsBuilder::extended_by(&[LibraryExtension::Pprint])
            .with(register_weld_globals)
            .with(register_builtin_providers);
        inject_prelude_rules(&mut builder);
        builder.build()
    })
}

/// Looks up a built-in rule exported by `prelude.bzl`.
pub fn lookup_prelude_rule(name: &str) -> Option<RuleValue> {
    prelude_module()
        .get(name)
        .ok()
        .and_then(|owned| owned.value().downcast_ref::<RuleValue>().cloned())
}

/// Looks up a public or module-private rule binding inside a frozen `.bzl` module.
pub fn lookup_bzl_rule(module: &FrozenModule, name: &str) -> Option<RuleValue> {
    module
        .get_any_visibility(name)
        .ok()
        .and_then(|(owned, _)| owned.value().downcast_ref::<RuleValue>().cloned())
}

/// Looks up a public or module-private top-level callable binding inside a frozen `.bzl` module.
pub fn lookup_bzl_callable(module: &FrozenModule, name: &str) -> Option<OwnedFrozenValue> {
    module.get_any_visibility(name).ok().map(|(owned, _)| owned)
}

/// Returns the Starlark dialect used for `.bzl` files.
pub fn bzl_dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: true,
        enable_load_reexport: true,
        enable_top_level_stmt: true,
        enable_keyword_only_arguments: true,
        enable_f_strings: true,
        enable_types: DialectTypes::ParseOnly,
        ..Dialect::Standard
    }
}

/// Returns the strict declarative Starlark dialect used for `BUILD` files.
pub fn build_dialect() -> Dialect {
    Dialect {
        enable_def: false,
        enable_lambda: false,
        enable_load: true,
        enable_load_reexport: false,
        enable_top_level_stmt: true,
        enable_keyword_only_arguments: true,
        enable_f_strings: true,
        ..Dialect::Standard
    }
}

fn base_bzl_globals() -> &'static Globals {
    BASE_BZL_GLOBALS.get_or_init(|| {
        GlobalsBuilder::extended_by(&[
            LibraryExtension::Pprint,
            LibraryExtension::Print,
            LibraryExtension::Typing,
        ])
        .with(register_weld_globals)
        .with(register_builtin_providers)
        .build()
    })
}

fn inject_prelude_rules(builder: &mut GlobalsBuilder) {
    let prelude = prelude_module();
    for name in prelude.names() {
        let text = name.as_str();
        if text.starts_with('_') {
            continue;
        }
        if let Ok(owned) = prelude.get(text)
            && let Some(rule) = owned.value().downcast_ref::<RuleValue>()
        {
            builder.set(text, rule.clone());
        }
    }
}
