use super::CanonicalLabel;
use super::LabelRef;
use super::RepoId;
use super::TargetPattern;
use super::join_repo_rel;
use super::normalize_rel_path;
use super::resolve_bzl_load;
use super::unwrap_location_ref;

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
    // Arrange: a relative label inside an external repo and an explicit `@other` label.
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
    // Arrange: root, package, external, and package-wildcard patterns.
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
fn parse_brackets_in_target_name_and_nested_subtarget_handled_cleanly() {
    // Arrange: invalid target with brackets, valid nested path subtarget, and root vs //_root labels.
    let repo = RepoId::root();
    let bad_target = "//pkg:bad[name]";
    let nested_sub = "//pkg:app[./dir/a.txt]";
    let root_app = CanonicalLabel::parse("//:app", &repo, "").unwrap();
    let pkg_root_app = CanonicalLabel::parse("//_root:app", &repo, "").unwrap();

    // Act: parse labels and compute output dirs.
    let bad_res = CanonicalLabel::parse(bad_target, &repo, "");
    let nested_res = LabelRef::parse(nested_sub, &repo, "").unwrap();

    // Assert: brackets rejected in target names, subtarget normalized, output namespaces disjoint.
    assert!(bad_res.is_err());
    assert_eq!(nested_res.canonical(), "//pkg:app[dir/a.txt]");
    assert_ne!(root_app.out_rel_dir(), pkg_root_app.out_rel_dir());
}

#[test]
fn resolve_bzl_load_relative_canonical_and_external_returns_repo_and_path() {
    // Arrange: relative, canonical, and cross-repo `.bzl` load specs.
    let current = RepoId::parse("app").unwrap();

    // Act: resolve all three load strings from package `pkg/sub`.
    let rel = resolve_bzl_load(":defs.bzl", &current, "pkg/sub").unwrap();
    let abs = resolve_bzl_load("//tools:macros.bzl", &current, "pkg/sub").unwrap();
    let ext = resolve_bzl_load("@rules//lang:rust.bzl", &current, "pkg/sub").unwrap();

    // Assert: each resolves to the expected `(repo, repo_relative_path)`.
    assert_eq!(rel, (current.clone(), "pkg/sub/defs.bzl".to_string()));
    assert_eq!(abs, (current, "tools/macros.bzl".to_string()));
    assert_eq!(
        ext,
        (RepoId::parse("rules").unwrap(), "lang/rust.bzl".to_string())
    );
}

#[test]
fn path_and_location_helpers_normalize_and_reject_traversal() {
    // Arrange: traversal path, relative join, and location/exe macros.
    let traversal = "pkg/../../secret";

    // Act: invoke helpers.
    let bad = normalize_rel_path(traversal);
    let joined = join_repo_rel("pkg", "./a/b.txt").unwrap();
    let loc = unwrap_location_ref("$(location //pkg:app[out.txt])");
    let exe = unwrap_location_ref("$(exe :tool)");
    let empty = unwrap_location_ref("$(location )");

    // Assert: escapes rejected and valid helpers produce normalized results.
    assert!(bad.is_err());
    assert_eq!(joined, "pkg/a/b.txt");
    assert_eq!(loc, Some("//pkg:app[out.txt]"));
    assert_eq!(exe, Some(":tool"));
    assert_eq!(empty, None);
}
