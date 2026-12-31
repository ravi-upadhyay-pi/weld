use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use anyhow::bail;
use starlark::any::ProvidesStaticType;
use starlark::environment::FrozenModule;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::eval::FileLoader;
use starlark::starlark_module;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;

use crate::changes::observe_dir;
use crate::label::LabelRef;
use crate::label::TargetLabel;
use crate::label::normalize_rel_path;
use crate::label::resolve_bzl_load;
use crate::label::resolve_package_path;
use crate::model::TargetDecl;

/// Output of evaluating a single `BUILD` file.
pub struct BuildEvalOutput {
    pub targets: BTreeMap<String, TargetDecl>,
    pub observed_dirs: Vec<String>,
}

/// Parses a `.bzl` or `BUILD` source and returns its AST plus canonicalized repo-relative loads.
pub fn parse_module(
    display_name: &str,
    source: &str,
    package: &str,
    is_bzl: bool,
) -> Result<(AstModule, Vec<String>)> {
    let dialect = if is_bzl {
        bzl_dialect()
    } else {
        build_dialect()
    };
    let ast = AstModule::parse(display_name, source.to_string(), &dialect)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let mut loads = BTreeSet::new();
    for load in ast.loads() {
        let resolved = resolve_bzl_load(load.module_id, package)?;
        loads.insert(resolved);
    }
    Ok((ast, loads.into_iter().collect()))
}

/// Evaluates and freezes a `.bzl` module against already-loaded `.bzl` dependencies.
pub fn eval_bzl_module(
    ast: AstModule,
    package: &str,
    loaded_modules: &HashMap<String, FrozenModule>,
) -> Result<FrozenModule> {
    let globals = build_globals();
    let loader = ResolvedFileLoader {
        current_package: package,
        modules: loaded_modules,
    };
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&loader);
        eval.eval_module(ast, &globals)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        drop(eval);
        module.freeze().map_err(|err| anyhow::anyhow!("{err:?}"))
    })
}

/// Evaluates a declarative `BUILD` file and collects declared targets and dir observations.
pub fn eval_build_file(
    ast: AstModule,
    repo_root: &Path,
    package: &str,
    loaded_modules: &HashMap<String, FrozenModule>,
) -> Result<BuildEvalOutput> {
    let globals = build_globals();
    let loader = ResolvedFileLoader {
        current_package: package,
        modules: loaded_modules,
    };
    let ctx = BuildContext {
        repo_root: repo_root.to_path_buf(),
        package: package.to_string(),
        targets: RefCell::new(BTreeMap::new()),
        observed_dirs: RefCell::new(BTreeSet::new()),
    };
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&loader);
        eval.extra = Some(&ctx);
        eval.eval_module(ast, &globals)
            .map(|_| ())
            .map_err(|err| anyhow::anyhow!("{err}"))
    })?;
    Ok(BuildEvalOutput {
        targets: ctx.targets.into_inner(),
        observed_dirs: ctx.observed_dirs.into_inner().into_iter().collect(),
    })
}

fn bzl_dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: true,
        enable_load_reexport: false,
        enable_top_level_stmt: false,
        ..Dialect::Standard
    }
}

fn build_dialect() -> Dialect {
    Dialect {
        enable_def: false,
        enable_lambda: false,
        enable_load: true,
        enable_load_reexport: false,
        enable_top_level_stmt: false,
        ..Dialect::Standard
    }
}

fn build_globals() -> Globals {
    GlobalsBuilder::standard().with(weld_builtins).build()
}

struct ResolvedFileLoader<'a> {
    current_package: &'a str,
    modules: &'a HashMap<String, FrozenModule>,
}

impl FileLoader for ResolvedFileLoader<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let resolved =
            resolve_bzl_load(path, self.current_package).map_err(starlark::Error::new_other)?;
        self.modules.get(&resolved).cloned().ok_or_else(|| {
            starlark::Error::new_other(anyhow::anyhow!(
                "loaded module '{resolved}' (from '{path}') was not prepared"
            ))
        })
    }
}

