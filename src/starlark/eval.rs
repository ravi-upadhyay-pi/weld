use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::environment::FrozenModule;
use starlark::environment::Globals;
use starlark::environment::Module;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::eval::FileLoader;
use starlark::syntax::AstModule;
use starlark::values::Heap;
use starlark::values::OwnedFrozenValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::Dict;
use starlark::values::list::ListRef;
use starlark::values::structs::AllocStruct;

use crate::changes::observe_dirs_batch;
use crate::model::ActionSpec;
use crate::model::AnalysisResult;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::DirObservation;
use crate::model::DynamicSpec;
use crate::model::MapSpec;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::RuleId;
use crate::model::TSetNode;
use crate::model::TargetDecl;
use crate::model::Visibility;
use crate::model::label::resolve_bzl_load;
use crate::starlark::actions::AnalysisCollector;
use crate::starlark::analysis_ctx::StarlarkAnalysisCtx;
use crate::starlark::artifact::DynamicInputArtifact;
use crate::starlark::artifact::StarlarkArtifact;
use crate::starlark::artifact::StarlarkLabel;
use crate::starlark::attr_schema::AttrKind;
use crate::starlark::bzl_exports::ParsedLoad;
use crate::starlark::conv_attr::provider_value_to_starlark;
use crate::starlark::conv_attr::starlark_to_raw_attr;
use crate::starlark::conv_cmd_json::json_to_starlark;
use crate::starlark::glob::run_glob_with_observer;
use crate::starlark::globals::build_dialect;
use crate::starlark::globals::build_globals;
use crate::starlark::globals::bzl_dialect;
use crate::starlark::globals::bzl_globals;
use crate::starlark::providers::ProviderInstance;
use crate::starlark::providers::ProviderType;
use crate::starlark::rule_types::FrozenFuncHolder;
use crate::starlark::rule_types::RuleValue;

pub(crate) const CALLBACK_SLOT_PREFIX: &str = "__weld_cb_";

const RESERVED_RULE_ATTRS: &[&str] = &[
    "name",
    "visibility",
    "target_compatible_with",
    "exec_compatible_with",
    "tags",
];

/// Result of evaluating one `BUILD` file.
pub struct BuildEvalOutput {
    pub targets: BTreeMap<String, TargetDecl>,
    pub observed_dirs: Vec<String>,
    pub config_reads: Vec<(Option<RepoId>, String, String)>,
}

/// Result of evaluating a rule implementation function.
pub struct RuleEvalOutput {
    pub analysis: AnalysisResult,
    pub tset_nodes: Vec<(String, Arc<TSetNode>)>,
    pub host_files: Vec<String>,
    pub config_reads: Vec<(Option<RepoId>, String, String)>,
}

/// Result of evaluating a `dynamic_output` callback.
pub struct DynamicEvalOutput {
    pub actions: Vec<ActionSpec>,
    pub tset_nodes: Vec<(String, Arc<TSetNode>)>,
    pub host_files: Vec<String>,
    pub config_reads: Vec<(Option<RepoId>, String, String)>,
}

