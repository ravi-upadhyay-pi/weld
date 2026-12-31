use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;

use tempfile::tempdir;

use super::CanonicalLabel;
use super::LabelRef;
use super::RepoId;
use super::TargetPattern;
#[cfg(unix)]
use super::infer_current_package;
use super::join_repo_rel;
use super::normalize_package;
use super::normalize_rel_path;
use super::resolve_bzl_load;
use super::unwrap_location_ref;
use super::validate_target_name;

#[test]
fn parse_shorthand_package_label_expands_default_target_name() {
    // Arrange: a package path with no explicit target suffix.
    let raw = "//foo/bar";
    let repo = RepoId::root();

    // Act: parse the shorthand label from root repo.
    let label = CanonicalLabel::parse(raw, &repo, "").unwrap();

    // Assert: default name equals the final package segment.
    assert_eq!(label.package, "foo/bar");
    assert_eq!(label.name, "bar");
    assert_eq!(label.canonical(), "//foo/bar:bar");
}

#[test]
fn parse_relative_and_external_repo_labels_preserve_repo_identity() {
    // Arrange: an external repo identifier.
    let ext_repo = RepoId::parse("libs").unwrap();

    // Act: parse relative, root-qualified, and external labels.
    let relative = CanonicalLabel::parse(":helper", &ext_repo, "math/vec").unwrap();
    let root_ref = CanonicalLabel::parse("@//tools:fmt", &ext_repo, "math").unwrap();
    let other_ref = CanonicalLabel::parse("@other//pkg", &ext_repo, "").unwrap();

    // Assert: each label binds to its exact repository.
    assert_eq!(relative.canonical(), "@libs//math/vec:helper");
    assert_eq!(root_ref.canonical(), "//tools:fmt");
    assert_eq!(other_ref.canonical(), "@other//pkg:pkg");
}

#[test]
fn parse_recursive_patterns_binds_to_current_or_explicit_repo() {
    // Arrange: an external repository ID.
    let ext_repo = RepoId::parse("dep").unwrap();

    // Act: parse patterns from root and external repo contexts.
    let root_all = TargetPattern::parse("//...", &RepoId::root(), "").unwrap();
    let ext_sub = TargetPattern::parse("//sub/...", &ext_repo, "").unwrap();
    let explicit_ext = TargetPattern::parse("@other//pkg/...", &RepoId::root(), "").unwrap();
    let pkg_all = TargetPattern::parse(":all", &ext_repo, "a/b").unwrap();

    // Assert: recursive patterns never leak outside their bound repo.
    assert_eq!(
        root_all,
        TargetPattern::Recursive(RepoId::root(), String::new())
    );
    assert_eq!(
        ext_sub,
        TargetPattern::Recursive(ext_repo.clone(), "sub".to_string())
    );
    assert_eq!(
        explicit_ext,
        TargetPattern::Recursive(RepoId::parse("other").unwrap(), "pkg".to_string())
    );
    assert_eq!(pkg_all, TargetPattern::Package(ext_repo, "a/b".to_string()));
}

#[test]
fn target_pattern_parse_triple_slash_recursive_returns_error() {
    // Arrange: malformed recursive pattern with empty package prefix before `/...`.
    let raw = "///...";

    // Act: parse the malformed pattern.
    let result = TargetPattern::parse(raw, &RepoId::root(), "");

    // Assert: triple-slash recursive pattern is rejected.
    assert!(result.is_err());
}

