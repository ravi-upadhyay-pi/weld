use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use anyhow::bail;
use serde_json::json;
use starlark::environment::Module;
use starlark::values::Heap;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::structs::AllocStruct;
use tempfile::tempdir;

use super::*;
use crate::config::ConfigId;
use crate::model::ActionKind;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::CmdArgPart;
use crate::model::CmdArgsSpec;
use crate::model::ConfiguredLabel;
use crate::model::ProviderMap;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::TraversalOrder;
use crate::model::Visibility;
use crate::starlark::conv_cmd_json::append_cmd_arg;
use crate::starlark::conv_cmd_json::collect_hidden_artifacts;
use crate::starlark::conv_cmd_json::is_host_env_tracked;
use crate::starlark::conv_cmd_json::project_tset_json_with_inputs;
use crate::starlark::conv_cmd_json::starlark_to_json;
use crate::starlark::rule_types::FrozenFuncHolder;

struct TestHost {
    config: HashMap<(String, String), String>,
}

impl TestHost {
    fn empty() -> Self {
        Self {
            config: HashMap::new(),
        }
    }
}

impl EvalHost for TestHost {
    fn resolve_repo_alias(&self, _from_repo: &RepoId, alias: &str) -> Result<RepoId> {
        RepoId::parse(alias)
    }

    fn read_config(&self, section: &str, key: &str) -> Option<String> {
        self.config
            .get(&(section.to_string(), key.to_string()))
            .cloned()
    }
}

fn write_text(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

#[test]
fn build_file_with_def_statement_is_rejected() {
    // Arrange: BUILD source attempting to declare a helper function.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let source = r#"
def helper():
    return "no"
"#;

    // Act: parse BUILD with strict BUILD dialect.
    let outcome = parse_module("BUILD", source, &repo, "", false, &host);

    // Assert: def is disallowed inside BUILD files.
    assert!(outcome.is_err());
}

#[test]
fn build_file_duplicate_target_is_rejected() {
    // Arrange: BUILD file declaring the same target name twice.
    let dir = tempdir().unwrap();
    let host = TestHost::empty();
    let repo = RepoId::root();
    let source = r#"
export_file(name = "dup", src = "a.txt")
export_file(name = "dup", src = "b.txt")
"#;
    let (ast, _) = parse_module("BUILD", source, &repo, "", false, &host).unwrap();

    // Act: evaluate the BUILD file.
    let outcome = eval_build_file(&repo, "", dir.path(), ast, &HashMap::new(), &host);

    // Assert: duplicate target declaration fails cleanly.
    let message = outcome.err().unwrap().to_string();
    assert!(message.contains("duplicate target"), "{message}");
}

#[test]
fn glob_skips_subpackages_and_records_observed_dirs() {
    // Arrange: root directory with matching file, nested dir, and subpackage with BUILD.
    let dir = tempdir().unwrap();
    write_text(&dir.path().join("a.txt"), "a");
    write_text(&dir.path().join("keep.log"), "k");
    write_text(&dir.path().join("sub/b.txt"), "b");
    write_text(&dir.path().join("pkg/BUILD"), "");
    write_text(&dir.path().join("pkg/c.txt"), "c");

    // Act: evaluate recursive glob excluding *.log.
    let result = run_glob(
        dir.path(),
        "",
        &["**/*.txt".to_string()],
        &["*.log".to_string()],
    )
    .unwrap();

    // Assert: subpackage files are excluded while pkg dir stays observed.
    assert_eq!(result.files, vec!["a.txt", "sub/b.txt"]);
    assert!(result.observed_dirs.contains(&"".to_string()));
    assert!(result.observed_dirs.contains(&"sub".to_string()));
    assert!(result.observed_dirs.contains(&"pkg".to_string()));
}

#[test]
fn custom_rule_provider_tset_and_write_json_evaluate_end_to_end() {
    // Arrange: a .bzl file defining a custom provider, tset with projections, and rule using write_json + cmd_args.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl_source = r#"
MyInfo = provider(fields = {"items": provider_field(default = []), "tag": provider_field(default = "v1")})

def _args_proj(v):
    return cmd_args(v, format = "-I{}")

def _json_proj(v):
    return {"item": v}

_ItemsTSet = transitive_set(
    args_projections = {"flags": _args_proj},
    json_projections = {"entries": _json_proj},
)

def _custom_impl(ctx):
    out = ctx.actions.declare_output("meta.json")
    leaf = ctx.actions.tset(_ItemsTSet, value = "alpha")
    root = ctx.actions.tset(_ItemsTSet, value = "beta", children = [leaf])
    ctx.actions.write_json(out, {"tag": ctx.attrs.tag, "items": root.project_as_json("entries")}, pretty = True)
    flags = root.project_as_args("flags")
    flags.relative_to("sub")
    assert_note = cmd_args(flags)
    script = ctx.actions.write("run.sh", cmd_args(assert_note, delimiter = " "), is_executable = True, allow_args = True)
    return [
        DefaultInfo(default_output = out, other_outputs = [script]),
        MyInfo(items = root.traverse(ordering = "postorder"), tag = ctx.attrs.tag),
    ]

custom = rule(
    impl = _custom_impl,
    attrs = {
        "tag": attrs.string(default = "default-tag"),
    },
)
"#;
    let (ast, _) = parse_module("rules.bzl", bzl_source, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "rules.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "custom").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "demo").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: execute the custom rule implementation.
    let eval_out = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([(
                "tag",
                heap.alloc("custom-tag"),
            )])))
        },
        &host,
    )
    .unwrap();
    let analysis = eval_out.analysis;

    // Assert: custom provider canonical ID, postorder tset items, and both write actions match.
    let prov_id = CanonicalProviderId {
        repo,
        bzl_path: "rules.bzl".to_string(),
        name: "MyInfo".to_string(),
    };
    let my_info = analysis.providers.get(&prov_id).unwrap();
    assert_eq!(
        my_info.get("tag"),
        Some(&ProviderValue::Str("custom-tag".to_string()))
    );
    assert_eq!(
        my_info.get("items"),
        Some(&ProviderValue::List(vec![
            ProviderValue::Str("alpha".to_string()),
            ProviderValue::Str("beta".to_string()),
        ]))
    );
    assert_eq!(analysis.actions.len(), 2);
    assert!(matches!(
        analysis.actions[0].kind,
        ActionKind::WriteJson { pretty: true, .. }
    ));
    assert!(matches!(
        analysis.actions[1].kind,
        ActionKind::Write {
            executable: true,
            ..
        }
    ));
}

#[test]
fn select_expression_supports_concat_and_preserves_branches() {
    // Arrange: BUILD file combining list + select() + select() inside an attribute.
    let dir = tempdir().unwrap();
    let host = TestHost::empty();
    let repo = RepoId::root();
    let source = r#"
genrule(
    name = "app",
    outs = ["out.txt"],
    cmd = ["echo"] + select({
        "@weld//platforms:linux_x86_64": ["linux"],
        "DEFAULT": ["other"],
    }) + select({
        "DEFAULT": ["tail"],
    }),
)
"#;
    let (ast, _) = parse_module("BUILD", source, &repo, "", false, &host).unwrap();

    // Act: evaluate BUILD file.
    let output = eval_build_file(&repo, "", dir.path(), ast, &HashMap::new(), &host).unwrap();

    // Assert: command attribute preserves the full RawAttrValue::Concat tree.
    let decl = output.targets.get("//:app").unwrap();
    let cmd = decl.attrs.get("cmd").unwrap();
    assert!(matches!(cmd, RawAttrValue::Concat(parts) if parts.len() == 3));
}

#[test]
fn prelude_builtins_export_all_expected_rules() {
    // Arrange: list of required built-in rules defined in prelude.bzl.
    let expected = [
        "export_file",
        "filegroup",
        "alias",
        "genrule",
        "http_file",
        "http_archive",
        "test_rule",
        "mapped_test_rule",
        "test_suite",
        "constraint_setting",
        "constraint_value",
        "config_setting",
        "platform",
    ];

    // Act: look up each rule in the embedded frozen prelude.
    let missing: Vec<&str> = expected
        .into_iter()
        .filter(|name| lookup_prelude_rule(name).is_none())
        .collect();

    // Assert: every built-in rule resolves cleanly from prelude.bzl.
    assert!(missing.is_empty(), "missing prelude rules: {missing:?}");
}

#[test]
fn tset_projections_preserve_preorder_and_json_entries() {
    // Arrange: build a two-node TSet DAG manually.
    let leaf = crate::model::TSetNode {
        value: Some(Box::new(ProviderValue::Str("leaf".to_string()))),
        deps: Vec::new(),
        args_projections: [(
            "p".to_string(),
            crate::model::CmdArgsSpec {
                parts: vec![crate::model::CmdArgPart::Artifact(ArtifactId::Source {
                    repo: RepoId::root(),
                    path: "leaf.txt".to_string(),
                    package: String::new(),
                })],
                ..crate::model::CmdArgsSpec::default()
            },
        )]
        .into_iter()
        .collect(),
        json_projections: [(
            "j".to_string(),
            crate::model::JsonData::String("leaf".to_string()),
        )]
        .into_iter()
        .collect(),
        json_projection_inputs: std::collections::BTreeMap::new(),
    };
    let root = crate::model::TSetNode {
        value: Some(Box::new(ProviderValue::Str("root".to_string()))),
        deps: vec!["leaf".to_string()],
        args_projections: [(
            "p".to_string(),
            crate::model::CmdArgsSpec {
                parts: vec![crate::model::CmdArgPart::Literal("root".to_string())],
                ..crate::model::CmdArgsSpec::default()
            },
        )]
        .into_iter()
        .collect(),
        json_projections: [(
            "j".to_string(),
            crate::model::JsonData::String("root".to_string()),
        )]
        .into_iter()
        .collect(),
        json_projection_inputs: std::collections::BTreeMap::new(),
    };
    let nodes: std::collections::BTreeMap<String, std::sync::Arc<crate::model::TSetNode>> = [
        ("leaf".to_string(), std::sync::Arc::new(leaf)),
        ("root".to_string(), std::sync::Arc::new(root)),
    ]
    .into_iter()
    .collect();
    let tset = crate::model::TSet {
        root_id: "root".to_string(),
    };
    let resolve = |id: &str| nodes.get(id).cloned();

    // Act: project json with inputs in postorder.
    let (json, inputs) =
        project_tset_json_with_inputs(&tset, "j", TraversalOrder::Postorder, &resolve);

    // Assert: ordering matches the requested DAG traversal and empty inputs stay empty.
    assert_eq!(
        json,
        vec![serde_json::json!("leaf"), serde_json::json!("root")]
    );
    assert!(inputs.is_empty());
}

#[test]
fn cmd_args_nested_absolute_propagates_to_inner_artifacts() {
    // Arrange: inner cmd_args holds a relative artifact wrapped by outer cmd_args(absolute = true).
    let exec_root = tempdir().unwrap();
    let spec = crate::model::CmdArgsSpec {
        parts: vec![crate::model::CmdArgPart::Nested(
            crate::model::CmdArgsSpec {
                parts: vec![crate::model::CmdArgPart::Artifact(ArtifactId::Source {
                    repo: RepoId::root(),
                    path: "dir/file.txt".to_string(),
                    package: String::new(),
                })],
                ..crate::model::CmdArgsSpec::default()
            },
        )],
        absolute: true,
        ..crate::model::CmdArgsSpec::default()
    };

    // Act: render command arguments relative to exec_root.
    let rendered = crate::exec::local::render_cmd_args(&spec, exec_root.path()).unwrap();

    // Assert: outer absolute flag propagates cleanly into nested artifact paths.
    let expected = exec_root
        .path()
        .join("dir/file.txt")
        .to_string_lossy()
        .to_string();
    assert_eq!(rendered, vec![expected]);
}