/// Callback trait resolving repo aliases, root repo display name, config values, and callbacks.
pub trait EvalHost {
    fn resolve_repo_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId>;
    fn read_config(&self, section: &str, key: &str) -> Option<String>;
    fn read_repo_config(&self, _repo: &RepoId, section: &str, key: &str) -> Option<String> {
        self.read_config(section, key)
    }
    fn observe_dirs_batch(
        &self,
        repo_root: &Path,
        packages: &[String],
    ) -> Result<Vec<DirObservation>> {
        observe_dirs_batch(repo_root, packages)
    }
    fn root_repo_name(&self) -> &str {
        ""
    }
    fn get_tset_node(&self, _node_id: &str) -> Option<Arc<TSetNode>> {
        None
    }
    fn resolve_callback(
        &self,
        _owner_repo: &RepoId,
        _owner_bzl: &str,
        _func: Value<'_>,
    ) -> Option<(RepoId, String, String)> {
        None
    }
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
    pub config_reads: RefCell<BTreeSet<(Option<RepoId>, String, String)>>,
    pub pending_callables: RefCell<Vec<(String, Arc<FrozenFuncHolder>)>>,
    pub pending_tset_nodes: RefCell<BTreeMap<String, Arc<TSetNode>>>,
    pub pending_tset_order: RefCell<Vec<String>>,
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
            pending_tset_nodes: RefCell::new(BTreeMap::new()),
            pending_tset_order: RefCell::new(Vec::new()),
            is_build,
        }
    }

    /// Stages a newly constructed `TSetNode` in topological creation order for post-analysis persistence.
    pub fn register_tset_node(&self, node_id: String, node: TSetNode) {
        let mut map = self.pending_tset_nodes.borrow_mut();
        if !map.contains_key(&node_id) {
            map.insert(node_id.clone(), Arc::new(node));
            self.pending_tset_order.borrow_mut().push(node_id);
        }
    }

    /// Resolves a `TSetNode` from nodes created in this evaluation or upstream `GraphStore` storage.
    pub fn resolve_tset_node(&self, node_id: &str) -> Option<Arc<TSetNode>> {
        self.pending_tset_nodes
            .borrow()
            .get(node_id)
            .cloned()
            .or_else(|| self.host.get_tset_node(node_id))
    }

    /// Drains newly constructed `TSetNode`s in creation (topological) order.
    pub fn take_pending_tset_nodes(&self) -> Vec<(String, Arc<TSetNode>)> {
        let mut map = self.pending_tset_nodes.borrow_mut();
        let mut order = self.pending_tset_order.borrow_mut();
        let mut out = Vec::with_capacity(order.len());
        for id in order.drain(..) {
            if let Some(node) = map.remove(&id) {
                out.push((id, node));
            }
        }
        out
    }

    /// Allocates a module-private slot name to preserve a callable across module freezing.
    pub fn register_pending_callable(&self, holder: Arc<FrozenFuncHolder>) -> String {
        let mut pending = self.pending_callables.borrow_mut();
        let slot_name = format!("{CALLBACK_SLOT_PREFIX}{}", pending.len());
        pending.push((slot_name.clone(), holder));
        slot_name
    }

    /// Binds every captured callable holder to its frozen value and owning heap ref.
    pub fn bind_frozen_callables(&self, frozen: &FrozenModule) -> Result<()> {
        for (slot_name, holder) in self.pending_callables.borrow().iter() {
            let owned = frozen
                .get(slot_name)
                .map_err(|err| anyhow!("missing frozen callback '{slot_name}': {err}"))?;
            if owned.value().unpack_frozen().is_none() {
                bail!("callback '{slot_name}' was not frozen");
            }
            holder.bind(owned);
        }
        Ok(())
    }

    /// Returns the active repository ID.
    pub fn repo(&self) -> &RepoId {
        &self.repo
    }

    /// Returns the display repo name (declared `[repo] name` for root repo).
    pub fn display_repo_name(&self) -> &str {
        if self.repo.is_root() {
            return self.host.root_repo_name();
        }
        self.repo.as_str()
    }

    /// Returns the active package path.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Reads a repo-scoped configuration value (root/CLI overrides take precedence) and records the edge.
    pub fn read_config(&self, section: &str, key: &str) -> Option<String> {
        self.config_reads.borrow_mut().insert((
            Some(self.repo.clone()),
            section.to_string(),
            key.to_string(),
        ));
        self.host.read_repo_config(&self.repo, section, key)
    }

    /// Reads a root+CLI configuration value and records the `(None, section, key)` observation.
    pub fn read_root_config(&self, section: &str, key: &str) -> Option<String> {
        self.config_reads
            .borrow_mut()
            .insert((None, section.to_string(), key.to_string()));
        self.host.read_config(section, key)
    }

    /// Executes a package-boundary-aware `glob()` and records every observed directory.
    pub fn run_glob(&self, include: &[String], exclude: &[String]) -> Result<Vec<String>> {
        let root = self
            .repo_root
            .as_deref()
            .ok_or_else(|| anyhow!("glob() is only available inside BUILD files"))?;
        let res = run_glob_with_observer(root, &self.package, include, exclude, &|dir, pkgs| {
            self.host.observe_dirs_batch(dir, pkgs)
        })?;
        self.observed_dirs.borrow_mut().extend(res.observed_dirs);
        Ok(res.files)
    }

    fn take_config_reads(&self) -> Vec<(Option<RepoId>, String, String)> {
        mem::take(&mut *self.config_reads.borrow_mut())
            .into_iter()
            .collect()
    }
}

