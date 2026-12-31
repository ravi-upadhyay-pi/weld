use std::collections::HashMap;
use std::fs;
use std::process::Command;

use tempfile::tempdir;

use super::eval_build_file;
use super::eval_bzl_module;
use super::glob_matches;
use super::parse_module;

#[test]
fn eval_build_file_macro_from_bzl_and_glob_excludes_subpackage() {
    // Arrange: a repo with a .bzl macro, matching files, and a nested subpackage.
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    fs::write(dir.path().join("b.txt"), "b").unwrap();
    fs::create_dir_all(dir.path().join("subpkg")).unwrap();
    fs::write(dir.path().join("subpkg/BUILD"), "").unwrap();
    fs::write(dir.path().join("subpkg/ignored.txt"), "x").unwrap();
    let bzl_src = r#"
def make_group(name, srcs):
    filegroup(name = name, srcs = srcs)
"#;
    let build_src = r#"
load(":defs.bzl", "make_group")
make_group(name = "all", srcs = glob(["**/*.txt"]))
"#;
    let (bzl_ast, _) = parse_module("defs.bzl", bzl_src, "", true).unwrap();
    let bzl_frozen = eval_bzl_module(bzl_ast, "", &HashMap::new()).unwrap();
    let mut loaded = HashMap::new();
    loaded.insert("defs.bzl".to_string(), bzl_frozen);
    let (build_ast, _loads) = parse_module("BUILD", build_src, "", false).unwrap();

    // Act: evaluate BUILD file with loaded .bzl module.
    let out = eval_build_file(build_ast, dir.path(), "", &loaded).unwrap();

    // Assert: target is registered without subpackage files.
    assert!(out.targets.contains_key("//:all"));
    assert!(out.observed_dirs.contains(&"subpkg".to_string()));
    let json = serde_json::to_string(&out.targets["//:all"]).unwrap();
    assert!(json.contains("a.txt"));
    assert!(json.contains("b.txt"));
    assert!(!json.contains("ignored.txt"));
}

#[test]
fn eval_build_file_genrule_cmd0_location_label_preserves_expression() {
    // Arrange: genrule whose cmd[0] uses a relative $(location :tool) expression.
    let dir = tempdir().unwrap();
    let build_src = r#"
genrule(
    name = "app",
    tools = [":formatter"],
    outs = ["out.txt"],
    cmd = ["$(location :formatter)", "$(OUT out.txt)"],
)
"#;
    let (ast, _) = parse_module("pkg/BUILD", build_src, "pkg", false).unwrap();

    // Act: evaluate BUILD file in nested package `pkg`.
    let out = eval_build_file(ast, dir.path(), "pkg", &HashMap::new()).unwrap();

    // Assert: cmd[0] canonicalizes the inner label without mangling $(location ...).
    let json = serde_json::to_string(&out.targets["//pkg:app"]).unwrap();
    assert!(json.contains("\"$(location //pkg:formatter)\""), "{json}");
}

#[test]
fn eval_build_file_def_statement_in_build_returns_error() {
    // Arrange: BUILD source attempting to define a function.
    let build_src = "def bad():\n    pass\n";

    // Act: parse BUILD file under declarative dialect.
    let result = parse_module("BUILD", build_src, "", false);

    // Assert: function definitions are rejected in BUILD.
    assert!(result.is_err());
}

#[test]
fn eval_build_file_duplicate_target_returns_error() {
    // Arrange: BUILD file declaring the same target name twice.
    let dir = tempdir().unwrap();
    let build_src = r#"
filegroup(name = "dup", srcs = [])
filegroup(name = "dup", srcs = [])
"#;
    let (ast, _loads) = parse_module("BUILD", build_src, "", false).unwrap();

    // Act: evaluate BUILD file.
    let result = eval_build_file(ast, dir.path(), "", &HashMap::new());

    // Assert: duplicate target fails evaluation.
    assert!(result.is_err());
}

#[test]
fn glob_matches_recursive_and_wildcard_patterns_obeys_boundaries() {
    // Arrange: recursive and single-segment patterns.
    let recursive = "**/*.txt";
    let single = "src/*.rs";

    // Act: match representative paths against both patterns.
    let rec_root = glob_matches(recursive, "a.txt");
    let rec_deep = glob_matches(recursive, "x/y/z.txt");
    let single_hit = glob_matches(single, "src/main.rs");
    let single_miss = glob_matches(single, "src/sub/main.rs");

    // Assert: matching obeys segment boundaries.
    assert!(rec_root);
    assert!(rec_deep);
    assert!(single_hit);
    assert!(!single_miss);
}

#[test]
fn eval_build_file_glob_excludes_gitignored_files_dirs_and_ignored_subpackage_build() {
    // Arrange: Git repo with gitignored file, gitignored dir, and a gitignored sub/BUILD next to a kept file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        repo.join(".gitignore"),
        "*.gen\nignored_dir/\nsub/BUILD\n",
    )
    .unwrap();
    fs::write(repo.join("keep.txt"), "ok").unwrap();
    fs::write(repo.join("drop.gen"), "ignored").unwrap();
    fs::create_dir_all(repo.join("ignored_dir")).unwrap();
    fs::write(repo.join("ignored_dir/nested.txt"), "ignored").unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/BUILD"), "").unwrap();
    fs::write(repo.join("sub/keep_in_sub.txt"), "ok").unwrap();
    let build_src = r#"filegroup(name = "all", srcs = glob(["**/*.txt", "**/*.gen"]))"#;
    let (ast, _) = parse_module("BUILD", build_src, "", false).unwrap();

    // Act: evaluate BUILD file with glob inside the Git repo.
    let out = eval_build_file(ast, repo, "", &HashMap::new()).unwrap();

    // Assert: gitignored files/dirs are excluded while non-ignored file next to gitignored sub/BUILD is included.
    let json = serde_json::to_string(&out.targets["//:all"]).unwrap();
    assert!(json.contains("keep.txt"));
    assert!(json.contains("sub/keep_in_sub.txt"));
    assert!(!json.contains("drop.gen"));
    assert!(!json.contains("nested.txt"));
}