#[test]
fn actions_write_with_absolute_cmd_args_returns_error() {
    // Arrange: a rule passing `cmd_args(absolute = True)` into `actions.write`.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _bad_impl(ctx):
    out = ctx.actions.declare_output("script.sh")
    ctx.actions.write(out, cmd_args("echo", absolute = True), allow_args = True)
    return [DefaultInfo(default_output = out)]

bad = rule(impl = _bad_impl, attrs = {})
"#;
    let (ast, _) = parse_module("bad.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "bad.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "bad").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "", "t").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let err = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([] as [(
                &str,
                starlark::values::Value<'_>,
            );
                0])))
        },
        &host,
    )
    .err()
    .unwrap();

    // Assert: actions.write rejects absolute cmd_args.
    assert!(err.to_string().contains("absolute"), "{err}");
}

#[test]
fn native_namespace_private_rule_and_root_repo_name_work_cleanly() {
    // Arrange: a host with a named root repo and a .bzl file defining a private rule + typing syntax.
    struct NamedHost;
    impl EvalHost for NamedHost {
        fn resolve_repo_alias(&self, _from_repo: &RepoId, alias: &str) -> Result<RepoId> {
            RepoId::parse(alias)
        }
        fn read_config(&self, _section: &str, _key: &str) -> Option<String> {
            None
        }
        fn root_repo_name(&self) -> &str {
            "myrepo"
        }
    }
    let dir = tempdir().unwrap();
    write_text(&dir.path().join("a.txt"), "hello\n");
    let host = NamedHost;
    let repo = RepoId::root();
    let bzl = r#"
def _priv_impl(ctx) -> list:
    return [DefaultInfo(default_output = ctx.attrs.src), RunInfo(args = [ctx.label.repo])]

_priv = rule(impl = _priv_impl, attrs = {"src": attrs.source()})

def make_target(name: str, src: str):
    _priv(name = name, src = src)
    native.export_file(name = name + "_exp", src = src)
"#;
    let (bzl_ast, _) = parse_module("defs.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "defs.bzl", "", bzl_ast, &HashMap::new(), &host).unwrap();
    let build = r#"
load(":defs.bzl", "make_target")
make_target("demo", "a.txt")
"#;
    let (build_ast, _) = parse_module("BUILD", build, &repo, "", false, &host).unwrap();
    let loaded = HashMap::from([((repo.clone(), "defs.bzl".to_string()), frozen.clone())]);

    // Act: evaluate BUILD, look up private `_priv` rule, and run its impl.
    let build_out = eval_build_file(&repo, "", dir.path(), build_ast, &loaded, &host).unwrap();
    let priv_rule = lookup_bzl_rule(&frozen, "_priv").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "", "demo").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };
    let rule_out = eval_rule_impl(
        &priv_rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: RepoId::root(),
                    path: "a.txt".to_string(),
                    package: String::new(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: macro emitted both private and native targets, and ctx.label.repo exposes `[repo] name`.
    assert!(build_out.targets.contains_key("//:demo"));
    assert!(build_out.targets.contains_key("//:demo_exp"));
    let run_info = rule_out
        .analysis
        .providers
        .get(&CanonicalProviderId::run_info())
        .unwrap();
    let Some(ProviderValue::CmdArgs(spec)) = run_info.get("args") else {
        panic!("expected CmdArgs");
    };
    assert_eq!(
        spec.parts,
        vec![crate::model::CmdArgPart::Literal("myrepo".to_string())]
    );
}

#[test]
fn cmd_args_run_info_copy_hidden_and_absolute_suffix_behave_correctly() {
    // Arrange: a rule exercising RunInfo inside cmd_args, hidden=RunInfo, .copy(), and .absolute_suffix().
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    tool = ctx.attrs.src
    ri = RunInfo(args = [tool, "--flag"])
    base = cmd_args(ri, hidden = ri)
    copied = base.copy()
    copied.add("extra")
    suffixed = base.absolute_suffix(".ext")
    return [
        DefaultInfo(default_output = tool),
        RunInfo(args = suffixed),
    ]

demo = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("cmd.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "cmd.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "demo").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "x").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: evaluate rule implementation.
    let eval_out = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "pkg/tool.sh".to_string(),
                    package: "pkg".to_string(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: RunInfo hidden captured, copy did not mutate base, and absolute_suffix stayed relative.
    let run_info = eval_out
        .analysis
        .providers
        .get(&CanonicalProviderId::run_info())
        .unwrap();
    let Some(ProviderValue::CmdArgs(spec)) = run_info.get("args") else {
        panic!("expected CmdArgs");
    };
    assert!(!spec.absolute);
    assert_eq!(spec.absolute_suffix.as_deref(), Some(".ext"));
    assert_eq!(spec.hidden.len(), 1);
    assert_eq!(spec.parts.len(), 1);
}

#[test]
fn build_file_unknown_attr_and_duplicate_output_are_rejected() {
    // Arrange: BUILD with unknown attr and rule binding the same declared output twice.
    let dir = tempdir().unwrap();
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (bad_build, _) = parse_module(
        "BUILD",
        "export_file(name = \"a\", src = \"a.txt\", bogus = True)",
        &repo,
        "",
        false,
        &host,
    )
    .unwrap();
    let dup_bzl = r#"
def _dup_impl(ctx):
    out = ctx.actions.declare_output("same.txt")
    ctx.actions.write(out, "one")
    ctx.actions.write(out, "two")
    return [DefaultInfo(default_output = out)]

dup = rule(impl = _dup_impl, attrs = {})
"#;
    let (dup_ast, _) = parse_module("dup.bzl", dup_bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "dup.bzl", "", dup_ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "dup").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "d").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: evaluate both invalid declarations.
    let build_err = eval_build_file(&repo, "", dir.path(), bad_build, &HashMap::new(), &host)
        .err()
        .unwrap();
    let rule_err = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([] as [(
                &str,
                starlark::values::Value<'_>,
            );
                0])))
        },
        &host,
    )
    .err()
    .unwrap();

    // Assert: both errors explicitly explain the violation.
    assert!(
        build_err.to_string().contains("unknown attribute 'bogus'"),
        "{build_err}"
    );
    assert!(rule_err.to_string().contains("already bound"), "{rule_err}");
}

#[test]
fn glob_static_prefix_prunes_unrelated_directories() {
    // Arrange: matching files inside `src/sub` and an unrelated sibling `other/sub`.
    let dir = tempdir().unwrap();
    write_text(&dir.path().join("src/sub/a.rs"), "a");
    write_text(&dir.path().join("other/sub/b.rs"), "b");

    // Act: evaluate glob with a static prefix before `**`.
    let result = run_glob(dir.path(), "", &["src/**/*.rs".to_string()], &[]).unwrap();

    // Assert: only `src` subtree was traversed and matched.
    assert_eq!(result.files, vec!["src/sub/a.rs"]);
    assert!(!result.observed_dirs.iter().any(|d| d.starts_with("other")));
}

#[test]
fn artifact_short_path_is_package_relative_and_write_json_captures_tset_inputs() {
    // Arrange: a package-scoped source artifact and a tset JSON projection returning an artifact.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _jproj(a):
    return {"file": a}

_Files = transitive_set(json_projections = {"files": _jproj})

def _impl(ctx):
    src = ctx.attrs.src
    ts = ctx.actions.tset(_Files, value = src)
    out = ctx.actions.declare_output("manifest.json")
    ctx.actions.write_json(out, {"entries": ts.project_as_json("files"), "short": src.short_path}, with_inputs = True)
    return [DefaultInfo(default_output = out)]

demo = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("pkg/defs.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "pkg/defs.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "demo").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "m").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: evaluate rule implementation with a package-relative source.
    let out = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "pkg/sub/data.txt".to_string(),
                    package: "pkg".to_string(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: short_path is package-relative and write_json kept the projected artifact input.
    let ActionKind::WriteJson { value, inputs, .. } = &out.analysis.actions[0].kind else {
        panic!("expected WriteJson");
    };
    let parsed: serde_json::Value = serde_json::from_str(value).unwrap();
    assert_eq!(parsed["short"], "sub/data.txt");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].canonical_rel_path(), "pkg/sub/data.txt");
}

#[test]
fn optional_kwargs_explicit_none_succeed_without_type_error() {
    // Arrange: a .bzl rule exercising explicit None for every optional starlark_module kwarg.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
MyInfo = provider(doc = None, fields = None)
MyField = provider(doc = None, fields = {"x": provider_field(None, default = None, doc = None)})
_Set = transitive_set()

def _impl(ctx):
    cfg = read_config("sec", "key", default = None)
    rcfg = read_root_config("sec", "key", default = None)
    cmd = cmd_args("echo", delimiter = None, format = None, hidden = None, prepend = None, relative_to = None)
    dl = ctx.actions.declare_output("bin.tgz")
    ctx.actions.download_file(dl, url = None, urls = ["https://example.invalid/a.tgz"], size_bytes = None)
    ext = ctx.actions.declare_output("unpacked", dir = True)
    ctx.actions.extract_archive(ext, dl, format = None)
    ctx.actions.run(cmd, env = None, category = None, identifier = None, cwd = None)
    ts = ctx.actions.tset(_Set, value = None, children = None)
    return [DefaultInfo(default_output = dl), MyInfo(), MyField()]

demo = rule(
    impl = _impl,
    attrs = {"s": attrs.string(default = None, doc = None), "d": attrs.dep(providers = None, default = None, doc = None)},
    doc = None,
    exec_compatible_with = None,
)
"#;
    let (ast, _) = parse_module("pkg/defs.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "pkg/defs.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "demo").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "pkg", "none_demo").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation passing explicit None kwargs.
    let out = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(AllocStruct([
                ("s", Value::new_none()),
                ("d", Value::new_none()),
            ])))
        },
        &host,
    );

    // Assert: evaluation succeeds cleanly with all 3 actions recorded.
    let out = out.unwrap();
    assert_eq!(out.analysis.actions.len(), 3);
}