#[test]
fn repo_id_parse_dot_and_whitespace_returns_error() {
    // Arrange: disallowed dot segments and untrimmed whitespace IDs.
    let invalid = [".", "..", " libs", "libs ", "a b"];

    // Act: attempt to parse each candidate RepoId.
    let results: Vec<_> = invalid.into_iter().map(RepoId::parse).collect();

    // Assert: every invalid RepoId is rejected without trimming.
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn normalize_package_invalid_chars_returns_error() {
    // Arrange: packages containing `:`, brackets, or ASCII whitespace.
    let invalid = ["a:b", "a[b]", "a b", "a\tb", ". "];

    // Act: attempt to normalize each package string.
    let results: Vec<_> = invalid.into_iter().map(normalize_package).collect();

    // Assert: all malformed package paths are rejected.
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn validate_target_name_whitespace_returns_error() {
    // Arrange: target names containing whitespace.
    let invalid = ["foo bar", "foo\tbar", " leading"];

    // Act: validate each target name.
    let results: Vec<_> = invalid.into_iter().map(validate_target_name).collect();

    // Assert: whitespace in target names is rejected.
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn canonical_label_deserialize_non_canonical_returns_error() {
    // Arrange: JSON strings that parse loosely but are not canonical form.
    let inputs = [
        "\"//foo/./bar:bar\"",
        "\"@//pkg:a\"",
        "\" //pkg:a\"",
        "\"//pkg\"",
    ];

    // Act: attempt to deserialize each string as a CanonicalLabel.
    let results: Vec<Result<CanonicalLabel, _>> =
        inputs.into_iter().map(serde_json::from_str).collect();

    // Assert: non-canonical strings are rejected strictly.
    assert!(results.iter().all(Result::is_err));
}

#[test]
fn parse_brackets_in_target_name_returns_error() {
    // Arrange: a label with brackets embedded inside the target name.
    let bad_target = "//pkg:bad[name]";

    // Act: parse as a CanonicalLabel.
    let result = CanonicalLabel::parse(bad_target, &RepoId::root(), "");

    // Assert: brackets in target names are rejected.
    assert!(result.is_err());
}

#[test]
fn label_ref_parse_nested_subtarget_normalizes_and_separates_root_namespace() {
    // Arrange: a relative subtarget plus `//:app` and `//_root:app`.
    let repo = RepoId::root();
    let root_app = CanonicalLabel::parse("//:app", &repo, "").unwrap();
    let pkg_root_app = CanonicalLabel::parse("//_root:app", &repo, "").unwrap();

    // Act: parse the subtarget label and compute output directories.
    let nested = LabelRef::parse("//pkg:app[./dir/a.txt]", &repo, "").unwrap();

    // Assert: subtarget is normalized and output namespaces stay disjoint.
    assert_eq!(nested.canonical(), "//pkg:app[dir/a.txt]");
    assert_ne!(root_app.out_rel_dir(), pkg_root_app.out_rel_dir());
}

#[test]
fn resolve_bzl_load_relative_canonical_and_external_returns_repo_and_path() {
    // Arrange: an external repo context.
    let current = RepoId::parse("app").unwrap();

    // Act: resolve relative, canonical, and cross-repo `.bzl` loads.
    let rel = resolve_bzl_load(":defs.bzl", &current, "./pkg/sub").unwrap();
    let abs = resolve_bzl_load("//tools:macros.bzl", &current, "pkg/sub").unwrap();
    let ext = resolve_bzl_load("@rules//lang:rust.bzl", &current, "pkg/sub").unwrap();

    // Assert: each resolves to the normalized `(repo, repo_relative_path)`.
    assert_eq!(rel, (current.clone(), "pkg/sub/defs.bzl".to_string()));
    assert_eq!(abs, (current, "tools/macros.bzl".to_string()));
    assert_eq!(
        ext,
        (RepoId::parse("rules").unwrap(), "lang/rust.bzl".to_string())
    );
}

#[test]
fn resolve_bzl_load_extra_colon_returns_error() {
    // Arrange: `.bzl` load strings containing an extra colon in the filename.
    let current = RepoId::root();

    // Act: attempt to resolve both relative and absolute malformed loads.
    let rel = resolve_bzl_load(":a:b.bzl", &current, "pkg");
    let abs = resolve_bzl_load("//pkg:a:b.bzl", &current, "");

    // Assert: both are rejected.
    assert!(rel.is_err());
    assert!(abs.is_err());
}

#[test]
fn path_helpers_normalize_and_reject_traversal() {
    // Arrange: one traversal path and one clean package join.
    let traversal = "pkg/../../secret";

    // Act: invoke path helpers.
    let bad = normalize_rel_path(traversal);
    let joined = join_repo_rel("pkg", "./a/b.txt").unwrap();

    // Assert: traversal is rejected and clean path joins properly.
    assert!(bad.is_err());
    assert_eq!(joined, "pkg/a/b.txt");
}

#[test]
fn unwrap_location_ref_valid_and_malformed_inputs_handled_strictly() {
    // Arrange: valid macros and malformed nested/whitespace inputs.
    let valid_loc = "$(location //pkg:app[out.txt])";
    let valid_exe = "$(exe :tool)";
    let empty = "$(location )";
    let extra_paren = "$(location :a) :b)";
    let nested_macro = "$(location $(exe :t))";
    let whitespace_inner = "$(location :a :b)";

    // Act: unwrap each macro expression.
    let results = [
        unwrap_location_ref(valid_loc),
        unwrap_location_ref(valid_exe),
        unwrap_location_ref(empty),
        unwrap_location_ref(extra_paren),
        unwrap_location_ref(nested_macro),
        unwrap_location_ref(whitespace_inner),
    ];

    // Assert: only single clean macro payloads unwrap.
    assert_eq!(
        results,
        [
            Some("//pkg:app[out.txt]"),
            Some(":tool"),
            None,
            None,
            None,
            None
        ]
    );
}

#[test]
#[cfg(unix)]
fn infer_current_package_symlinked_cwd_canonicalizes_and_strips_prefix() {
    // Arrange: canonical repo directory with a package and a symlink pointing to the repo.
    let tmp = tempdir().unwrap();
    let real_repo = tmp.path().join("real");
    let pkg_dir = real_repo.join("app/sub");
    fs::create_dir_all(&pkg_dir).unwrap();
    let canon_repo = fs::canonicalize(&real_repo).unwrap();
    let link_repo = tmp.path().join("link");
    symlink(&canon_repo, &link_repo).unwrap();

    // Act: infer current package when cwd traverses the symlink.
    let pkg = infer_current_package(&canon_repo, &link_repo.join("app/sub"));

    // Assert: package is inferred cleanly instead of defaulting to root.
    assert_eq!(pkg, "app/sub");
}
