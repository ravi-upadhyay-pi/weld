use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use starlark::any::ProvidesStaticType;
use starlark::environment::FrozenModule;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::LibraryExtension;
use starlark::environment::Module;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::eval::FileLoader;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::list::ListRef;

use crate::model::AnalysisResult;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::TargetDecl;
use crate::model::Visibility;
use crate::model::label::resolve_bzl_load;
use crate::starlark::actions_api::AnalysisCollector;
use crate::starlark::actions_api::StarlarkAnalysisCtx;
use crate::starlark::actions_api::StarlarkLabel;
use crate::starlark::builtins::register_builtin_providers;
use crate::starlark::builtins::register_weld_globals;
use crate::starlark::glob::run_glob;
use crate::starlark::types::FrozenFuncHolder;
use crate::starlark::types::ProviderInstance;
use crate::starlark::types::ProviderType;
use crate::starlark::types::RuleValue;
use crate::starlark::value_conv::provider_value_to_starlark;
use crate::starlark::value_conv::starlark_to_raw_attr;

const PRELUDE_SOURCE: &str = include_str!("prelude.bzl");
pub const PRELUDE_BZL_PATH: &str = "<prelude>";

static BASE_BZL_GLOBALS: OnceLock<Globals> = OnceLock::new();
static BZL_GLOBALS: OnceLock<Globals> = OnceLock::new();
static PRELUDE_MODULE: OnceLock<FrozenModule> = OnceLock::new();
static BUILD_GLOBALS: OnceLock<Globals> = OnceLock::new();

/// Result of evaluating one `BUILD` file.
pub struct BuildEvalOutput {
    pub targets: BTreeMap<String, TargetDecl>,
    pub observed_dirs: Vec<String>,
    pub config_reads: Vec<(String, String)>,
}

/// Callback trait resolving repo aliases and reading tracked config values during Starlark eval.
pub trait EvalHost {
    fn resolve_repo_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId>;
    fn read_config(&self, section: &str, key: &str) -> Option<String>;
}

/// Per-evaluation state exposed via `Evaluator::extra`.
#[derive(ProvidesStaticType)]
pub struct EvalExtra<'a> {
    pub repo: RepoId,
    pub package: String,
    pub repo_root: Option<PathBuf>,
    pub host: &'a dyn EvalHost,
    pub targets: RefCell<BTreeMap<String, TargetDecl>>,
    pub observed_dirs: RefCell<BTreeSet<String>>,
    pub config_reads: RefCell<BTreeSet<(String, String)>>,
    pub pending_callables: RefCell<Vec<(String, Arc<FrozenFuncHolder>)>>,
    pub is_build: bool,
}

impl<'a> EvalExtra<'a> {
    /// Creates an `EvalExtra` with empty collectors.
    pub fn new(
        repo: RepoId,
        package: String,
        repo_root: Option<PathBuf>,
        host: &'a dyn EvalHost,
        is_build: bool,
    ) -> Self {
        Self {
            repo,
            package,
            repo_root,
            host,
            targets: RefCell::new(BTreeMap::new()),
            observed_dirs: RefCell::new(BTreeSet::new()),
            config_reads: RefCell::new(BTreeSet::new()),
            pending_callables: RefCell::new(Vec::new()),
            is_build,
        }
    }

    /// Allocates a module-private slot name to preserve a callable across module freezing.
    pub fn register_pending_callable(&self, holder: Arc<FrozenFuncHolder>) -> String {
        let mut pending = self.pending_callables.borrow_mut();
        let slot_name = format!("__weld_cb_{}", pending.len());
        pending.push((slot_name.clone(), holder));
        slot_name
    }

    /// Binds every captured callable holder to its frozen value and owning heap ref.
    pub fn bind_frozen_callables(&self, frozen: &FrozenModule) -> Result<()> {
        let heap_ref = frozen.frozen_heap().clone();
        for (slot_name, holder) in self.pending_callables.borrow().iter() {
            let owned = frozen
                .get(slot_name)
                .map_err(|err| anyhow!("missing frozen callback '{slot_name}': {err}"))?;
            let frozen_val = owned
                .value()
                .unpack_frozen()
                .ok_or_else(|| anyhow!("callback '{slot_name}' was not frozen"))?;
            holder.bind(frozen_val, heap_ref.clone());
        }
        Ok(())
    }
    /// Returns the active repository ID.
    pub fn repo(&self) -> &RepoId {
        &self.repo
    }

    /// Returns the active package path.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Reads a configuration value and records the `(section, key)` observation.
    pub fn read_config(&self, section: &str, key: &str) -> Option<String> {
        self.config_reads
            .borrow_mut()
            .insert((section.to_string(), key.to_string()));
        self.host.read_config(section, key)
    }