#[derive(Debug, ProvidesStaticType)]
struct BuildContext {
    repo_root: PathBuf,
    package: String,
    targets: RefCell<BTreeMap<String, TargetDecl>>,
    observed_dirs: RefCell<BTreeSet<String>>,
}

impl BuildContext {
    fn register(&self, decl: TargetDecl) -> starlark::Result<NoneType> {
        let key = decl.label().to_string();
        let mut map = self.targets.borrow_mut();
        if map.contains_key(&key) {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "duplicate target declaration '{key}'"
            )));
        }
        map.insert(key, decl);
        Ok(NoneType)
    }

    fn make_label(&self, name: &str) -> starlark::Result<String> {
        TargetLabel::new(&self.package, name)
            .map(|label| label.canonical())
            .map_err(starlark::Error::new_other)
    }

    fn resolve_src(&self, raw: &str) -> starlark::Result<String> {
        resolve_package_path(&self.package, raw).map_err(starlark::Error::new_other)
    }

    fn resolve_label_ref(&self, raw: &str) -> starlark::Result<String> {
        let parsed = LabelRef::parse(raw, &self.package).map_err(starlark::Error::new_other)?;
        match parsed.subtarget {
            Some(sub) => Ok(format!("{}[{sub}]", parsed.label.canonical())),
            None => Ok(parsed.label.canonical()),
        }
    }

    fn resolve_tool_ref(&self, raw: &str) -> starlark::Result<String> {
        if let Some(inner) = raw
            .strip_prefix("$(location ")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let resolved = self.resolve_tool_ref(inner.trim())?;
            return Ok(format!("$(location {resolved})"));
        }
        if raw.starts_with("//") || raw.starts_with(':') {
            return self.resolve_label_ref(raw);
        }
        if raw.starts_with('/') {
            return Ok(raw.to_string());
        }
        self.resolve_src(raw)
    }

    fn run_glob(&self, include: &[String], exclude: &[String]) -> Result<Vec<String>> {
        let mut files = Vec::new();
        let pkg_dir = if self.package.is_empty() {
            self.repo_root.clone()
        } else {
            self.repo_root.join(&self.package)
        };
        let mut stack = vec![String::new()];
        while let Some(rel_dir) = stack.pop() {
            let repo_dir = join_repo_rel(&self.package, &rel_dir);
            // Observe visited and skipped subpackage dirs so adding, removing, or ignoring BUILD invalidates this glob.
            self.observed_dirs.borrow_mut().insert(repo_dir.clone());
            let obs = observe_dir(&self.repo_root, &repo_dir)?;
            if !obs.exists || (!rel_dir.is_empty() && obs.has_build_file) {
                continue;
            }
            let abs_dir = if rel_dir.is_empty() {
                pkg_dir.clone()
            } else {
                pkg_dir.join(&rel_dir)
            };
            for entry in obs.entries {
                if fs::symlink_metadata(abs_dir.join(&entry.name))?
                    .file_type()
                    .is_symlink()
                {
                    bail!("symlinks are not supported inside globbed directory '{repo_dir}'");
                }
                let child_rel = join_repo_rel(&rel_dir, &entry.name);
                if entry.is_dir {
                    stack.push(child_rel);
                    continue;
                }
                if include.iter().any(|pat| glob_matches(pat, &child_rel))
                    && !exclude.iter().any(|pat| glob_matches(pat, &child_rel))
                {
                    files.push(child_rel);
                }
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

fn require_build_ctx<'v, 'a>(eval: &Evaluator<'v, 'a, '_>) -> starlark::Result<&'a BuildContext> {
    eval.extra
        .and_then(|extra| extra.downcast_ref::<BuildContext>())
        .ok_or_else(|| {
            starlark::Error::new_other(anyhow::anyhow!(
                "rule and glob calls are only valid while evaluating a BUILD file"
            ))
        })
}

#[starlark_module]
fn weld_builtins(builder: &mut GlobalsBuilder) {
    fn glob(
        include: UnpackList<String>,
        #[starlark(default = UnpackList::default())] exclude: UnpackList<String>,
        eval: &mut Evaluator,
    ) -> starlark::Result<Vec<String>> {
        let ctx = require_build_ctx(eval)?;
        ctx.run_glob(&include.items, &exclude.items)
            .map_err(starlark::Error::new_other)
    }

    fn export_file(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] src: String,
        #[starlark(require = named, default = false)] executable: bool,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        let label = ctx.make_label(&name)?;
        let resolved_src = ctx.resolve_src(&src)?;
        ctx.register(TargetDecl::ExportFile {
            label,
            src: resolved_src,
            executable,
        })
    }

    fn filegroup(
        #[starlark(require = named)] name: String,
        #[starlark(require = named, default = UnpackList::default())] srcs: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] deps: UnpackList<String>,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        let label = ctx.make_label(&name)?;
        let resolved_srcs = srcs
            .items
            .iter()
            .map(|s| ctx.resolve_src(s))
            .collect::<starlark::Result<Vec<_>>>()?;
        let resolved_deps = deps
            .items
            .iter()
            .map(|d| ctx.resolve_label_ref(d))
            .collect::<starlark::Result<Vec<_>>>()?;
        ctx.register(TargetDecl::Filegroup {
            label,
            srcs: resolved_srcs,
            deps: resolved_deps,
        })
    }

    fn alias(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] actual: String,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        let label = ctx.make_label(&name)?;
        let resolved_actual = ctx.resolve_label_ref(&actual)?;
        ctx.register(TargetDecl::Alias {
            label,
            actual: resolved_actual,
        })
    }

    // Mirrors BUILD genrule attributes directly; starlark_module emits the wrapper fn.
    #[allow(clippy::too_many_arguments)]
    fn genrule(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] outs: UnpackList<String>,
        #[starlark(require = named)] cmd: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] srcs: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] deps: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] tools: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())] env: UnpackDictEntries<
            String,
            String,
        >,
        #[starlark(require = named, default = false)] executable: bool,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        if outs.items.is_empty() {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "genrule '{name}' requires at least one output"
            )));
        }
        if cmd.items.is_empty() {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "genrule '{name}' requires a non-empty argv cmd list"
            )));
        }
        let label = ctx.make_label(&name)?;
        let norm_outs = validate_outs(&outs.items).map_err(starlark::Error::new_other)?;
        let resolved_srcs = srcs
            .items
            .iter()
            .map(|s| ctx.resolve_src(s))
            .collect::<starlark::Result<Vec<_>>>()?;
        let resolved_deps = deps
            .items
            .iter()
            .map(|d| ctx.resolve_label_ref(d))
            .collect::<starlark::Result<Vec<_>>>()?;
        let resolved_tools = tools
            .items
            .iter()
            .map(|t| ctx.resolve_tool_ref(t))
            .collect::<starlark::Result<Vec<_>>>()?;
        let resolved_cmd = cmd
            .items
            .iter()
            .enumerate()
            .map(|(idx, arg)| {
                if idx == 0 {
                    ctx.resolve_tool_ref(arg)
                } else {
                    Ok(arg.clone())
                }
            })
            .collect::<starlark::Result<Vec<_>>>()?;
        let env_map: BTreeMap<String, String> = env.entries.into_iter().collect();
        ctx.register(TargetDecl::Genrule {
            label,
            srcs: resolved_srcs,
            deps: resolved_deps,
            tools: resolved_tools,
            outs: norm_outs,
            cmd: resolved_cmd,
            env: env_map,
            executable,
        })
    }

    fn test_rule(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] tool: String,
        #[starlark(require = named, default = UnpackList::default())] args: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] srcs: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] deps: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())] env: UnpackDictEntries<
            String,
            String,
        >,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        let label = ctx.make_label(&name)?;
        let resolved_tool = ctx.resolve_tool_ref(&tool)?;
        let resolved_srcs = srcs
            .items
            .iter()
            .map(|s| ctx.resolve_src(s))
            .collect::<starlark::Result<Vec<_>>>()?;
        let resolved_deps = deps
            .items
            .iter()
            .map(|d| ctx.resolve_label_ref(d))
            .collect::<starlark::Result<Vec<_>>>()?;
        let env_map: BTreeMap<String, String> = env.entries.into_iter().collect();
        ctx.register(TargetDecl::TestRule {
            label,
            tool: resolved_tool,
            args: args.items,
            srcs: resolved_srcs,
            deps: resolved_deps,
            env: env_map,
        })
    }

    // Mirrors BUILD mapped_test_rule attributes directly; starlark_module emits the wrapper fn.
    #[allow(clippy::too_many_arguments)]
    fn mapped_test_rule(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] discover_tool: String,
        #[starlark(require = named)] run_tool: String,
        #[starlark(require = named, default = UnpackList::default())] discover_args: UnpackList<
            String,
        >,
        #[starlark(require = named, default = UnpackList::default())] run_args: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] srcs: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())]
        fingerprint_covered_srcs: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] deps: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())] env: UnpackDictEntries<
            String,
            String,
        >,
        #[starlark(require = named, default = false)] batch: bool,
        #[starlark(require = named, default = 0)] max_batch_size: i32,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let ctx = require_build_ctx(eval)?;
        if max_batch_size < 0 {
            return Err(starlark::Error::new_other(anyhow::anyhow!(
                "mapped_test_rule '{name}' max_batch_size cannot be negative"
            )));
        }
        let label = ctx.make_label(&name)?;
        let resolved_discover = ctx.resolve_tool_ref(&discover_tool)?;
        let resolved_run = ctx.resolve_tool_ref(&run_tool)?;
        let resolved_srcs = srcs
            .items
            .iter()
            .map(|s| ctx.resolve_src(s))
            .collect::<starlark::Result<Vec<_>>>()?;
        let src_set: BTreeSet<&str> = resolved_srcs.iter().map(String::as_str).collect();
        let resolved_covered = fingerprint_covered_srcs
            .items
            .iter()
            .map(|s| ctx.resolve_src(s))
            .collect::<starlark::Result<Vec<_>>>()?;
        for covered in &resolved_covered {
            if !src_set.contains(covered.as_str()) {
                return Err(starlark::Error::new_other(anyhow::anyhow!(
                    "mapped_test_rule '{name}' fingerprint_covered_srcs entry '{covered}' must also appear in srcs"
                )));
            }
        }
        let resolved_deps = deps
            .items
            .iter()
            .map(|d| ctx.resolve_label_ref(d))
            .collect::<starlark::Result<Vec<_>>>()?;
        let env_map: BTreeMap<String, String> = env.entries.into_iter().collect();
        ctx.register(TargetDecl::MappedTestRule {
            label,
            discover_tool: resolved_discover,
            discover_args: discover_args.items,
            run_tool: resolved_run,
            run_args: run_args.items,
            srcs: resolved_srcs,
            fingerprint_covered_srcs: resolved_covered,
            deps: resolved_deps,
            env: env_map,
            batch,
            max_batch_size: max_batch_size as usize,
        })
    }
}

fn join_repo_rel(base: &str, child: &str) -> String {
    if base.is_empty() {
        child.to_string()
    } else if child.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{child}")
    }
}

fn validate_outs(raw_outs: &[String]) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw_outs.len());
    for item in raw_outs {
        let norm = normalize_rel_path(item)?;
        if !seen.insert(norm.clone()) {
            bail!("duplicate declared output '{norm}'");
        }
        out.push(norm);
    }
    Ok(out)
}

fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    match_segments(&pat_segs, &path_segs)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            match_segments(&pat[1..], path) || (!path.is_empty() && match_segments(pat, &path[1..]))
        }
        (Some(p), Some(s)) => wildcard_match(p, s) && match_segments(&pat[1..], &path[1..]),
        _ => false,
    }
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
#[path = "../tests/unit_starlark_eval.rs"]
mod tests;
