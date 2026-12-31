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
use crate::starlark::value_conv::project_tset_args;
use crate::starlark::value_conv::project_tset_json;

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
    assert_note = cmd_args(flags, absolute = True)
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
                })],
                ..crate::model::CmdArgsSpec::default()
            },
        )]
        .into_iter()
        .collect(),
        json_projections: [("j".to_string(), serde_json::json!("leaf"))]
            .into_iter()
            .collect(),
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