    /// Executes a package-boundary-aware `glob()` and records every observed directory.
    pub fn run_glob(&self, include: &[String], exclude: &[String]) -> Result<Vec<String>> {
        let root = self
            .repo_root
            .as_deref()
            .ok_or_else(|| anyhow!("glob() is only available inside BUILD files"))?;
        let res = run_glob(root, &self.package, include, exclude)?;
        self.observed_dirs.borrow_mut().extend(res.observed_dirs);
        Ok(res.files)
    }
}

fn base_bzl_globals() -> &'static Globals {
    BASE_BZL_GLOBALS.get_or_init(|| {
        GlobalsBuilder::extended_by(&[
            LibraryExtension::Pprint,
            LibraryExtension::Print,
            LibraryExtension::Breakpoint,
        ])
        .with(register_weld_globals)
        .with(register_builtin_providers)
        .build()
    })
}

/// Returns the cached Starlark globals for `.bzl` evaluation (including prelude rules for macros).
pub fn bzl_globals() -> &'static Globals {
    BZL_GLOBALS.get_or_init(|| {
        let mut builder = GlobalsBuilder::extended_by(&[
            LibraryExtension::Pprint,
            LibraryExtension::Print,
            LibraryExtension::Breakpoint,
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

/// Looks up a built-in rule exported by `prelude.bzl`.
pub fn lookup_prelude_rule(name: &str) -> Option<RuleValue> {
    prelude_module()
        .get(name)
        .ok()
        .and_then(|owned| owned.value().downcast_ref::<RuleValue>().cloned())
}

/// Looks up an exported rule inside a frozen `.bzl` module.
pub fn lookup_bzl_rule(module: &FrozenModule, name: &str) -> Option<RuleValue> {
    module
        .get(name)
        .ok()
        .and_then(|owned| owned.value().downcast_ref::<RuleValue>().cloned())
}

/// Parses a `.bzl` or `BUILD` file and resolves every `load(...)` target to `(RepoId, bzl_path)`.
pub fn parse_module(
    display_name: &str,
    source: &str,
    current_repo: &RepoId,
    package: &str,
    is_bzl: bool,
    host: &dyn EvalHost,
) -> Result<(AstModule, Vec<(RepoId, String)>)> {
    let dialect = if is_bzl {
        bzl_dialect()
    } else {
        build_dialect()
    };
    let ast = AstModule::parse(display_name, source.to_string(), &dialect)
        .map_err(|err| anyhow!("{err}"))?;
    let mut loads = BTreeSet::new();
    for load in ast.loads() {
        let (parsed_repo, path) = resolve_bzl_load(load.module_id, current_repo, package)?;
        let resolved_repo = if parsed_repo == *current_repo {
            current_repo.clone()
        } else {
            host.resolve_repo_alias(current_repo, parsed_repo.as_str())?
        };
        loads.insert((resolved_repo, path));
    }
    Ok((ast, loads.into_iter().collect()))
}

/// Evaluates and freezes a `.bzl` module, stamping canonical IDs onto exported rules and providers.
pub fn eval_bzl_module(
    repo: &RepoId,
    bzl_path: &str,
    package: &str,
    ast: AstModule,
    loaded_modules: &HashMap<(RepoId, String), FrozenModule>,
    host: &dyn EvalHost,
) -> Result<(FrozenModule, Vec<(String, String)>)> {
    let loader = ResolvedFileLoader {
        current_repo: repo,
        current_package: package,
        modules: loaded_modules,
        host,
    };
    let extra = EvalExtra::new(repo.clone(), package.to_string(), None, host, false);
    let frozen = Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&loader);
        eval.extra = Some(&extra);
        eval.eval_module(ast, bzl_globals())
            .map_err(|err| anyhow!("{err}"))?;
        drop(eval);
        stamp_module_exports(&module, repo, bzl_path);
        module.freeze().map_err(|err| anyhow!("{err:?}"))
    })?;
    extra.bind_frozen_callables(&frozen)?;
    Ok((
        frozen,
        extra.config_reads.into_inner().into_iter().collect(),
    ))
}

/// Evaluates a strict declarative `BUILD` file and returns declared targets and observations.
pub fn eval_build_file(
    repo: &RepoId,
    package: &str,
    repo_root: &Path,
    ast: AstModule,
    loaded_modules: &HashMap<(RepoId, String), FrozenModule>,
    host: &dyn EvalHost,
) -> Result<BuildEvalOutput> {
    let loader = ResolvedFileLoader {
        current_repo: repo,
        current_package: package,
        modules: loaded_modules,
        host,
    };
    let extra = EvalExtra::new(
        repo.clone(),
        package.to_string(),
        Some(repo_root.to_path_buf()),
        host,
        true,
    );
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&loader);
        eval.extra = Some(&extra);
        eval.eval_module(ast, build_globals())
            .map(|_| ())
            .map_err(|err| anyhow!("{err}"))
    })?;
    Ok(BuildEvalOutput {
        targets: extra.targets.into_inner(),
        observed_dirs: extra.observed_dirs.into_inner().into_iter().collect(),
        config_reads: extra.config_reads.into_inner().into_iter().collect(),
    })
}