/// Parses a `.bzl` or `BUILD` file and resolves every `load(...)` target and imported symbol pair.
pub fn parse_module(
    display_name: &str,
    source: &str,
    current_repo: &RepoId,
    package: &str,
    is_bzl: bool,
    host: &dyn EvalHost,
) -> Result<(AstModule, Vec<ParsedLoad>)> {
    let dialect = if is_bzl {
        bzl_dialect()
    } else {
        build_dialect()
    };
    let ast = AstModule::parse(display_name, source.to_string(), &dialect)
        .map_err(|err| anyhow!("{err}"))?;
    let mut loads = Vec::new();
    for load in ast.loads() {
        let (repo, path) = resolve_load_target(load.module_id, current_repo, package, host)?;
        let symbols = load
            .symbols
            .into_iter()
            .map(|(local, remote)| (local.to_string(), remote.to_string()))
            .collect();
        loads.push(ParsedLoad {
            repo,
            path,
            symbols,
        });
    }
    Ok((ast, loads))
}

/// Evaluates and freezes a `.bzl` module, stamping canonical IDs onto all top-level rules and providers.
pub fn eval_bzl_module(
    repo: &RepoId,
    bzl_path: &str,
    package: &str,
    ast: AstModule,
    loaded_modules: &HashMap<(RepoId, String), FrozenModule>,
    host: &dyn EvalHost,
) -> Result<(FrozenModule, Vec<(Option<RepoId>, String, String)>)> {
    let (frozen, _, config_reads) =
        eval_bzl_module_with_names(repo, bzl_path, package, ast, loaded_modules, host)?;
    Ok((frozen, config_reads))
}

/// Evaluates and freezes a `.bzl` module, returning all top-level binding names (including private).
pub fn eval_bzl_module_with_names(
    repo: &RepoId,
    bzl_path: &str,
    package: &str,
    ast: AstModule,
    loaded_modules: &HashMap<(RepoId, String), FrozenModule>,
    host: &dyn EvalHost,
) -> Result<(
    FrozenModule,
    Vec<String>,
    Vec<(Option<RepoId>, String, String)>,
)> {
    let loader = ResolvedFileLoader {
        current_repo: repo,
        current_package: package,
        modules: loaded_modules,
        host,
    };
    eval_bzl_with_globals(
        repo,
        bzl_path,
        package,
        ast,
        bzl_globals(),
        Some(&loader),
        host,
    )
}

/// Parses a JSON data file into a frozen Starlark module exporting `value`.
pub fn eval_json_module(source: &str) -> Result<FrozenModule> {
    let parsed: JsonValue = serde_json::from_str(source)?;
    Module::with_temp_heap(|module| {
        module.set("value", json_to_starlark(&parsed, module.heap()));
        module.freeze().map_err(|err| anyhow!("{err:?}"))
    })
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
    eval_module_with_loader(ast, build_globals(), Some(&loader), &extra, |_| Ok(()))?;
    let config_reads = extra.take_config_reads();
    Ok(BuildEvalOutput {
        targets: extra.targets.into_inner(),
        observed_dirs: extra.observed_dirs.into_inner().into_iter().collect(),
        config_reads,
    })
}

