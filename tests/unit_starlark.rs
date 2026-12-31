use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use tempfile::tempdir;

use super::*;
use crate::model::ActionKind;
use crate::model::ArtifactId;
use crate::model::CanonicalLabel;
use crate::model::CanonicalProviderId;
use crate::model::ConfiguredLabel;
use crate::model::ProviderValue;
use crate::model::RawAttrValue;
use crate::model::RepoId;
use crate::model::TraversalOrder;
use crate::starlark::conv_cmd_json::project_tset_args;
use crate::starlark::conv_cmd_json::project_tset_json;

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
        json_projections: [("j".to_string(), serde_json::json!("leaf"))]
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
        json_projections: [("j".to_string(), serde_json::json!("root"))]
            .into_iter()
            .collect(),
        json_projection_inputs: std::collections::BTreeMap::new(),
    };
    let tset = crate::model::TSet {
        root_id: "root".to_string(),
        nodes: [("leaf".to_string(), leaf), ("root".to_string(), root)]
            .into_iter()
            .collect(),
    };

    // Act: project args and json in preorder and postorder.
    let args = project_tset_args(&tset, "p", TraversalOrder::Preorder);
    let json = project_tset_json(&tset, "j", TraversalOrder::Postorder);

    // Assert: ordering matches the requested DAG traversal.
    assert_eq!(args.parts.len(), 2);
    assert_eq!(
        json,
        vec![serde_json::json!("leaf"), serde_json::json!("root")]
    );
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
    assert_eq!(spec.hidden.len(), 1);
    assert_eq!(spec.parts.len(), 2);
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
    assert_eq!(value["short"], "sub/data.txt");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].canonical_rel_path(), "pkg/sub/data.txt");
}