/// Result of evaluating a rule implementation function.
pub struct RuleEvalOutput {
    pub analysis: AnalysisResult,
    pub host_files: Vec<String>,
    pub config_reads: Vec<(String, String)>,
}

/// Runs a rule's `impl(ctx)` function against pre-hydrated Starlark attributes and returns `RuleEvalOutput`.
pub fn eval_rule_impl<F>(
    rule: &RuleValue,
    owner: &ConfiguredLabel,
    attrs_builder: F,
    host: &dyn EvalHost,
) -> Result<RuleEvalOutput>
where
    F: for<'v> FnOnce(starlark::values::Heap<'v>) -> Result<Value<'v>>,
{
    let rule_id = rule.canonical_id()?;
    let collector = Arc::new(AnalysisCollector::new(owner.clone(), rule_id));
    let extra = EvalExtra::new(
        owner.target.repo.clone(),
        owner.target.package.clone(),
        None,
        host,
        false,
    );
    let providers = Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&extra);
        let attrs_val = attrs_builder(eval.heap())?;
        let ctx = StarlarkAnalysisCtx {
            label: StarlarkLabel::new(owner.target.clone(), None),
            collector: collector.clone(),
        };
        let ctx_val = eval.heap().alloc(RuleCtxWrapper { ctx, attrs_val });
        let returned_value = rule.impl_fn.call(&mut eval, &[ctx_val]).map_err(|err| {
            anyhow!(
                "rule '{}' failed for '{}': {err}",
                rule,
                owner.target.canonical()
            )
        })?;
        extract_providers(returned_value)
    })?;
    let actions = collector.actions.lock().clone();
    let maps = collector.maps.lock().clone();
    let dynamics = collector.dynamics.lock().clone();
    let host_files = collector.host_files.lock().clone();
    let config_reads = extra.config_reads.into_inner().into_iter().collect();
    Ok(RuleEvalOutput {
        analysis: AnalysisResult {
            providers,
            actions,
            maps,
            dynamics,
            incompatible: false,
        },
        host_files,
        config_reads,
    })
}

/// Helper invoking a `RuleValue` call inside a `BUILD` file to register a `TargetDecl`.
pub fn invoke_rule_decl<'v>(
    rule: &RuleValue,
    args: &Arguments<'v, '_>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let extra = require_eval_extra(eval)?;
    if !extra.is_build {
        return Err(starlark::Error::new_other(anyhow!(
            "rules can only be instantiated inside BUILD files"
        )));
    }
    let rule_id = rule.canonical_id().map_err(starlark::Error::new_other)?;
    let named = args.names_map()?;
    let mut raw_attrs = BTreeMap::new();
    for (key, val) in named {
        let converted = starlark_to_raw_attr(val).map_err(starlark::Error::new_other)?;
        raw_attrs.insert(key.as_str().to_string(), converted);
    }
    let name = match raw_attrs.remove("name") {
        Some(RawAttrValue::Str(text)) => text,
        _ => {
            return Err(starlark::Error::new_other(anyhow!(
                "rule '{}' requires a string 'name' attribute",
                rule_id.name
            )));
        }
    };
    let label = CanonicalLabel::new(extra.repo.clone(), &extra.package, &name)
        .map_err(starlark::Error::new_other)?;
    let visibility = parse_visibility(raw_attrs.remove("visibility"), &extra.repo)
        .map_err(starlark::Error::new_other)?;
    let target_compatible_with = raw_attrs.remove("target_compatible_with");
    for (attr_name, spec) in &rule.attrs {
        if raw_attrs.contains_key(attr_name) {
            continue;
        }
        if spec.has_default {
            raw_attrs.insert(
                attr_name.clone(),
                spec.default.clone().unwrap_or(RawAttrValue::None),
            );
            continue;
        }
        return Err(starlark::Error::new_other(anyhow!(
            "target '{}' missing required attribute '{attr_name}' for rule '{}'",
            label.canonical(),
            rule_id.name
        )));
    }
    let source_files = collect_declared_sources(&raw_attrs);
    let key = label.canonical();
    let mut targets = extra.targets.borrow_mut();
    if targets.contains_key(&key) {
        return Err(starlark::Error::new_other(anyhow!(
            "duplicate target '{key}' declared in package '{}'",
            extra.package
        )));
    }
    targets.insert(
        key,
        TargetDecl {
            label,
            rule: rule_id,
            is_test: rule.is_test,
            is_toolchain: rule.is_toolchain,
            visibility,
            target_compatible_with,
            attrs: raw_attrs,
            source_files,
        },
    );
    Ok(Value::new_none())
}