#[test]
fn read_config_typed_builtins_parse_bool_and_int_and_reject_invalid() {
    // Arrange: a host providing valid and invalid bool/int config values.
    let mut host = TestHost::empty();
    host.config
        .insert(("flags".to_string(), "on".to_string()), "true".to_string());
    host.config
        .insert(("flags".to_string(), "off".to_string()), "0".to_string());
    host.config
        .insert(("flags".to_string(), "bad".to_string()), "yes".to_string());
    host.config
        .insert(("nums".to_string(), "count".to_string()), "42".to_string());
    host.config
        .insert(("nums".to_string(), "bad".to_string()), "abc".to_string());
    let repo = RepoId::root();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "cfg").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let eval_bzl = |bzl: &str| {
        let (ast, _) = parse_module("defs.bzl", bzl, &repo, "", true, &host).unwrap();
        let (frozen, _) =
            eval_bzl_module(&repo, "defs.bzl", "", ast, &HashMap::new(), &host).unwrap();
        let rule = lookup_bzl_rule(&frozen, "check").unwrap();
        eval_rule_impl(
            &rule,
            &owner,
            Some(frozen),
            |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
            &host,
        )
    };

    // Act: evaluate valid typed config reads plus invalid bool and int reads.
    let ok_res = eval_bzl(
        r#"
def _impl(ctx):
    if read_config_bool("flags", "on") != True:
        fail("expected True")
    if read_config_bool("flags", "off", default = True) != False:
        fail("expected False")
    if read_config_bool("flags", "missing", default = True) != True:
        fail("expected default True")
    if read_config_int("nums", "count") != 42:
        fail("expected 42")
    if read_config_int("nums", "missing", default = 7) != 7:
        fail("expected default 7")
    return [DefaultInfo()]
check = rule(impl = _impl, attrs = {})
"#,
    );
    let bad_bool = eval_bzl(
        r#"
def _impl(ctx):
    read_config_bool("flags", "bad")
    return [DefaultInfo()]
check = rule(impl = _impl, attrs = {})
"#,
    );
    let bad_int = eval_bzl(
        r#"
def _impl(ctx):
    read_config_int("nums", "bad")
    return [DefaultInfo()]
check = rule(impl = _impl, attrs = {})
"#,
    );

    // Assert: valid parses match expected types and invalid strings error explicitly.
    assert!(ok_res.is_ok(), "{:?}", ok_res.err());
    assert!(bad_bool.err().unwrap().to_string().contains("flags.bad"));
    assert!(bad_int.err().unwrap().to_string().contains("nums.bad"));
}

#[test]
fn provider_validation_enforces_required_fields_names_bad_field_and_preserves_tuples() {
    // Arrange: custom provider with one required field, one defaulted field, and tuple conversion.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
PairInfo = provider(fields = {"pair": provider_field(), "note": provider_field(default = "ok")})

def _missing(ctx):
    return [DefaultInfo(), PairInfo()]

def _bad_type(ctx):
    return [DefaultInfo(), PairInfo(pair = lambda x: x)]

def _tuple_ok(ctx):
    return [DefaultInfo(), PairInfo(pair = ("a", 1))]

missing_rule = rule(impl = _missing, attrs = {})
bad_rule = rule(impl = _bad_type, attrs = {})
tuple_rule = rule(impl = _tuple_ok, attrs = {})
"#;
    let (ast, _) = parse_module("defs.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "defs.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "prov").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let invoke = |name: &str| {
        let rule = lookup_bzl_rule(&frozen, name).unwrap();
        eval_rule_impl(
            &rule,
            &owner,
            Some(frozen.clone()),
            |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
            &host,
        )
    };

    // Act: evaluate missing required field, invalid field value, and tuple round-trip.
    let missing_err = invoke("missing_rule").err().unwrap().to_string();
    let bad_err = invoke("bad_rule").err().unwrap().to_string();
    let ok_out = invoke("tuple_rule").unwrap();
    let pair_id = CanonicalProviderId {
        repo,
        bzl_path: "defs.bzl".to_string(),
        name: "PairInfo".to_string(),
    };
    let stored = ok_out
        .analysis
        .providers
        .get(&pair_id)
        .unwrap()
        .get("pair")
        .unwrap();
    let encoded = postcard::to_allocvec(stored).unwrap();
    let decoded: ProviderValue = postcard::from_bytes(&encoded).unwrap();
    let starlark_type = Module::with_temp_heap(|module| {
        let val = crate::starlark::conv_attr::provider_value_to_starlark(&decoded, module.heap());
        val.get_type().to_string()
    });

    // Assert: missing field fails, bad field names field & provider, and tuple stays tuple.
    assert!(
        missing_err.contains("missing required field 'pair'"),
        "{missing_err}"
    );
    assert!(
        bad_err.contains("in field 'pair' of provider("),
        "{bad_err}"
    );
    assert!(bad_err.contains("PairInfo"), "{bad_err}");
    assert_eq!(
        decoded,
        ProviderValue::Tuple(vec![
            ProviderValue::Str("a".to_string()),
            ProviderValue::Int(1),
        ])
    );
    assert_eq!(starlark_type, "tuple");
}

#[test]
fn cmd_args_frozen_global_rejects_mutation_and_copy_is_mutable() {
    // Arrange: a .bzl module holding a top-level frozen cmd_args global.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
BASE = cmd_args("--flag")

def _mutate_add(ctx):
    BASE.add("x")
    return [DefaultInfo()]

def _mutate_hidden(ctx):
    BASE.hidden([])
    return [DefaultInfo()]

def _mutate_relative(ctx):
    BASE.relative_to("dir")
    return [DefaultInfo()]

def _copy_ok(ctx):
    c = BASE.copy()
    c.add("ok")
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, c, allow_args = True)
    return [DefaultInfo(default_output = out)]

bad_add = rule(impl = _mutate_add, attrs = {})
bad_hidden = rule(impl = _mutate_hidden, attrs = {})
bad_rel = rule(impl = _mutate_relative, attrs = {})
good_copy = rule(impl = _copy_ok, attrs = {})
"#;
    let (ast, _) = parse_module("pkg/defs.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "pkg/defs.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let run_rule = |name: &str| {
        let rule = lookup_bzl_rule(&frozen, name).unwrap();
        eval_rule_impl(
            &rule,
            &owner,
            Some(frozen.clone()),
            |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
            &host,
        )
    };

    // Act: attempt mutating methods and mutating .copy() on the frozen cmd_args.
    let add_err = run_rule("bad_add").err().unwrap();
    let hidden_err = run_rule("bad_hidden").err().unwrap();
    let rel_err = run_rule("bad_rel").err().unwrap();
    let copy_ok = run_rule("good_copy");

    // Assert: direct mutations fail with frozen error while .copy() succeeds.
    assert!(add_err.to_string().contains("frozen"), "{add_err}");
    assert!(hidden_err.to_string().contains("frozen"), "{hidden_err}");
    assert!(rel_err.to_string().contains("frozen"), "{rel_err}");
    assert!(copy_ok.is_ok(), "{:?}", copy_ok.err());
}

#[test]
fn actions_foreign_output_and_dir_mismatch_return_error() {
    // Arrange: rules attempting to bind another target's artifact and a dir=True artifact with write().
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _write_foreign(ctx):
    ctx.actions.write(ctx.attrs.other, "oops")
    return [DefaultInfo()]

def _dir_mismatch(ctx):
    d = ctx.actions.declare_output("mydir", dir = True)
    ctx.actions.write(d, "not-a-file")
    return [DefaultInfo()]

write_foreign = rule(impl = _write_foreign, attrs = {"other": attrs.source()})
dir_mismatch = rule(impl = _dir_mismatch, attrs = {})
"#;
    let (ast, _) = parse_module("pkg/defs.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "pkg/defs.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let cfg = ConfigId("cfg".to_string());
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "consumer").unwrap(),
        config: cfg.clone(),
    };
    let foreign = ArtifactId::Declared {
        owner: ConfiguredLabel {
            target: CanonicalLabel::new(repo, "pkg", "producer").unwrap(),
            config: cfg,
        },
        action_idx: 0,
        short_path: "out.txt".to_string(),
        is_dir: false,
    };

    // Act: evaluate both invalid rules.
    let foreign_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "write_foreign").unwrap(),
        &owner,
        Some(frozen.clone()),
        |heap| {
            Ok(heap.alloc(AllocStruct([(
                "other",
                heap.alloc(StarlarkArtifact::new(foreign)),
            )])))
        },
        &host,
    )
    .err()
    .unwrap();
    let mismatch_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "dir_mismatch").unwrap(),
        &owner,
        Some(frozen),
        |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
        &host,
    )
    .err()
    .unwrap();

    // Assert: foreign ownership and dir-flag mismatch are both rejected.
    assert!(
        foreign_err.to_string().contains("owned by"),
        "{foreign_err}"
    );
    assert!(
        mismatch_err.to_string().contains("dir=true"),
        "{mismatch_err}"
    );
}

#[test]
fn provider_label_roundtrip_and_projected_owner_preserve_metadata() {
    // Arrange: a StarlarkLabel with sub_target and repo_display, plus a projected declared artifact.
    let cfg = ConfigId("cfg".to_string());
    let target = CanonicalLabel::new(RepoId::root(), "pkg", "lib").unwrap();
    let base = ArtifactId::Declared {
        owner: ConfiguredLabel {
            target: target.clone(),
            config: cfg,
        },
        action_idx: 1,
        short_path: "bundle".to_string(),
        is_dir: true,
    };
    let projected = ArtifactId::Projected {
        base: Box::new(base),
        sub_path: "bin/app".to_string(),
    };
    let mut observed = None;

    // Act: round-trip the label through ProviderValue and inspect projected.owner.
    Module::with_temp_heap(|module| {
        let heap = module.heap();
        let orig = heap.alloc(StarlarkLabel::with_root_repo_name(
            target.clone(),
            Some("headers".to_string()),
            "myrepo",
        ));
        let pv = conv_attr::starlark_to_provider_value(orig).unwrap();
        let back = conv_attr::provider_value_to_starlark(&pv, heap);
        let lbl = back.downcast_ref::<StarlarkLabel>().unwrap();
        let art = heap.alloc(StarlarkArtifact::new(projected));
        let owner_val = art.get_attr("owner", heap).unwrap().unwrap();
        let owner_lbl = owner_val.downcast_ref::<StarlarkLabel>().unwrap();
        observed = Some((
            lbl.sub_target.clone(),
            lbl.repo_display.clone(),
            owner_lbl.label.canonical(),
        ));
    });

    // Assert: sub_target, repo_display, and projected artifact owner are all preserved.
    let (sub_target, repo_display, owner_canonical) = observed.unwrap();
    assert_eq!(sub_target.as_deref(), Some("headers"));
    assert_eq!(repo_display, "myrepo");
    assert_eq!(owner_canonical, "//pkg:lib");
}

