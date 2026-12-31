use std::fs;

use tempfile::tempdir;

use super::find_repo_root;
use super::parse_porcelain_z;

#[test]
fn findRepoRoot_nestedPackageWithRepoToml_selectsRepoRootNotPackage() {
    // Arrange: repo root has REPO.toml while nested package only has BUILD.
    let dir = tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(dir.path().join("REPO.toml"), "").unwrap();
    fs::write(pkg.join("BUILD"), "").unwrap();

    // Act: discover repo root from inside nested package.
    let found = find_repo_root(None, &pkg).unwrap();

    // Assert: root is chosen via REPO.toml rather than the package BUILD file.
    assert_eq!(found, dir.path().canonicalize().unwrap());
}

#[test]
fn parsePorcelainZ_modifiedRenameAndUntracked_capturesAllPaths() {
    // Arrange: NUL-separated porcelain v1 status with modified, renamed, and untracked entries.
    let raw = " M src/a.txt\0R  new.txt\0old.txt\0?? extra.txt\0";

    // Act: parse porcelain output.
    let (dirty, untracked) = parse_porcelain_z(raw).unwrap();

    // Assert: both rename endpoints are marked dirty and untracked is separated.
    assert!(dirty.contains("src/a.txt"));
    assert!(dirty.contains("new.txt"));
    assert!(dirty.contains("old.txt"));
    assert!(untracked.contains("extra.txt"));
}

#[test]
fn parsePorcelainZ_parentTraversalPath_returnsNone() {
    // Arrange: malformed status entry with escaping path.
    let raw = " M ../outside.txt\0";

    // Act: parse porcelain output.
    let parsed = parse_porcelain_z(raw);

    // Assert: unsupported paths fall back instead of being silently dropped.
    assert!(parsed.is_none());
}