/// Extracts `EvalExtra` from `eval.extra`.
pub fn require_eval_extra<'v, 'a, 'e>(
    eval: &Evaluator<'v, 'a, 'e>,
) -> starlark::Result<&'a EvalExtra<'e>> {
    eval.extra
        .and_then(|any| any.downcast_ref::<EvalExtra<'e>>())
        .ok_or_else(|| starlark::Error::new_other(anyhow!("missing Weld evaluation context")))
}

/// Hydrates a `ProviderMap` into a list of Starlark `ProviderInstance`s on `heap`.
pub fn hydrate_provider_map<'v>(
    providers: &ProviderMap,
    heap: starlark::values::Heap<'v>,
) -> Value<'v> {
    let items: Vec<Value<'v>> = providers
        .iter()
        .map(|(id, fields)| {
            let pairs: Vec<(&str, Value<'v>)> = Vec::new();
            let _ = pairs;
            let _ = provider_value_to_starlark;
            heap.alloc(ProviderInstance::from_id(id.clone(), fields.clone()))
        })
        .collect();
    heap.alloc(items)
}

/// Extracts `(label, collector)` from either `StarlarkAnalysisCtx` or `RuleCtxWrapper`.
pub fn require_analysis_ctx(
    value: Value<'_>,
) -> starlark::Result<(CanonicalLabel, Arc<AnalysisCollector>)> {
    if let Some(wrapper) = value.downcast_ref::<RuleCtxWrapper<'_>>() {
        return Ok((
            wrapper.ctx.label.label.clone(),
            wrapper.ctx.collector.clone(),
        ));
    }
    if let Some(ctx) = value.downcast_ref::<StarlarkAnalysisCtx>() {
        return Ok((ctx.label.label.clone(), ctx.collector.clone()));
    }
    Err(starlark::Error::new_other(anyhow!(
        "expected analysis ctx, got '{}'",
        value.get_type()
    )))
}

#[derive(Debug, ProvidesStaticType, starlark::values::NoSerialize)]
struct RuleCtxWrapper<'v> {
    ctx: StarlarkAnalysisCtx,
    attrs_val: Value<'v>,
}

impl<'v> std::fmt::Display for RuleCtxWrapper<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.ctx)
    }
}

#[starlark::values::starlark_value(type = "analysis_ctx")]
impl<'v> starlark::values::StarlarkValue<'v> for RuleCtxWrapper<'v> {
    fn get_attr(&self, attribute: &str, heap: starlark::values::Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "label" => Some(heap.alloc(self.ctx.label.clone())),
            "attrs" => Some(self.attrs_val),
            "actions" => Some(heap.alloc(crate::starlark::actions_api::StarlarkActions {
                collector: self.ctx.collector.clone(),
            })),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: starlark::values::Heap<'v>) -> bool {
        matches!(attribute, "label" | "attrs" | "actions")
    }

    fn get_methods() -> Option<&'static starlark::environment::Methods> {
        // Delegate helper methods (_expand_cmd, _expand_env) via the inner StarlarkAnalysisCtx.
        StarlarkAnalysisCtx::get_methods()
    }
}

impl<'v> allocative::Allocative for RuleCtxWrapper<'v> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl<'v> starlark::values::AllocValue<'v> for RuleCtxWrapper<'v> {
    fn alloc_value(self, heap: starlark::values::Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

unsafe impl<'v> starlark::values::Trace<'v> for RuleCtxWrapper<'v> {
    fn trace(&mut self, tracer: &starlark::values::Tracer<'v>) {
        self.attrs_val.trace(tracer);
    }
}

struct NullEvalHost;

impl EvalHost for NullEvalHost {
    fn resolve_repo_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId> {
        bail!("unexpected repo alias '@{alias}' from '{from_repo}' in prelude")
    }

    fn read_config(&self, _section: &str, _key: &str) -> Option<String> {
        None
    }
}