#[test]
fn write_json_tset_value_and_relative_to_cmd_args_capture_inputs_and_paths() {
    // Arrange: a tset holding a dict with an artifact directly in node.value and a relative_to cmd_args.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
_Raw = transitive_set()

def _impl(ctx):
    src = ctx.attrs.src
    ts = ctx.actions.tset(_Raw, value = {"file": src})
    cmd = cmd_args(src, relative_to = "pkg/sub")
    out = ctx.actions.declare_output("out.json")
    ctx.actions.write_json(out, {"ts": ts, "cmd": cmd}, with_inputs = True)
    return [DefaultInfo(default_output = out)]

demo = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("pkg/defs.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "pkg/defs.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "demo").unwrap(),
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "pkg/data.txt".to_string(),
                    package: "pkg".to_string(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: node.value artifact is captured in inputs and relative_to rewrote the JSON cmd path.
    let ActionKind::WriteJson { value, inputs, .. } = &out.analysis.actions[0].kind else {
        panic!("expected WriteJson");
    };
    let parsed: serde_json::Value = serde_json::from_str(value).unwrap();
    assert_eq!(parsed["cmd"], json!(["../data.txt"]));
    assert!(
        inputs
            .iter()
            .any(|id| id.canonical_rel_path() == "pkg/data.txt"),
        "{inputs:?}"
    );
}

#[test]
fn glob_matches_double_star_across_nested_and_zero_segments() {
    // Arrange: nested files and a subpackage boundary inside a temporary repo root.
    let dir = tempdir().unwrap();
    let root = dir.path();
    write_text(&root.join("pkg/a.rs"), "");
    write_text(&root.join("pkg/sub/b.rs"), "");
    write_text(&root.join("pkg/sub/deep/c.rs"), "");
    write_text(&root.join("pkg/skip/BUILD"), "");
    write_text(&root.join("pkg/skip/d.rs"), "");

    // Act: evaluate recursive glob via run_glob delegating to exec::builtin_ops::glob_matches.
    let res = run_glob(
        root,
        "pkg",
        &["**/*.rs".to_string()],
        &["**/c.rs".to_string()],
    )
    .unwrap();

    // Assert: zero-segment and nested matches are kept while excluded and subpackage files are omitted.
    assert_eq!(res.files, vec!["a.rs", "sub/b.rs"]);
}

#[test]
fn cmd_args_add_kwargs_relative_to_artifact_and_artifact_dirname_is_dir_work() {
    // Arrange: rule exercising add(format/prepend/delimiter), cmd_args(relative_to=artifact), dirname, and is_dir.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    src = ctx.attrs.src
    out_dir = ctx.actions.declare_output("bundle", dir = True)
    ctx.actions.copied_dir(out_dir, {})
    cmd = cmd_args(src, relative_to = src)
    cmd.add(src, format = "-I{}", prepend = "--flag", delimiter = ",")
    return [
        DefaultInfo(default_output = out_dir),
        RunInfo(args = cmd),
        ExtraInfo(dirname = src.dirname, src_is_dir = src.is_dir, out_is_dir = out_dir.is_dir),
    ]

ExtraInfo = provider(fields = ["dirname", "src_is_dir", "out_is_dir"])
demo = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("ergo.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) =
        eval_bzl_module(&repo, "ergo.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let rule = lookup_bzl_rule(&frozen, "demo").unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "x").unwrap(),
        config: crate::config::ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let out = eval_rule_impl(
        &rule,
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(starlark::values::structs::AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "pkg/sub/file.txt".to_string(),
                    package: "pkg".to_string(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: relative_to accepted artifact, add kwargs created nested transformed spec, and dirname/is_dir match.
    let run_info = out
        .analysis
        .providers
        .get(&CanonicalProviderId::run_info())
        .unwrap();
    let Some(ProviderValue::CmdArgs(spec)) = run_info.get("args") else {
        panic!("expected CmdArgs");
    };
    assert_eq!(spec.relative_to.as_deref(), Some("pkg/sub/file.txt"));
    let Some(crate::model::CmdArgPart::Nested(added)) = spec.parts.get(1) else {
        panic!("expected nested CmdArgPart for add kwargs");
    };
    assert_eq!(added.format.as_deref(), Some("-I{}"));
    assert_eq!(added.prepend.as_deref(), Some("--flag"));
    assert_eq!(added.delimiter.as_deref(), Some(","));
    let extra_id = CanonicalProviderId {
        repo,
        bzl_path: "ergo.bzl".to_string(),
        name: "ExtraInfo".to_string(),
    };
    let extra = out.analysis.providers.get(&extra_id).unwrap();
    assert_eq!(
        extra.get("dirname"),
        Some(&ProviderValue::Str("sub".to_string()))
    );
    assert_eq!(extra.get("src_is_dir"), Some(&ProviderValue::Bool(false)));
    assert_eq!(extra.get("out_is_dir"), Some(&ProviderValue::Bool(true)));
}

#[test]
fn bzl_exports_helper_function_dict_mutation_invalidates_exports() {
    // Arrange: two .bzl versions where a top-level assign invokes a local helper mutating its param dict.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = r#"
REG = {}
def _add(d, k, v):
    d[k] = v
_ = _add(REG, "k", "v1")
"#;
    let src_v2 = r#"
REG = {}
def _add(d, k, v):
    d[k] = v
_ = _add(REG, "k", "v2")
"#;
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both module versions.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: helper mutation folded into module_init so REG's digest changed.
    assert_ne!(d1.get("REG"), d2.get("REG"));
}

#[test]
fn bzl_exports_cmd_args_add_mutation_invalidates_exports() {
    // Arrange: two .bzl versions mutating a global CmdArgs via .add().
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = r#"
BASE_CMD = cmd_args()
_ = BASE_CMD.add("-Wall")
"#;
    let src_v2 = r#"
BASE_CMD = cmd_args()
_ = BASE_CMD.add("-Werror")
"#;
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both module versions.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: .add() is treated as mutating so BASE_CMD's digest changed.
    assert_ne!(d1.get("BASE_CMD"), d2.get("BASE_CMD"));
}

#[test]
fn bzl_exports_top_level_rebinding_order_invalidates_exports() {
    // Arrange: two .bzl versions with identical statements reordered across a top-level rebinding of X.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = "X = 1\nY = X\nX = 2\n";
    let src_v2 = "X = 1\nX = 2\nY = X\n";
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both statement orderings.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: reordering across a rebinding invalidates Y (and X) via ordered module_init hashing.
    assert_ne!(d1.get("Y"), d2.get("Y"));
    assert_ne!(d1.get("X"), d2.get("X"));
}

#[test]
fn bzl_exports_indirect_loaded_and_higher_order_mutations_invalidate_exports() {
    // Arrange: .bzl modules mutating a global via a loaded helper wrapper and a higher-order callback.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let loaded_v1 = "load(\":h.bzl\", \"ext_put\")\nREG = {}\ndef _w(d, k, v):\n    ext_put(d, k, v)\n_ = _w(REG, \"k\", \"v1\")\ndef get():\n    return REG[\"k\"]\n";
    let loaded_v2 = "load(\":h.bzl\", \"ext_put\")\nREG = {}\ndef _w(d, k, v):\n    ext_put(d, k, v)\n_ = _w(REG, \"k\", \"v2\")\ndef get():\n    return REG[\"k\"]\n";
    let ho_v1 = "REG = {}\ndef _mut(d, k, v):\n    d[k] = v\ndef _apply(f, d, k, v):\n    f(d, k, v)\n_ = _apply(_mut, REG, \"k\", \"v1\")\ndef get():\n    return REG[\"k\"]\n";
    let ho_v2 = "REG = {}\ndef _mut(d, k, v):\n    d[k] = v\ndef _apply(f, d, k, v):\n    f(d, k, v)\n_ = _apply(_mut, REG, \"k\", \"v2\")\ndef get():\n    return REG[\"k\"]\n";
    let (l1, ll1) = parse_module("m.bzl", loaded_v1, &repo, "", true, &host).unwrap();
    let (l2, ll2) = parse_module("m.bzl", loaded_v2, &repo, "", true, &host).unwrap();
    let (h1, hl1) = parse_module("m.bzl", ho_v1, &repo, "", true, &host).unwrap();
    let (h2, hl2) = parse_module("m.bzl", ho_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both indirect mutation patterns.
    let ld1 = extract_bzl_exports(&l1, &ll1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let ld2 = extract_bzl_exports(&l2, &ll2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let hd1 = extract_bzl_exports(&h1, &hl1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let hd2 = extract_bzl_exports(&h2, &hl2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: indirect loaded and higher-order mutations fold into module_init and invalidate get.
    assert_ne!(ld1.get("get"), ld2.get("get"));
    assert_ne!(hd1.get("get"), hd2.get("get"));
}

#[test]
fn bzl_exports_reordering_across_side_effect_invalidates_exports() {
    // Arrange: two .bzl modules reordering a pure assignment across a top-level list mutation.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = "L = []\nL.append(1)\nY = L + []\n";
    let src_v2 = "L = []\nY = L + []\nL.append(1)\n";
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both orderings.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: statement order is hashed whenever module_init is non-empty, invalidating Y.
    assert_ne!(d1.get("Y"), d2.get("Y"));
}

fn alloc_src_attr<'v>(
    heap: starlark::values::Heap<'v>,
    repo: &RepoId,
    path: &str,
    package: &str,
) -> Result<Value<'v>> {
    Ok(heap.alloc(AllocStruct([(
        "src",
        heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
            repo: repo.clone(),
            path: path.to_string(),
            package: package.to_string(),
        })),
    )])))
}

#[test]
fn cmd_args_hidden_self_does_not_deadlock_and_rejects_bad_item() {
    // Arrange: rule invoking c.hidden(c), c.hidden([c]), and failing c.hidden(src, "bad").
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _self_impl(ctx):
    src = ctx.attrs.src
    c = cmd_args(src)
    c.hidden(c)
    c.hidden([c])
    return [DefaultInfo(default_output = src), RunInfo(args = c)]

def _partial_impl(ctx):
    src = ctx.attrs.src
    c = cmd_args()
    c.hidden(src, "not_an_artifact")
    return [DefaultInfo(default_output = src), RunInfo(args = c)]

self_hidden = rule(impl = _self_impl, attrs = {"src": attrs.source()})
bad_hidden = rule(impl = _partial_impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("h.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "h.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    // Act: evaluate self-referential hidden and failing hidden calls.
    let ok_out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "self_hidden").unwrap(),
        &owner,
        Some(frozen.clone()),
        |heap| alloc_src_attr(heap, &repo, "pkg/a.txt", "pkg"),
        &host,
    )
    .unwrap();
    let bad_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "bad_hidden").unwrap(),
        &owner,
        Some(frozen),
        |heap| alloc_src_attr(heap, &repo, "pkg/a.txt", "pkg"),
        &host,
    )
    .err()
    .unwrap();

    // Assert: self hidden completes without deadlocking (1 from c.hidden(c) + 2 from c.hidden([c]) including prior hidden).
    let Some(ProviderValue::CmdArgs(spec)) = ok_out
        .analysis
        .providers
        .get(&CanonicalProviderId::run_info())
        .and_then(|map| map.get("args"))
    else {
        panic!("expected CmdArgs");
    };
    assert_eq!(spec.hidden.len(), 3);
    assert!(bad_err.to_string().contains("cmd_args.hidden"), "{bad_err}");
}

#[test]
fn actions_download_and_map_negative_integers_return_error() {
    // Arrange: rules passing negative size_bytes to download_file and negative max_batch_size to map.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _neg_download(ctx):
    out = ctx.actions.declare_output("file.bin")
    ctx.actions.download_file(out, url = "https://example.invalid/f", size_bytes = -1)
    return [DefaultInfo(default_output = out)]

def _neg_map(ctx):
    ctx.actions.map("cases", discover = ["ls"], run = ["echo"], max_batch_size = -5)
    return [DefaultInfo()]

neg_dl = rule(impl = _neg_download, attrs = {})
neg_map = rule(impl = _neg_map, attrs = {})
"#;
    let (ast, _) = parse_module("neg.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "neg.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate both invalid rules.
    let dl_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "neg_dl").unwrap(),
        &owner,
        Some(frozen.clone()),
        |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
        &host,
    )
    .err()
    .unwrap();
    let map_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "neg_map").unwrap(),
        &owner,
        Some(frozen),
        |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
        &host,
    )
    .err()
    .unwrap();

    // Assert: both negative integer arguments fail explicitly.
    assert!(dl_err.to_string().contains("size_bytes"), "{dl_err}");
    assert!(map_err.to_string().contains("max_batch_size"), "{map_err}");
}

#[test]
fn dynamic_callback_map_and_nested_dynamic_return_error() {
    // Arrange: a frozen .bzl module with callbacks attempting actions.map and actions.dynamic_output.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def call_map(ctx, inputs, outputs):
    ctx.actions.map("m", discover = ["ls"], run = ["echo"])

def call_dyn(ctx, inputs, outputs):
    ctx.actions.dynamic_output(dynamic = [], f = call_map)
"#;
    let (ast, _) = parse_module("dyn.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "dyn.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let rule_id = crate::model::RuleId {
        repo,
        bzl_path: "dyn.bzl".to_string(),
        name: "r".to_string(),
    };
    let map_cb = lookup_bzl_callable(&frozen, "call_map").unwrap();
    let dyn_cb = lookup_bzl_callable(&frozen, "call_dyn").unwrap();

    // Act: evaluate both callbacks inside dynamic execution mode.
    let map_err = eval_dynamic_callback(
        &owner,
        rule_id.clone(),
        frozen.clone(),
        map_cb,
        &[],
        &[],
        &BTreeMap::new(),
        1,
        &host,
    )
    .err()
    .unwrap();
    let dyn_err = eval_dynamic_callback(
        &owner,
        rule_id,
        frozen,
        dyn_cb,
        &[],
        &[],
        &BTreeMap::new(),
        1,
        &host,
    )
    .err()
    .unwrap();

    // Assert: unsupported calls inside dynamic_output error instead of dropping specs.
    assert!(map_err.to_string().contains("dynamic_output"), "{map_err}");
    assert!(dyn_err.to_string().contains("dynamic_output"), "{dyn_err}");
}

#[test]
fn provider_non_field_spec_and_positional_args_return_error() {
    // Arrange: .bzl modules exercising invalid provider() dict specs and positional provider calls.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bad_spec_bzl = r#"Bad = provider(fields = {"x": 123})"#;
    let pos_bzl = r#"
MyInfo = provider(fields = ["x"])
def _impl(ctx):
    return [DefaultInfo(), MyInfo(123)]
r = rule(impl = _impl, attrs = {})
"#;
    let (bad_ast, _) = parse_module("bad.bzl", bad_spec_bzl, &repo, "", true, &host).unwrap();
    let (pos_ast, _) = parse_module("pos.bzl", pos_bzl, &repo, "", true, &host).unwrap();
    let (pos_frozen, _) =
        eval_bzl_module(&repo, "pos.bzl", "", pos_ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate invalid field spec and positional provider invocation.
    let spec_err = eval_bzl_module(&repo, "bad.bzl", "", bad_ast, &HashMap::new(), &host)
        .err()
        .unwrap();
    let pos_err = eval_rule_impl(
        &lookup_bzl_rule(&pos_frozen, "r").unwrap(),
        &owner,
        Some(pos_frozen),
        |heap| Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0]))),
        &host,
    )
    .err()
    .unwrap();

    // Assert: both invalid provider usages are rejected.
    assert!(
        spec_err.to_string().contains("provider_field()"),
        "{spec_err}"
    );
    assert!(
        pos_err.to_string().to_lowercase().contains("positional"),
        "{pos_err}"
    );
}