/// Runs a rule's `impl(ctx)` function against pre-hydrated Starlark attributes and returns `RuleEvalOutput`.
pub fn eval_rule_impl<F>(
    rule: &RuleValue,
    owner: &ConfiguredLabel,
    bzl_module: Option<FrozenModule>,
    attrs_builder: F,
    host: &dyn EvalHost,
) -> Result<RuleEvalOutput>
where
    F: for<'v> FnOnce(Heap<'v>) -> Result<Value<'v>>,
{
    let collector = Arc::new(AnalysisCollector::new(
        owner.clone(),
        rule.canonical_id()?,
        bzl_module,
    ));
    let (providers, output) =
        run_analysis_eval(owner, collector, host, attrs_builder, |eval, ctx_val| {
            let returned_value = rule.impl_fn.call(eval, &[ctx_val]).map_err(|err| {
                anyhow!(
                    "rule '{}' failed for '{}': {err}",
                    rule,
                    owner.target.canonical()
                )
            })?;
            extract_providers(returned_value)
        })?;
    Ok(RuleEvalOutput {
        analysis: AnalysisResult {
            providers,
            actions: output.actions,
            maps: output.maps,
            dynamics: output.dynamics,
            incompatible: false,
            has_transitive_validations: false,
        },
        tset_nodes: output.tset_nodes,
        host_files: output.host_files,
        config_reads: output.config_reads,
    })
}