struct ResolvedFileLoader<'a> {
    current_repo: &'a RepoId,
    current_package: &'a str,
    modules: &'a HashMap<(RepoId, String), FrozenModule>,
    host: &'a dyn EvalHost,
}

impl FileLoader for ResolvedFileLoader<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let (parsed_repo, rel_path) =
            resolve_bzl_load(path, self.current_repo, self.current_package)
                .map_err(starlark::Error::new_other)?;
        let resolved_repo = if parsed_repo == *self.current_repo {
            self.current_repo.clone()
        } else {
            self.host
                .resolve_repo_alias(self.current_repo, parsed_repo.as_str())
                .map_err(starlark::Error::new_other)?
        };
        self.modules
            .get(&(resolved_repo, rel_path.clone()))
            .cloned()
            .ok_or_else(|| {
                starlark::Error::new_other(anyhow!(
                    "loaded module '{path}' ({rel_path}) was not preloaded"
                ))
            })
    }
}

fn bzl_dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: true,
        enable_load_reexport: true,
        enable_top_level_stmt: true,
        enable_keyword_only_arguments: true,
        enable_f_strings: true,
        ..Dialect::Standard
    }
}

fn build_dialect() -> Dialect {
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

fn stamp_module_exports(module: &Module, repo: &RepoId, bzl_path: &str) {
    for name in module.names() {
        let export_name = name.as_str();
        if export_name.starts_with('_') {
            continue;
        }
        let Some(val) = module.get(export_name) else {
            continue;
        };
        if let Some(rule) = val.downcast_ref::<RuleValue>() {
            rule.stamp_id(RuleId {
                repo: repo.clone(),
                bzl_path: bzl_path.to_string(),
                name: export_name.to_string(),
            });
        } else if let Some(provider) = val.downcast_ref::<ProviderType>() {
            provider.stamp_id(CanonicalProviderId {
                repo: repo.clone(),
                bzl_path: bzl_path.to_string(),
                name: export_name.to_string(),
            });
        }
    }
}

fn extract_providers(value: Value<'_>) -> Result<ProviderMap> {
    let mut map = ProviderMap::new();
    let Some(list) = ListRef::from_value(value) else {
        bail!(
            "rule implementation must return a list of providers, got '{}'",
            value.get_type()
        );
    };
    for item in list.iter() {
        let Some(instance) = item.downcast_ref::<ProviderInstance>() else {
            bail!(
                "rule return list must contain provider instances, got '{}'",
                item.get_type()
            );
        };
        map.insert(instance.id()?, instance.fields.clone());
    }
    Ok(map)
}

fn parse_visibility(raw: Option<RawAttrValue>, owner_repo: &RepoId) -> Result<Visibility> {
    let Some(val) = raw else {
        return Ok(Visibility::Private);
    };
    match val {
        RawAttrValue::None => Ok(Visibility::Private),
        RawAttrValue::List(items) => {
            let mut patterns = Vec::with_capacity(items.len());
            for item in items {
                let RawAttrValue::Str(text) = item else {
                    bail!("visibility entries must be strings");
                };
                if text == "PUBLIC" {
                    return Ok(Visibility::Public);
                }
                patterns.push(text);
            }
            let vis = Visibility::Patterns(patterns);
            vis.validate(owner_repo)?;
            Ok(vis)
        }
        other => bail!("visibility must be a list of strings, got {other:?}"),
    }
}

fn collect_declared_sources(attrs: &BTreeMap<String, RawAttrValue>) -> Vec<String> {
    let mut sources = BTreeSet::new();
    for key in ["src", "srcs", "tools"] {
        if let Some(val) = attrs.get(key) {
            collect_source_strings(val, &mut sources);
        }
    }
    sources.into_iter().collect()
}

fn collect_source_strings(raw: &RawAttrValue, out: &mut BTreeSet<String>) {
    match raw {
        RawAttrValue::Str(text)
            if !text.starts_with(':')
                && !text.starts_with("//")
                && !text.starts_with('@')
                && !text.starts_with('/') =>
        {
            out.insert(text.clone());
        }
        RawAttrValue::List(items) => {
            for item in items {
                collect_source_strings(item, out);
            }
        }
        _ => {}
    }
}

/// Helper converting a `ProviderValue` to `JsonValue` for dynamic callbacks.
pub fn dynamic_provider_args_to_json(
    args: &BTreeMap<String, ProviderValue>,
) -> Result<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for (k, v) in args {
        map.insert(
            k.clone(),
            crate::starlark::value_conv::provider_value_to_json(v)?,
        );
    }
    Ok(serde_json::Value::Object(map))
}