#[test]
fn build_file_rule_positional_args_and_invalid_public_visibility_return_error() {
    // Arrange: BUILD files with positional rule args and PUBLIC mixed with a non-string entry.
    let dir = tempdir().unwrap();
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (pos_ast, _) = parse_module(
        "BUILD",
        "export_file(\"extra\", name = \"a\", src = \"a.txt\")",
        &repo,
        "",
        false,
        &host,
    )
    .unwrap();
    let (vis_ast, _) = parse_module(
        "BUILD",
        "export_file(name = \"a\", src = \"a.txt\", visibility = [\"PUBLIC\", 123])",
        &repo,
        "",
        false,
        &host,
    )
    .unwrap();

    // Act: evaluate both invalid BUILD files.
    let pos_err = eval_build_file(&repo, "", dir.path(), pos_ast, &HashMap::new(), &host)
        .err()
        .unwrap();
    let vis_err = eval_build_file(&repo, "", dir.path(), vis_ast, &HashMap::new(), &host)
        .err()
        .unwrap();

    // Assert: positional args and trailing invalid visibility entries both fail.
    assert!(
        pos_err.to_string().to_lowercase().contains("positional"),
        "{pos_err}"
    );
    assert!(vis_err.to_string().contains("strings"), "{vis_err}");
}

#[test]
fn provider_rejects_tset_json_projection_to_preserve_inputs() {
    // Arrange: rule attempting to store a tset JSON projection directly inside a provider field.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
Holder = provider(fields = ["entries"])
def _j(v):
    return v
_Set = transitive_set(json_projections = {"j": _j})
def _impl(ctx):
    ts = ctx.actions.tset(_Set, value = ctx.attrs.src)
    return [DefaultInfo(), Holder(entries = ts.project_as_json("j"))]
r = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("proj.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "proj.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate rule storing TSetJsonProjection in a provider.
    let err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "a.txt".to_string(),
                    package: String::new(),
                })),
            )])))
        },
        &host,
    )
    .err()
    .unwrap();

    // Assert: storing the projection in a provider fails with a clear message.
    assert!(err.to_string().contains("tset_json_projection"), "{err}");
}

#[test]
fn json_serialization_rejects_absolute_cmd_args_and_tset_errors() {
    // Arrange: rules passing absolute cmd_args to write_json and unserializable tset values to json.encode.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
_Raw = transitive_set()
def _abs_impl(ctx):
    out = ctx.actions.declare_output("out.json")
    ctx.actions.write_json(out, {"cmd": cmd_args(ctx.attrs.src, absolute = True)})
    return [DefaultInfo(default_output = out)]

def _tset_abs_impl(ctx):
    ts = ctx.actions.tset(_Raw, value = cmd_args(ctx.attrs.src, absolute = True))
    _ = json.encode(ts)
    return [DefaultInfo()]

abs_rule = rule(impl = _abs_impl, attrs = {"src": attrs.source()})
tset_abs_rule = rule(impl = _tset_abs_impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("j.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "j.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    // Act: evaluate both JSON serialization failures.
    let abs_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "abs_rule").unwrap(),
        &owner,
        Some(frozen.clone()),
        |heap| alloc_src_attr(heap, &repo, "a.txt", ""),
        &host,
    )
    .err()
    .unwrap();
    let tset_err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "tset_abs_rule").unwrap(),
        &owner,
        Some(frozen),
        |heap| alloc_src_attr(heap, &repo, "a.txt", ""),
        &host,
    )
    .err()
    .unwrap();

    // Assert: both errors propagate instead of emitting relative paths or dropping nodes.
    assert!(abs_err.to_string().contains("absolute"), "{abs_err}");
    assert!(tset_err.to_string().contains("absolute"), "{tset_err}");
}

#[test]
fn bzl_exports_shadowed_attrs_and_pure_callable_invalidate_exports() {
    // Arrange: .bzl modules shadowing `attrs` (local and module-level) and `struct` with mutators.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let local_v1 = r#"
REG = {}
def _h(attrs):
    attrs.put(REG, "k", "v1")
_ = _h(x)
"#;
    let local_v2 = r#"
REG = {}
def _h(attrs):
    attrs.put(REG, "k", "v2")
_ = _h(x)
"#;
    let mod_attrs_v1 = r#"
REG = {}
def _m(d, k, v):
    d[k] = v
attrs = struct(put = _m)
_ = attrs.put(REG, "k", "v1")
"#;
    let mod_attrs_v2 = r#"
REG = {}
def _m(d, k, v):
    d[k] = v
attrs = struct(put = _m)
_ = attrs.put(REG, "k", "v2")
"#;
    let mod_struct_v1 = r#"
REG = {}
def _m(d, k, v):
    d[k] = v
struct = _m
_ = struct(REG, "k", "v1")
"#;
    let mod_struct_v2 = r#"
REG = {}
def _m(d, k, v):
    d[k] = v
struct = _m
_ = struct(REG, "k", "v2")
"#;
    let digest = |src: &str| {
        let (ast, loads) = parse_module("m.bzl", src, &repo, "", true, &host).unwrap();
        extract_bzl_exports(&ast, &loads, &BTreeMap::new())
            .finalize_digests(&[])
            .unwrap()
    };

    // Act: compute export digests for each shadowed v1/v2 pair.
    let (l1, l2) = (digest(local_v1), digest(local_v2));
    let (a1, a2) = (digest(mod_attrs_v1), digest(mod_attrs_v2));
    let (s1, s2) = (digest(mod_struct_v1), digest(mod_struct_v2));

    // Assert: shadowing pure builtins causes mutating calls to fold into module_init.
    assert_ne!(l1.get("REG"), l2.get("REG"));
    assert_ne!(a1.get("REG"), a2.get("REG"));
    assert_ne!(s1.get("REG"), s2.get("REG"));
}

#[test]
fn glob_dir_prefix_and_consecutive_slashes_match_correctly() {
    // Arrange: directory tree matching trailing-slash include/exclude and consecutive slashes.
    let dir = tempdir().unwrap();
    write_text(&dir.path().join("src/a.rs"), "");
    write_text(&dir.path().join("src/nested/b.rs"), "");
    write_text(&dir.path().join("build_out/gen.rs"), "");
    write_text(&dir.path().join("a/b/c.txt"), "");

    // Act: run globs with trailing-slash include/exclude and double-slash include.
    let dir_prefix = run_glob(
        dir.path(),
        "",
        &["src/".to_string(), "build_out/".to_string()],
        &["build_*/".to_string()],
    )
    .unwrap();
    let double_slash = run_glob(dir.path(), "", &["a//b/c.txt".to_string()], &[]).unwrap();

    // Assert: trailing slashes match subtrees and consecutive slashes do not prune matches.
    assert_eq!(dir_prefix.files, vec!["src/a.rs", "src/nested/b.rs"]);
    assert_eq!(double_slash.files, vec!["a/b/c.txt"]);
}

#[test]
fn eval_bzl_module_with_names_excludes_callback_slots() {
    // Arrange: a .bzl file defining a rule (which registers a synthetic callback slot).
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    return [DefaultInfo()]
my_rule = rule(impl = _impl, attrs = {})
"#;
    let (ast, _) = parse_module("m.bzl", bzl, &repo, "", true, &host).unwrap();

    // Act: evaluate module returning all binding names.
    let (_, names, _) =
        eval_bzl_module_with_names(&repo, "m.bzl", "", ast, &HashMap::new(), &host).unwrap();

    // Assert: synthetic callback slot names are filtered out of returned names.
    assert!(names.contains(&"my_rule".to_string()));
    assert!(!names.iter().any(|name| name.starts_with("__weld_cb_")));
}