/// Executes a `dynamic_output` callback with materialized input handles and declared outputs.
#[allow(clippy::too_many_arguments)]
pub fn eval_dynamic_callback(
    owner: &ConfiguredLabel,
    rule_id: RuleId,
    bzl_module: FrozenModule,
    callback: OwnedFrozenValue,
    inputs: &[(ArtifactId, String)],
    outputs: &[ArtifactId],
    captured_args: &BTreeMap<String, ProviderValue>,
    next_action_idx: u32,
    host: &dyn EvalHost,
) -> Result<DynamicEvalOutput> {
    let collector = Arc::new(AnalysisCollector::for_dynamic(
        owner.clone(),
        rule_id,
        Some(bzl_module),
        next_action_idx,
    ));
    let frozen_func = callback
        .value()
        .unpack_frozen()
        .ok_or_else(|| anyhow!("dynamic_output callback is not frozen"))?;
    let ((), output) = run_analysis_eval(
        owner,
        collector,
        host,
        |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
        |eval, ctx_val| {
            let heap = eval.heap();
            let mut artifacts_dict = Dict::default();
            for (id, content) in inputs {
                insert_artifact_entry(
                    &mut artifacts_dict,
                    heap,
                    id,
                    heap.alloc(DynamicInputArtifact::new(id.clone(), content.clone())),
                )?;
            }
            let mut outputs_dict = Dict::default();
            for id in outputs {
                let artifact = heap.alloc(StarlarkArtifact::new(id.clone()));
                insert_artifact_entry(&mut outputs_dict, heap, id, artifact)?;
            }
            let pos_args = [
                ctx_val,
                heap.alloc(artifacts_dict),
                heap.alloc(outputs_dict),
            ];
            let named: Vec<(&str, Value<'_>)> = captured_args
                .iter()
                .map(|(k, v)| (k.as_str(), provider_value_to_starlark(v, heap)))
                .collect();
            eval.eval_function(frozen_func.to_value(), &pos_args, &named)
                .map_err(|err| anyhow!("dynamic_output callback failed: {err}"))?;
            Ok(())
        },
    )?;
    Ok(DynamicEvalOutput {
        actions: output.actions,
        tset_nodes: output.tset_nodes,
        host_files: output.host_files,
        config_reads: output.config_reads,
    })
}

/// Invokes a `RuleValue` call inside a `BUILD` file to register a validated `TargetDecl`.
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
    args.no_positional_args(eval.heap())?;
    let named = args.names_map()?;
    let mut raw_attrs = BTreeMap::new();
    for (key, val) in named {
        let key_name = key.as_str();
        if !rule.attrs.contains_key(key_name) && !RESERVED_RULE_ATTRS.contains(&key_name) {
            return Err(starlark::Error::new_other(anyhow!(
                "unknown attribute '{key_name}' for rule '{}'",
                rule_id.name
            )));
        }
        let converted = starlark_to_raw_attr(val).map_err(starlark::Error::new_other)?;
        raw_attrs.insert(key_name.to_string(), converted);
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
    let visibility = parse_visibility(raw_attrs.remove("visibility"), &extra.repo, extra.host)
        .map_err(starlark::Error::new_other)?;
    let target_compatible_with = raw_attrs.remove("target_compatible_with");
    let exec_compatible_with = raw_attrs.remove("exec_compatible_with");
    raw_attrs.remove("tags");
    for (attr_name, spec) in &rule.attrs {
        if raw_attrs.contains_key(attr_name) {
            continue;
        }
        if let Some(default) = &spec.default {
            raw_attrs.insert(attr_name.clone(), default.clone());
            continue;
        }
        if is_toolchain_dep_kind(&spec.kind) {
            continue;
        }
        return Err(starlark::Error::new_other(anyhow!(
            "target '{}' missing required attribute '{attr_name}' for rule '{}'",
            label.canonical(),
            rule_id.name
        )));
    }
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
            exec_compatible_with,
            attrs: raw_attrs,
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

pub(crate) struct NullEvalHost;

impl EvalHost for NullEvalHost {
    fn resolve_repo_alias(&self, from_repo: &RepoId, alias: &str) -> Result<RepoId> {
        bail!("unexpected repo alias '@{alias}' from '{from_repo}' in prelude")
    }

    fn read_config(&self, _section: &str, _key: &str) -> Option<String> {
        None
    }
}

pub(crate) fn eval_bzl_with_globals(
    repo: &RepoId,
    bzl_path: &str,
    package: &str,
    ast: AstModule,
    globals: &Globals,
    loader: Option<&dyn FileLoader>,
    host: &dyn EvalHost,
) -> Result<(
    FrozenModule,
    Vec<String>,
    Vec<(Option<RepoId>, String, String)>,
)> {
    let extra = EvalExtra::new(repo.clone(), package.to_string(), None, host, false);
    let (frozen, all_names) = eval_module_with_loader(ast, globals, loader, &extra, |module| {
        let all_names: Vec<String> = module
            .names_and_visibilities()
            .filter_map(|(name, _)| {
                let text = name.as_str();
                (!text.starts_with(CALLBACK_SLOT_PREFIX)).then(|| text.to_string())
            })
            .collect();
        let frozen = module.freeze().map_err(|err| anyhow!("{err:?}"))?;
        Ok((frozen, all_names))
    })?;
    extra.bind_frozen_callables(&frozen)?;
    stamp_frozen_exports(&frozen, &all_names, repo, bzl_path);
    Ok((frozen, all_names, extra.take_config_reads()))
}

struct AnalysisEvalOutput {
    actions: Vec<ActionSpec>,
    maps: Vec<MapSpec>,
    dynamics: Vec<DynamicSpec>,
    tset_nodes: Vec<(String, Arc<TSetNode>)>,
    host_files: Vec<String>,
    config_reads: Vec<(Option<RepoId>, String, String)>,
}

fn eval_module_with_loader<T>(
    ast: AstModule,
    globals: &Globals,
    loader: Option<&dyn FileLoader>,
    extra: &EvalExtra<'_>,
    finish: impl FnOnce(Module<'_>) -> Result<T>,
) -> Result<T> {
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        if let Some(file_loader) = loader {
            eval.set_loader(file_loader);
        }
        eval.extra = Some(extra);
        eval.eval_module(ast, globals)
            .map_err(|err| anyhow!("{err}"))?;
        drop(eval);
        finish(module)
    })
}

fn run_analysis_eval<T>(
    owner: &ConfiguredLabel,
    collector: Arc<AnalysisCollector>,
    host: &dyn EvalHost,
    attrs_builder: impl for<'v> FnOnce(Heap<'v>) -> Result<Value<'v>>,
    body: impl for<'v> FnOnce(&mut Evaluator<'v, '_, '_>, Value<'v>) -> Result<T>,
) -> Result<(T, AnalysisEvalOutput)> {
    let extra = EvalExtra::new(
        owner.target.repo.clone(),
        owner.target.package.clone(),
        None,
        host,
        false,
    );
    let result = Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&extra);
        let attrs_val = attrs_builder(eval.heap())?;
        let ctx_val = eval.heap().alloc(StarlarkAnalysisCtx::new(
            StarlarkLabel::with_root_repo_name(owner.target.clone(), None, host.root_repo_name()),
            attrs_val,
            collector.clone(),
        ));
        body(&mut eval, ctx_val)
    })?;
    Ok((
        result,
        AnalysisEvalOutput {
            actions: mem::take(&mut *collector.actions.lock()),
            maps: mem::take(&mut *collector.maps.lock()),
            dynamics: mem::take(&mut *collector.dynamics.lock()),
            tset_nodes: extra.take_pending_tset_nodes(),
            host_files: mem::take(&mut *collector.host_files.lock()),
            config_reads: extra.take_config_reads(),
        },
    ))
}

