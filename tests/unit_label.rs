use super::LabelRef;
use super::TargetLabel;
use super::TargetPattern;
use super::normalize_rel_path;
use super::resolve_bzl_load;

#[test]
fn parse_shorthandPackageLabel_expandsDefaultTargetName() {
    // Arrange: a package path with no explicit target suffix.
    let raw = "//foo/bar";

    // Act: parse the shorthand label from root package.
    let label = TargetLabel::parse(raw, "").unwrap();

    // Assert: default name equals the final package segment.
    assert_eq!(label.package, "foo/bar");
    assert_eq!(label.name, "bar");
    assert_eq!(label.canonical(), "//foo/bar:bar");
}

#[test]
fn parse_relativeLabel_usesCurrentPackage() {
    // Arrange: a relative label evaluated inside a nested package.
    let raw = ":helper";

    // Act: parse against package `libs/math`.
    let label = TargetLabel::parse(raw, "libs/math").unwrap();

    // Assert: canonical label resolves into `libs/math`.
    assert_eq!(label.canonical(), "//libs/math:helper");
}

#[test]
fn parse_recursivePatterns_returnsSubtree() {
    // Arrange: root and package recursive patterns.
    let root_raw = "//...";
    let pkg_raw = "//pkg/sub/...";

    // Act: parse both patterns.
    let root = TargetPattern::parse(root_raw, "").unwrap();
    let pkg = TargetPattern::parse(pkg_raw, "").unwrap();

    // Assert: subtree prefixes match expected packages.
    assert_eq!(root, TargetPattern::Subtree(String::new()));
    assert_eq!(pkg, TargetPattern::Subtree("pkg/sub".to_string()));
}

#[test]
fn parse_subtargetRef_extractsSubtargetName() {
    // Arrange: label reference with bracketed subtarget.
    let raw = "//:app[manifest]";

    // Act: parse label reference.
    let parsed = LabelRef::parse(raw, "").unwrap();

    // Assert: label and subtarget are separated cleanly.
    assert_eq!(parsed.label.canonical(), "//:app");
    assert_eq!(parsed.subtarget.as_deref(), Some("manifest"));
}

#[test]
fn normalizeRelPath_parentTraversal_returnsError() {
    // Arrange: a path attempting to escape repository root.
    let raw = "pkg/../../secret";

    // Act: validate the relative path.
    let result = normalize_rel_path(raw);

    // Assert: traversal is rejected.
    assert!(result.is_err());
}

#[test]
fn resolveBzlLoad_relativeAndCanonical_returnsRepoRelativePath() {
    // Arrange: relative and canonical load specifications.
    let rel = ":defs.bzl";
    let abs = "//tools/build:macros.bzl";

    // Act: resolve both from package `pkg/app`.
    let rel_path = resolve_bzl_load(rel, "pkg/app").unwrap();
    let abs_path = resolve_bzl_load(abs, "pkg/app").unwrap();

    // Assert: repo-relative paths are normalized.
    assert_eq!(rel_path, "pkg/app/defs.bzl");
    assert_eq!(abs_path, "tools/build/macros.bzl");
}