#[test]
fn unpack_i64_and_dynamic_input_read_string_behave_correctly() {
    // Arrange: Starlark strings, ints, and a DynamicInputArtifact handle on a temp heap.
    let mut results = None;

    // Act: inspect unpack_i64 across types and call DynamicInputArtifact.read_string().
    Module::with_temp_heap(|module| {
        let heap = module.heap();
        let str_num = conv_attr::unpack_i64(heap.alloc("42"));
        let int_num = conv_attr::unpack_i64(heap.alloc(42i32));
        let handle = heap.alloc(DynamicInputArtifact::new(
            ArtifactId::Source {
                repo: RepoId::root(),
                path: "in.txt".to_string(),
                package: String::new(),
            },
            "hello".to_string(),
        ));
        let mut eval = starlark::eval::Evaluator::new(&module);
        let read_fn = handle.get_attr("read_string", heap).unwrap().unwrap();
        let content = eval.eval_function(read_fn, &[], &[]).unwrap();
        results = Some((str_num, int_num, content.unpack_str().map(str::to_string)));
    });

    // Assert: string "42" is rejected, int 42 unpacks, and read_string returns exact content.
    assert_eq!(results, Some((None, Some(42), Some("hello".to_string()))));
}

#[test]
fn expand_env_does_not_duplicate_hidden_inputs() {
    // Arrange: a rule invoking ctx._expand_env with srcs and multiple env entries.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    env = ctx._expand_env(
        {"A": "1", "B": "$(SRCS)"},
        srcs = [ctx.attrs.src],
        deps = [],
        tools = [],
        outs = {},
        ordered_outs = [],
    )
    return [DefaultInfo(), TestInfo(name = "t", command = cmd_args("true"), env = env)]
r = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let (ast, _) = parse_module("env.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "env.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(AllocStruct([(
                "src",
                heap.alloc(StarlarkArtifact::new(ArtifactId::Source {
                    repo: repo.clone(),
                    path: "a.txt".to_string(),
                    package: String::new(),
                })),
            )])))
        },
        &host,
    )
    .unwrap();

    // Assert: env entries do not duplicate srcs in hidden while macro expansion still references src.
    let test_info = out
        .analysis
        .providers
        .get(&CanonicalProviderId::test_info())
        .unwrap();
    let Some(ProviderValue::Dict(env)) = test_info.get("env") else {
        panic!("expected env dict");
    };
    let Some(ProviderValue::CmdArgs(a_spec)) = env.get("A") else {
        panic!("expected CmdArgs for A");
    };
    let Some(ProviderValue::CmdArgs(b_spec)) = env.get("B") else {
        panic!("expected CmdArgs for B");
    };
    assert!(a_spec.hidden.is_empty());
    assert!(b_spec.hidden.is_empty());
    assert_eq!(b_spec.parts.len(), 1);
}