fn insert_artifact_entry<'v>(
    dict: &mut Dict<'v>,
    heap: Heap<'v>,
    id: &ArtifactId,
    value: Value<'v>,
) -> Result<()> {
    let key = heap
        .alloc(StarlarkArtifact::new(id.clone()))
        .get_hashed()
        .map_err(|err| anyhow!("{err}"))?;
    dict.insert_hashed(key, value);
    Ok(())
}

fn stamp_frozen_exports(frozen: &FrozenModule, names: &[String], repo: &RepoId, bzl_path: &str) {
    for export_name in names {
        if let Ok((owned, _)) = frozen.get_any_visibility(export_name) {
            stamp_binding_value(owned.value(), export_name, repo, bzl_path);
        }
    }
}

fn resolve_load_target(
    raw: &str,
    current_repo: &RepoId,
    current_package: &str,
    host: &dyn EvalHost,
) -> Result<(RepoId, String)> {
    let (parsed_repo, rel_path) = resolve_bzl_load(raw, current_repo, current_package)?;
    let resolved_repo = if parsed_repo == *current_repo {
        current_repo.clone()
    } else {
        host.resolve_repo_alias(current_repo, parsed_repo.as_str())?
    };
    Ok((resolved_repo, rel_path))
}

fn stamp_binding_value(val: Value<'_>, export_name: &str, repo: &RepoId, bzl_path: &str) {
    if export_name.starts_with(CALLBACK_SLOT_PREFIX) {
        return;
    }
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

struct ResolvedFileLoader<'a> {
    current_repo: &'a RepoId,
    current_package: &'a str,
    modules: &'a HashMap<(RepoId, String), FrozenModule>,
    host: &'a dyn EvalHost,
}

impl FileLoader for ResolvedFileLoader<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let (resolved_repo, rel_path) =
            resolve_load_target(path, self.current_repo, self.current_package, self.host)
                .map_err(starlark::Error::new_other)?;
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

fn is_toolchain_dep_kind(kind: &AttrKind) -> bool {
    match kind {
        AttrKind::ToolchainDep { .. } => true,
        AttrKind::Option(inner) => is_toolchain_dep_kind(inner),
        _ => false,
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

fn parse_visibility(
    raw: Option<RawAttrValue>,
    owner_repo: &RepoId,
    host: &dyn EvalHost,
) -> Result<Visibility> {
    let items = match raw {
        None | Some(RawAttrValue::None) => return Ok(Visibility::Private),
        Some(RawAttrValue::List(items)) => items,
        Some(other) => bail!("visibility must be a list of strings, got {other:?}"),
    };
    let mut has_public = false;
    let mut patterns = Vec::with_capacity(items.len());
    for item in items {
        let RawAttrValue::Str(text) = item else {
            bail!("visibility entries must be strings");
        };
        let trimmed = text.trim();
        if trimmed == "PUBLIC" {
            has_public = true;
            continue;
        }
        patterns.push(resolve_visibility_pattern(trimmed, owner_repo, host)?);
    }
    let vis = Visibility::Patterns(patterns);
    vis.validate(owner_repo)?;
    if has_public {
        return Ok(Visibility::Public);
    }
    Ok(vis)
}

fn resolve_visibility_pattern(
    raw: &str,
    owner_repo: &RepoId,
    host: &dyn EvalHost,
) -> Result<String> {
    let Some(after_at) = raw.strip_prefix('@') else {
        return Ok(raw.to_string());
    };
    let Some((alias, rest)) = after_at.split_once("//") else {
        return Ok(raw.to_string());
    };
    let resolved = if alias == owner_repo.as_str() {
        owner_repo.clone()
    } else {
        host.resolve_repo_alias(owner_repo, alias)?
    };
    Ok(format!("{resolved}//{rest}"))
}