fn empty_attrs<'v>(heap: Heap<'v>) -> Result<Value<'v>> {
    Ok(heap.alloc(AllocStruct([] as [(&str, Value<'_>); 0])))
}

#[test]
fn starlark_to_json_float_round_trips_and_rejects_non_finite() {
    // Arrange: JSON with a float value decoded onto a Starlark heap and a NaN float.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    decoded = json.decode('{"x": 1.5}')
    encoded = json.encode(decoded)
    return [DefaultInfo(), OutInfo(encoded = encoded)]
OutInfo = provider(fields = ["encoded"])
r = rule(impl = _impl, attrs = {})
"#;
    let bad_bzl = r#"
def _impl(ctx):
    return [DefaultInfo(), OutInfo(encoded = json.encode(float("nan")))]
OutInfo = provider(fields = ["encoded"])
r = rule(impl = _impl, attrs = {})
"#;
    let (ast, _) = parse_module("ok.bzl", bzl, &repo, "", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "ok.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let (bad_ast, _) = parse_module("bad.bzl", bad_bzl, &repo, "", true, &host).unwrap();
    let (bad_frozen, _) =
        eval_bzl_module(&repo, "bad.bzl", "", bad_ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate both rules.
    let ok = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen.clone()),
        empty_attrs,
        &host,
    )
    .unwrap();
    let err = eval_rule_impl(
        &lookup_bzl_rule(&bad_frozen, "r").unwrap(),
        &owner,
        Some(bad_frozen),
        empty_attrs,
        &host,
    )
    .err()
    .unwrap();

    // Assert: finite float round-trips and non-finite float fails cleanly.
    let out_id = CanonicalProviderId {
        repo,
        bzl_path: "ok.bzl".to_string(),
        name: "OutInfo".to_string(),
    };
    assert_eq!(
        ok.analysis.providers.get(&out_id).unwrap().get("encoded"),
        Some(&ProviderValue::Str("{\"x\":1.5}".to_string()))
    );
    assert!(err.to_string().contains("non-finite float"), "{err}");
}

#[test]
fn provider_empty_fields_rejects_kwargs_while_omitted_accepts() {
    // Arrange: one marker provider with fields = [] and one unconstrained provider().
    let host = TestHost::empty();
    let repo = RepoId::root();
    let ok_bzl = r#"
AnyInfo = provider()
EmptyInfo = provider(fields = [])
def _impl(ctx):
    return [DefaultInfo(), EmptyInfo(), AnyInfo(extra = 1)]
r = rule(impl = _impl, attrs = {})
"#;
    let bad_bzl = r#"
EmptyInfo = provider(fields = [])
def _impl(ctx):
    return [DefaultInfo(), EmptyInfo(extra = 1)]
r = rule(impl = _impl, attrs = {})
"#;
    let (ok_ast, _) = parse_module("ok.bzl", ok_bzl, &repo, "", true, &host).unwrap();
    let (ok_frozen, _) =
        eval_bzl_module(&repo, "ok.bzl", "", ok_ast, &HashMap::new(), &host).unwrap();
    let (bad_ast, _) = parse_module("bad.bzl", bad_bzl, &repo, "", true, &host).unwrap();
    let (bad_frozen, _) =
        eval_bzl_module(&repo, "bad.bzl", "", bad_ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate valid and invalid marker provider invocations.
    let ok = eval_rule_impl(
        &lookup_bzl_rule(&ok_frozen, "r").unwrap(),
        &owner,
        Some(ok_frozen),
        empty_attrs,
        &host,
    );
    let err = eval_rule_impl(
        &lookup_bzl_rule(&bad_frozen, "r").unwrap(),
        &owner,
        Some(bad_frozen),
        empty_attrs,
        &host,
    )
    .err()
    .unwrap();

    // Assert: omitted fields accepts kwargs while explicit empty fields rejects them.
    assert!(ok.is_ok());
    assert!(
        err.to_string().contains("unexpected field 'extra'"),
        "{err}"
    );
}

#[test]
fn provider_field_typ_kwarg_is_rejected_as_positional_only() {
    // Arrange: .bzl attempting to pass _typ by keyword to provider_field.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
Bad = provider(fields = {"x": provider_field(_typ = str)})
"#;
    let (ast, _) = parse_module("bad.bzl", bzl, &repo, "", true, &host).unwrap();

    // Act: evaluate the .bzl module.
    let err = eval_bzl_module(&repo, "bad.bzl", "", ast, &HashMap::new(), &host)
        .err()
        .unwrap();

    // Assert: _typ is not accepted as a keyword argument.
    assert!(err.to_string().contains("_typ"), "{err}");
}

#[test]
fn starlark_dir_attr_and_missing_provider_subtarget_are_reported() {
    // Arrange: a label, artifact, and subtarget dep on a Starlark heap.
    let mut dirs = None;
    let mut err_msg = String::new();
    let repo = RepoId::root();
    let target = CanonicalLabel::new(repo.clone(), "pkg", "lib").unwrap();
    let art_id = ArtifactId::Source {
        repo,
        path: "pkg/a.txt".to_string(),
        package: "pkg".to_string(),
    };

    // Act: inspect dir_attr on all three types and index a missing provider on the dep.
    Module::with_temp_heap(|module| {
        let heap = module.heap();
        let art = heap.alloc(StarlarkArtifact::new(art_id));
        let lbl = heap.alloc(StarlarkLabel::new(target.clone(), Some("hdr".to_string())));
        let dep = heap.alloc(StarlarkDep::new(
            target,
            Some("hdr".to_string()),
            ProviderMap::new(),
            "",
        ));
        let run_info = heap.alloc(ProviderType::builtin(
            CanonicalProviderId::run_info(),
            &["args"],
            BTreeMap::new(),
        ));
        dirs = Some((art.dir_attr(), lbl.dir_attr(), dep.dir_attr()));
        err_msg = dep.at(run_info, heap).err().unwrap().to_string();
    });

    // Assert: dir_attr lists attributes and missing-provider error retains [hdr].
    let (art_dir, lbl_dir, dep_dir) = dirs.unwrap();
    assert!(art_dir.contains(&"short_path".to_string()));
    assert!(lbl_dir.contains(&"sub_target".to_string()));
    assert!(dep_dir.contains(&"providers".to_string()));
    assert!(err_msg.contains("//pkg:lib[hdr]"), "{err_msg}");
}

#[test]
fn actions_write_dir_and_map_reject_invalid_calls_and_duplicates() {
    // Arrange: three rules violating write gating, normalized dir uniqueness, and map uniqueness.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let write_bzl = r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, 123)
    return [DefaultInfo(default_output = out)]
r = rule(impl = _impl, attrs = {})
"#;
    let dir_bzl = r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out", dir = True)
    ctx.actions.copied_dir(out, {"a": ctx.attrs.src, "./a": ctx.attrs.src})
    return [DefaultInfo(default_output = out)]
r = rule(impl = _impl, attrs = {"src": attrs.source()})
"#;
    let map_bzl = r#"
def _impl(ctx):
    ctx.actions.map("cases", discover = ["ls"], run = ["echo"])
    ctx.actions.map("cases", discover = ["ls"], run = ["echo"])
    return [DefaultInfo()]
r = rule(impl = _impl, attrs = {})
"#;
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let eval_case = |name: &str, src: &str, with_src: bool| {
        let (ast, _) = parse_module(name, src, &repo, "", true, &host).unwrap();
        let (frozen, _) = eval_bzl_module(&repo, name, "", ast, &HashMap::new(), &host).unwrap();
        eval_rule_impl(
            &lookup_bzl_rule(&frozen, "r").unwrap(),
            &owner,
            Some(frozen),
            |heap| {
                if with_src {
                    alloc_src_attr(heap, &repo, "a.txt", "")
                } else {
                    empty_attrs(heap)
                }
            },
            &host,
        )
        .err()
        .unwrap()
        .to_string()
    };

    // Act: evaluate all three invalid rule implementations.
    let write_err = eval_case("w.bzl", write_bzl, false);
    let dir_err = eval_case("d.bzl", dir_bzl, true);
    let map_err = eval_case("m.bzl", map_bzl, false);

    // Assert: each invalid call returns an explicit error.
    assert!(
        write_err.contains("actions.write expects str, cmd_args, or list"),
        "{write_err}"
    );
    assert!(dir_err.contains("duplicate dir entry path"), "{dir_err}");
    assert!(map_err.contains("duplicate actions.map name"), "{map_err}");
}

#[test]
fn bzl_exports_lambda_default_arg_mutation_invalidates_exports() {
    // Arrange: two .bzl modules where a top-level lambda default argument invokes a mutating helper.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = r#"
REG = {}
def _mut(d, v):
    d["k"] = v
F = lambda x = _mut(REG, "v1"): x
def get():
    return REG["k"]
"#;
    let src_v2 = r#"
REG = {}
def _mut(d, v):
    d["k"] = v
F = lambda x = _mut(REG, "v2"): x
def get():
    return REG["k"]
"#;
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both module versions.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: eager lambda default call is folded into module_init, invalidating get.
    assert_ne!(d1.get("get"), d2.get("get"));
}

#[test]
fn parse_visibility_resolves_repo_aliases_and_trims_public() {
    // Arrange: host mapping alias "ext" to canonical repo "canonical_ext".
    struct AliasHost;
    impl EvalHost for AliasHost {
        fn resolve_repo_alias(&self, _from_repo: &RepoId, alias: &str) -> Result<RepoId> {
            match alias {
                "ext" => RepoId::parse("canonical_ext"),
                other => bail!("unknown repo alias '@{other}'"),
            }
        }
        fn read_config(&self, _section: &str, _key: &str) -> Option<String> {
            None
        }
    }
    let host = AliasHost;
    let repo = RepoId::root();
    let dir = tempdir().unwrap();
    let build = r#"
export_file(name = "aliased", src = "a.txt", visibility = ["@ext//pkg:target"])
export_file(name = "pub", src = "a.txt", visibility = ["  PUBLIC  "])
"#;
    let bad_build = r#"
export_file(name = "bad", src = "a.txt", visibility = ["@missing//pkg"])
"#;
    let (ast, _) = parse_module("BUILD", build, &repo, "", false, &host).unwrap();
    let (bad_ast, _) = parse_module("BUILD", bad_build, &repo, "", false, &host).unwrap();

    // Act: evaluate valid and invalid BUILD files.
    let out = eval_build_file(&repo, "", dir.path(), ast, &HashMap::new(), &host).unwrap();
    let err = eval_build_file(&repo, "", dir.path(), bad_ast, &HashMap::new(), &host)
        .err()
        .unwrap();

    // Assert: alias is rewritten to @canonical_ext, PUBLIC is trimmed, and unknown alias fails.
    let aliased_vis = &out.targets.get("//:aliased").unwrap().visibility;
    let pub_vis = &out.targets.get("//:pub").unwrap().visibility;
    assert_eq!(
        *aliased_vis,
        Visibility::Patterns(vec!["@canonical_ext//pkg:target".to_string()])
    );
    assert_eq!(*pub_vis, Visibility::Public);
    assert!(
        err.to_string().contains("unknown repo alias '@missing'"),
        "{err}"
    );
}

#[test]
fn expand_inline_exe_joins_multi_arg_run_info_with_spaces() {
    // Arrange: a dependency exposing a multi-argument RunInfo referenced via inline $(exe ...).
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    spec = ctx._expand_cmd(
        ["prefix=$(exe //pkg:tool)"],
        srcs = [],
        deps = [ctx.attrs.tool],
        tools = [],
        outs = {},
        ordered_outs = [],
    )
    return [DefaultInfo(), CmdInfo(cmd = spec)]
CmdInfo = provider(fields = ["cmd"])
r = rule(impl = _impl, attrs = {"tool": attrs.dep()})
"#;
    let (ast, _) = parse_module("e.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "e.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let tool_label = CanonicalLabel::new(repo.clone(), "pkg", "tool").unwrap();
    let bin_art = ArtifactId::Source {
        repo: repo.clone(),
        path: "pkg/bin".to_string(),
        package: "pkg".to_string(),
    };
    let mut run_fields = BTreeMap::new();
    run_fields.insert(
        "args".to_string(),
        ProviderValue::CmdArgs(CmdArgsSpec {
            parts: vec![
                CmdArgPart::Artifact(bin_art),
                CmdArgPart::Literal("--flag".to_string()),
            ],
            ..CmdArgsSpec::default()
        }),
    );
    let mut tool_providers = ProviderMap::new();
    tool_providers.insert(CanonicalProviderId::run_info(), run_fields);
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "consumer").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule and render the expanded command.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        |heap| {
            Ok(heap.alloc(AllocStruct([(
                "tool",
                heap.alloc(StarlarkDep::new(tool_label, None, tool_providers, "")),
            )])))
        },
        &host,
    )
    .unwrap();
    let cmd_id = CanonicalProviderId {
        repo,
        bzl_path: "e.bzl".to_string(),
        name: "CmdInfo".to_string(),
    };
    let Some(ProviderValue::CmdArgs(spec)) =
        out.analysis.providers.get(&cmd_id).unwrap().get("cmd")
    else {
        panic!("expected CmdArgs");
    };
    let rendered = spec.render_args(None, &|_| None).unwrap();

    // Assert: inline $(exe ...) space-joins the RunInfo parts instead of gluing them together.
    assert_eq!(rendered, vec!["prefix=pkg/bin --flag"]);
}

#[test]
fn glob_empty_include_skips_observer_calls() {
    // Arrange: an observer that panics if invoked.
    let dir = tempdir().unwrap();

    // Act: run glob with an empty include list.
    let res = glob::run_glob_with_observer(dir.path(), "", &[], &[], &|_, _| {
        panic!("observer should not be called for empty include");
    })
    .unwrap();

    // Assert: empty result is returned without observing any directory.
    assert!(res.files.is_empty());
    assert!(res.observed_dirs.is_empty());
}

#[test]
fn bzl_exports_deferred_def_cmd_args_mutation_preserves_unrelated_exports() {
    // Arrange: two .bzl versions changing a mutating call inside an uncalled def.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = r#"
CONST = 1
def builder():
    return cmd_args().add("-Wall")
def unrelated():
    return CONST
"#;
    let src_v2 = r#"
CONST = 1
def builder():
    return cmd_args().add("-Werror")
def unrelated():
    return CONST
"#;
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both module versions.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: builder digest changes while uncalled deferred mutation leaves unrelated exports intact.
    assert_ne!(d1.get("builder"), d2.get("builder"));
    assert_eq!(d1.get("CONST"), d2.get("CONST"));
    assert_eq!(d1.get("unrelated"), d2.get("unrelated"));
}

#[test]
fn bzl_exports_deferred_def_called_at_init_invalidates_exports() {
    // Arrange: two .bzl versions where module init invokes a def calling cmd_args().add().
    let host = TestHost::empty();
    let repo = RepoId::root();
    let src_v1 = r#"
CONST = 1
def builder():
    return cmd_args().add("-Wall")
X = builder()
"#;
    let src_v2 = r#"
CONST = 1
def builder():
    return cmd_args().add("-Werror")
X = builder()
"#;
    let (ast1, loads1) = parse_module("m.bzl", src_v1, &repo, "", true, &host).unwrap();
    let (ast2, loads2) = parse_module("m.bzl", src_v2, &repo, "", true, &host).unwrap();

    // Act: compute per-export digests for both module versions.
    let d1 = extract_bzl_exports(&ast1, &loads1, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();
    let d2 = extract_bzl_exports(&ast2, &loads2, &BTreeMap::new())
        .finalize_digests(&[])
        .unwrap();

    // Assert: calling the mutating def at load time still invalidates CONST.
    assert_ne!(d1.get("CONST"), d2.get("CONST"));
}

#[test]
fn conv_attr_cyclic_containers_return_error() {
    // Arrange: cyclic Starlark list and dict snippets.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (list_ast, _) = parse_module(
        "cycle_list.bzl",
        r#"
a = []
a.append(a)
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let (dict_ast, _) = parse_module(
        "cycle_dict.bzl",
        r#"
d = {}
d["k"] = d
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let mut errors = Vec::new();

    // Act: convert cyclic list and dict to RawAttrValue and ProviderValue.
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(list_ast, bzl_globals()).unwrap();
        let list_val = module.get("a").unwrap();
        errors.push(
            conv_attr::starlark_to_raw_attr(list_val)
                .err()
                .unwrap()
                .to_string(),
        );
        errors.push(
            conv_attr::starlark_to_provider_value(list_val)
                .err()
                .unwrap()
                .to_string(),
        );
    });
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(dict_ast, bzl_globals()).unwrap();
        let dict_val = module.get("d").unwrap();
        errors.push(
            conv_attr::starlark_to_raw_attr(dict_val)
                .err()
                .unwrap()
                .to_string(),
        );
        errors.push(
            conv_attr::starlark_to_provider_value(dict_val)
                .err()
                .unwrap()
                .to_string(),
        );
    });

    // Assert: all four conversions report a cycle error instead of overflowing the stack.
    assert_eq!(errors.len(), 4);
    for err in errors {
        assert!(err.contains("cyclic"), "{err}");
    }
}

#[test]
fn conv_attr_i64_overflow_reports_range_error() {
    // Arrange: a Starlark integer outside the signed 64-bit range.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (ast, _) = parse_module("big.bzl", "BIG = 1 << 64\n", &repo, "", true, &host).unwrap();
    let mut errors = Vec::new();

    // Act: convert the overflowing integer to RawAttrValue and ProviderValue.
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(ast, bzl_globals()).unwrap();
        let big = module.get("BIG").unwrap();
        errors.push(
            conv_attr::starlark_to_raw_attr(big)
                .err()
                .unwrap()
                .to_string(),
        );
        errors.push(
            conv_attr::starlark_to_provider_value(big)
                .err()
                .unwrap()
                .to_string(),
        );
    });

    // Assert: both converters report an i64 range overflow rather than unsupported type.
    for err in errors {
        assert!(err.contains("exceeds i64 range"), "{err}");
    }
}

#[test]
fn conv_cmd_json_cyclic_containers_return_error_and_dag_succeeds() {
    // Arrange: cyclic list, cyclic dict, and shared non-cyclic DAG list.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (list_ast, _) = parse_module(
        "cycle_list.bzl",
        r#"
a = []
a.append(a)
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let (dict_ast, _) = parse_module(
        "cycle_dict.bzl",
        r#"
d = {}
d["k"] = d
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let (dag_ast, _) = parse_module(
        "dag.bzl",
        r#"
leaf = [1]
dag = [leaf, leaf]
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let mut errors = Vec::new();
    let mut dag_json = None;

    // Act: pass cyclic containers to JSON/cmd_args/hidden helpers and serialize the shared DAG.
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(list_ast, bzl_globals()).unwrap();
        let list_val = module.get("a").unwrap();
        errors.push(
            starlark_to_json(list_val, None, &|_| None)
                .err()
                .unwrap()
                .to_string(),
        );
        errors.push(
            append_cmd_arg(list_val, &mut Vec::new())
                .err()
                .unwrap()
                .to_string(),
        );
        errors.push(
            collect_hidden_artifacts(list_val, &mut CmdArgsSpec::default())
                .err()
                .unwrap()
                .to_string(),
        );
    });
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(dict_ast, bzl_globals()).unwrap();
        let dict_val = module.get("d").unwrap();
        errors.push(
            starlark_to_json(dict_val, None, &|_| None)
                .err()
                .unwrap()
                .to_string(),
        );
    });
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        eval.eval_module(dag_ast, bzl_globals()).unwrap();
        let dag_val = module.get("dag").unwrap();
        dag_json = Some(starlark_to_json(dag_val, None, &|_| None).unwrap());
    });

    // Assert: cyclic containers fail cleanly while the shared non-cyclic DAG encodes normally.
    assert_eq!(errors.len(), 4);
    for err in errors {
        assert!(err.contains("cyclic"), "{err}");
    }
    assert_eq!(dag_json, Some(json!([[1], [1]])));
}

#[test]
fn cmd_args_hidden_output_artifact_returns_error() {
    // Arrange: a rule passing out.as_output() into cmd_args().hidden(...).
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    _ = cmd_args().hidden(out.as_output())
    return [DefaultInfo()]
r = rule(impl = _impl)
"#;
    let (ast, _) = parse_module("h.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "h.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        empty_attrs,
        &host,
    )
    .err()
    .unwrap();

    // Assert: output artifacts are rejected from cmd_args.hidden.
    assert!(
        err.to_string().contains("does not accept output artifacts"),
        "{err}"
    );
}

#[test]
fn actions_run_conflicting_output_dir_flags_returns_error() {
    // Arrange: a rule declaring the same short_path with dir=False and dir=True in one actions.run.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
def _impl(ctx):
    file_out = ctx.actions.declare_output("out", dir = False)
    dir_out = ctx.actions.declare_output("out", dir = True)
    ctx.actions.run(["tool", file_out.as_output(), dir_out.as_output()])
    return [DefaultInfo()]
r = rule(impl = _impl)
"#;
    let (ast, _) = parse_module("a.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "a.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo, "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let err = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        empty_attrs,
        &host,
    )
    .err()
    .unwrap();

    // Assert: conflicting dir flags are rejected instead of silently deduplicated.
    assert!(err.to_string().contains("conflicting dir flags"), "{err}");
}

#[test]
fn analysis_ctx_dir_attr_lists_primary_attributes() {
    // Arrange: a rule capturing dir(ctx) into a provider field.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
DirInfo = provider(fields = ["names"])
def _impl(ctx):
    return [DefaultInfo(), DirInfo(names = dir(ctx))]
r = rule(impl = _impl)
"#;
    let (ast, _) = parse_module("d.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "d.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule implementation.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        empty_attrs,
        &host,
    )
    .unwrap();
    let info_id = CanonicalProviderId {
        repo,
        bzl_path: "d.bzl".to_string(),
        name: "DirInfo".to_string(),
    };
    let Some(ProviderValue::List(names)) =
        out.analysis.providers.get(&info_id).unwrap().get("names")
    else {
        panic!("expected DirInfo.names list");
    };

    // Assert: dir(ctx) includes label, attrs, and actions.
    for attr in ["label", "attrs", "actions"] {
        assert!(
            names.contains(&ProviderValue::Str(attr.to_string())),
            "{names:?}"
        );
    }
}

#[test]
fn resolve_visibility_external_repo_targeting_root_preserves_at() {
    // Arrange: external repo "ext" declaring visibility targeting root repo "@//pkg:all".
    struct RootAliasHost;
    impl EvalHost for RootAliasHost {
        fn resolve_repo_alias(&self, _from_repo: &RepoId, alias: &str) -> Result<RepoId> {
            match alias {
                "" => Ok(RepoId::root()),
                other => bail!("unknown repo alias '@{other}'"),
            }
        }
        fn read_config(&self, _section: &str, _key: &str) -> Option<String> {
            None
        }
    }
    let host = RootAliasHost;
    let ext_repo = RepoId::parse("ext").unwrap();
    let dir = tempdir().unwrap();
    let build = r#"
export_file(name = "lib", src = "a.txt", visibility = ["@//pkg:all"])
"#;
    let (ast, _) = parse_module("BUILD", build, &ext_repo, "sub", false, &host).unwrap();
    let owner_label = CanonicalLabel::new(ext_repo.clone(), "sub", "lib").unwrap();
    let root_caller = CanonicalLabel::new(RepoId::root(), "pkg", "app").unwrap();
    let ext_caller = CanonicalLabel::new(ext_repo.clone(), "pkg", "app").unwrap();

    // Act: evaluate the external repo BUILD file.
    let out = eval_build_file(&ext_repo, "sub", dir.path(), ast, &HashMap::new(), &host).unwrap();
    let vis = &out.targets.get("@ext//sub:lib").unwrap().visibility;

    // Assert: leading '@' is preserved so root //pkg:all matches while @ext//pkg:all does not.
    assert_eq!(*vis, Visibility::Patterns(vec!["@//pkg:all".to_string()]));
    assert!(vis.is_visible_to(&root_caller, &owner_label));
    assert!(!vis.is_visible_to(&ext_caller, &owner_label));
}

#[test]
fn expand_nested_shell_substitution_expands_inner_macro() {
    // Arrange: a rule expanding a nested $(dirname $(OUT out)) token.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
CmdInfo = provider(fields = ["cmd"])
def _impl(ctx):
    out = ctx.actions.declare_output("dir/file.txt")
    spec = ctx._expand_cmd(
        ["mkdir -p $(dirname $(OUT out))"],
        srcs = [],
        deps = [],
        tools = [],
        outs = {"out": out},
        ordered_outs = [out],
    )
    return [DefaultInfo(), CmdInfo(cmd = spec)]
r = rule(impl = _impl)
"#;
    let (ast, _) = parse_module("n.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "n.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };
    let expected_out = ArtifactId::Declared {
        owner: owner.clone(),
        action_idx: 0,
        short_path: "dir/file.txt".to_string(),
        is_dir: false,
    }
    .canonical_rel_path();

    // Act: evaluate the rule and render the expanded command.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        empty_attrs,
        &host,
    )
    .unwrap();
    let cmd_id = CanonicalProviderId {
        repo,
        bzl_path: "n.bzl".to_string(),
        name: "CmdInfo".to_string(),
    };
    let Some(ProviderValue::CmdArgs(spec)) =
        out.analysis.providers.get(&cmd_id).unwrap().get("cmd")
    else {
        panic!("expected CmdArgs");
    };
    let rendered = spec.render_args(None, &|_| None).unwrap();

    // Assert: inner $(OUT out) expands inside the outer shell substitution.
    assert_eq!(
        rendered,
        vec![format!("mkdir -p $(dirname {expected_out})")]
    );
}

#[test]
fn expand_unknown_shell_sub_preserves_whitespace_and_empty_out() {
    // Arrange: a rule expanding shell substitutions with extra spaces and an empty $(OUT ).
    let host = TestHost::empty();
    let repo = RepoId::root();
    let bzl = r#"
CmdInfo = provider(fields = ["cmd"])
def _impl(ctx):
    spec = ctx._expand_cmd(
        ["$(printf  '%s'  x)", "$(echo a )", "$(OUT )"],
        srcs = [],
        deps = [],
        tools = [],
        outs = {},
        ordered_outs = [],
    )
    return [DefaultInfo(), CmdInfo(cmd = spec)]
r = rule(impl = _impl)
"#;
    let (ast, _) = parse_module("w.bzl", bzl, &repo, "pkg", true, &host).unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "w.bzl", "pkg", ast, &HashMap::new(), &host).unwrap();
    let owner = ConfiguredLabel {
        target: CanonicalLabel::new(repo.clone(), "pkg", "t").unwrap(),
        config: ConfigId("cfg".to_string()),
    };

    // Act: evaluate the rule and render the expanded command.
    let out = eval_rule_impl(
        &lookup_bzl_rule(&frozen, "r").unwrap(),
        &owner,
        Some(frozen),
        empty_attrs,
        &host,
    )
    .unwrap();
    let cmd_id = CanonicalProviderId {
        repo,
        bzl_path: "w.bzl".to_string(),
        name: "CmdInfo".to_string(),
    };
    let Some(ProviderValue::CmdArgs(spec)) =
        out.analysis.providers.get(&cmd_id).unwrap().get("cmd")
    else {
        panic!("expected CmdArgs");
    };
    let rendered = spec.render_args(None, &|_| None).unwrap();

    // Assert: unknown substitutions keep exact whitespace and empty $(OUT ) stays literal.
    assert_eq!(
        rendered,
        vec!["$(printf  '%s'  x)", "$(echo a )", "$(OUT )"]
    );
}

#[test]
fn glob_excludes_subtree_prunes_excluded_dirs() {
    // Arrange: matching files inside src, vendor, and node_modules directories.
    let dir = tempdir().unwrap();
    write_text(&dir.path().join("src/main.rs"), "fn main() {}");
    write_text(&dir.path().join("vendor/dep.rs"), "fn dep() {}");
    write_text(&dir.path().join("node_modules/pkg/index.rs"), "fn idx() {}");
    let seen_dirs = RefCell::new(Vec::new());

    // Act: run glob excluding vendor/** and node_modules/ while recording observed directories.
    let res = glob::run_glob_with_observer(
        dir.path(),
        "",
        &["**/*.rs".to_string()],
        &["vendor/**".to_string(), "node_modules/".to_string()],
        &|root, dirs| {
            seen_dirs.borrow_mut().extend(dirs.iter().cloned());
            crate::changes::observe_dirs_batch(root, dirs)
        },
    )
    .unwrap();
    let file_exclude_res = glob::run_glob(
        dir.path(),
        "",
        &["**/*.rs".to_string()],
        &["vendor".to_string()],
    )
    .unwrap();

    // Assert: excluded subtrees are never observed while bare file excludes do not prune dirs.
    assert_eq!(res.files, vec!["src/main.rs"]);
    let observed = seen_dirs.into_inner();
    assert!(
        !observed.iter().any(|d| d.starts_with("vendor")),
        "{observed:?}"
    );
    assert!(
        !observed.iter().any(|d| d.starts_with("node_modules")),
        "{observed:?}"
    );
    assert!(
        file_exclude_res
            .files
            .contains(&"vendor/dep.rs".to_string())
    );
}

#[test]
fn is_host_env_tracked_ignores_path_case_insensitively() {
    // Arrange: environment variable keys differing in case.
    let path_upper = "PATH";
    let path_mixed = "Path";
    let custom = "CUSTOM_TOOL";

    // Act: classify each key for host-file dependency tracking.
    let upper_tracked = is_host_env_tracked(path_upper);
    let mixed_tracked = is_host_env_tracked(path_mixed);
    let custom_tracked = is_host_env_tracked(custom);

    // Assert: PATH variants are untracked while custom keys remain tracked.
    assert!(!upper_tracked);
    assert!(!mixed_tracked);
    assert!(custom_tracked);
}

#[test]
fn rule_frozen_func_holder_keeps_owning_heap_alive() {
    // Arrange: bind a frozen callable returning a frozen list literal from a separate module.
    let host = TestHost::empty();
    let repo = RepoId::root();
    let (ast, _) = parse_module(
        "ret.bzl",
        r#"
DATA = ["from_bzl"]
def get_data():
    return DATA
"#,
        &repo,
        "",
        true,
        &host,
    )
    .unwrap();
    let (frozen, _) = eval_bzl_module(&repo, "ret.bzl", "", ast, &HashMap::new(), &host).unwrap();
    let holder = FrozenFuncHolder::default();
    holder.bind(frozen.get("get_data").unwrap());
    drop(frozen);
    let mut observed = None;

    // Act: call the holder, drop it while the returned value is still live, then read the value.
    Module::with_temp_heap(|module| {
        let mut eval = starlark::eval::Evaluator::new(&module);
        let returned = holder.call(&mut eval, &[]).unwrap();
        drop(eval);
        drop(holder);
        observed = Some(returned.to_str());
    });

    // Assert: the evaluator module heap kept the owning frozen heap alive.
    assert_eq!(observed.as_deref(), Some("[\"from_bzl\"]"));
}
