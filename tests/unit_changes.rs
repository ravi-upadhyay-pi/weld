#[cfg(unix)]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::Ordering;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::thread;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;

use tempfile::tempdir;
#[cfg(unix)]
use tempfile::tempdir_in;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::ChangeSource;
use super::DefaultChangeSource;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::WatchWaitStatus;
use super::discover_repo_packages;
use super::filter_git_ignored;
use super::git::decode_git_baseline;
use super::git::encode_git_baseline;
use super::observe_dir;
use super::observe_file;
use super::observe_host_file;
use super::parse_porcelain_z;
use super::reconcile_repo;
use super::record_ignored_inputs_delta;
use crate::cache::local::LocalCache;
use crate::model::Baseline;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::RepoId;
use crate::model::Stats;
use crate::model::Value;
use crate::repo::find_repo_root;
use crate::store::GraphSession;
use crate::store::GraphStore;

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

fn init_git_repo(repo: &Path) {
    run_git(repo, &["init", "-q", "-b", "main"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "Test"]);
}

fn commit_all(repo: &Path, message: &str) {
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", message]);
}

fn record_source_file(repo: &Path, store: &dyn GraphStore, rel: &str) -> Vec<u8> {
    let mut stats = Stats::default();
    let obs = observe_file(repo, rel, &mut stats).unwrap();
    let key = Key::SourceFile {
        repo: RepoId::root(),
        path: rel.to_string(),
    };
    store
        .update_observation_if_changed(&key, Value::SourceFile(obs))
        .unwrap();
    key.encode()
}

fn record_package_dir(repo: &Path, store: &dyn GraphStore, pkg: &str) -> Vec<u8> {
    let obs = observe_dir(repo, pkg).unwrap();
    let key = Key::PackageDir {
        repo: RepoId::root(),
        pkg: pkg.to_string(),
    };
    store
        .update_observation_if_changed(&key, Value::PackageDir(obs))
        .unwrap();
    key.encode()
}

fn record_repo_packages(repo: &Path, store: &dyn GraphStore) -> Vec<u8> {
    let packages = discover_repo_packages(repo).unwrap();
    let key = Key::RepoPackages {
        repo: RepoId::root(),
    };
    store
        .update_observation_if_changed(&key, Value::RepoPackages { packages })
        .unwrap();
    key.encode()
}

#[test]
fn find_repo_root_nested_package_with_repo_weld_selects_root() {
    // Arrange: create a root containing WELD and a nested package directory.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("WELD"), "repo(name = \"demo\")\n").unwrap();
    let nested = root.join("a/b/c");
    fs::create_dir_all(&nested).unwrap();

    // Act: discover repository root from the nested directory.
    let found = find_repo_root(None, &nested).unwrap();

    // Assert: discovery walks up to the WELD root.
    assert_eq!(found, root);
}

#[test]
fn parse_porcelain_z_modified_rename_and_untracked_captures_all_paths() {
    // Arrange: encode modified, renamed, and untracked entries in porcelain-z format.
    let raw = " M a.txt\0R  new.txt\0old.txt\0?? untracked.txt\0";

    // Act: parse the porcelain output at repository root.
    let (dirty, untracked) = parse_porcelain_z(raw, "").unwrap();

    // Assert: dirty includes modified and both rename endpoints; untracked captures new file.
    assert!(dirty.contains("a.txt"));
    assert!(dirty.contains("new.txt"));
    assert!(dirty.contains("old.txt"));
    assert!(untracked.contains("untracked.txt"));
}

#[test]
fn parse_porcelain_z_missing_separator_space_returns_none() {
    // Arrange: craft a malformed porcelain entry without space at byte offset 2.
    let raw = " M_a.txt\0";

    // Act: attempt to parse the malformed entry.
    let parsed = parse_porcelain_z(raw, "");

    // Assert: parser rejects entries missing the RFC-expected separator space.
    assert!(parsed.is_none());
}

#[test]
fn parse_porcelain_z_parent_traversal_path_returns_none() {
    // Arrange: craft a porcelain entry containing parent traversal.
    let raw = " M ../escape.txt\0";

    // Act: attempt to parse the unsafe path.
    let parsed = parse_porcelain_z(raw, "");

    // Assert: parser rejects traversal paths.
    assert!(parsed.is_none());
}

#[test]
fn parse_porcelain_z_subdir_prefix_strips_prefix_and_maps_ancestor_gitignore() {
    // Arrange: craft porcelain entries for a repo rooted under `sub/proj/`.
    let raw = " M sub/proj/src/lib.rs\0 M sub/.gitignore\0 M other/file.rs\0";

    // Act: parse with subdir prefix `sub/proj/`.
    let (dirty, _) = parse_porcelain_z(raw, "sub/proj/").unwrap();

    // Assert: inner file is stripped, ancestor gitignore maps to `.gitignore`, outside file ignored.
    assert!(dirty.contains("src/lib.rs"));
    assert!(dirty.contains(".gitignore"));
    assert_eq!(dirty.len(), 2);
}

#[test]
#[cfg(unix)]
fn observe_file_leaf_and_intermediate_symlinks_return_symlink_observation() {
    // Arrange: create a regular file, a leaf symlink, and a directory symlink.
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("real.txt"), "ok").unwrap();
    fs::create_dir(root.join("real_dir")).unwrap();
    symlink(root.join("real.txt"), root.join("leaf_link")).unwrap();
    symlink(root.join("real_dir"), root.join("dir_link")).unwrap();
    let mut stats = Stats::default();

    // Act: observe both symlink paths.
    let leaf = observe_file(root, "leaf_link", &mut stats).unwrap();
    let intermediate = observe_file(root, "dir_link/child.txt", &mut stats).unwrap();

    // Assert: both observations report Symlink rather than following outside files.
    assert!(matches!(leaf, FileObservation::Symlink { .. }));
    assert!(matches!(intermediate, FileObservation::Symlink { .. }));
}

#[test]
#[cfg(unix)]
fn observe_file_fifo_returns_missing_without_blocking() {
    // Arrange: create a POSIX FIFO inside the temporary repo root.
    let dir = tempdir().unwrap();
    let fifo_path = dir.path().join("pipe");
    let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path buffer inside our tempdir.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
    let mut stats = Stats::default();

    // Act: observe the FIFO path.
    let obs = observe_file(dir.path(), "./pipe", &mut stats).unwrap();

    // Assert: special file returns Missing cleanly without attempting to open/hash it.
    assert!(matches!(obs, FileObservation::Missing));
    assert_eq!(stats.files_hashed, 0);
}

#[test]
fn reconcile_repo_subdir_repo_weld_detects_dirty_and_committed_edits() {
    // Arrange: Git repo with a Weld root in subdirectory `proj/` and diff.relative=true.
    let dir = tempdir().unwrap();
    let git_root = dir.path().canonicalize().unwrap();
    init_git_repo(&git_root);
    run_git(&git_root, &["config", "diff.relative", "true"]);
    let proj = git_root.join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("WELD"), "repo(name = \"proj\")\n").unwrap();
    fs::write(proj.join("a.txt"), "v1").unwrap();
    commit_all(&git_root, "init");
    let db_path = proj.join("weld-out/state/graph.db");
    let proj_str = proj.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &proj_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &proj, None, &store, &mut stats).unwrap();
        let k = record_source_file(&proj, &store, "a.txt");
        store.commit().unwrap();
        k
    };

    // Act: dirty a.txt, reconcile, then commit a.txt and reconcile again.
    fs::write(proj.join("a.txt"), "v2").unwrap();
    let dirty_out = {
        let store = GraphSession::open(&db_path, &proj_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &proj, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };
    fs::write(proj.join("a.txt"), "v3").unwrap();
    commit_all(&git_root, "v3");
    let commit_out = {
        let store = GraphSession::open(&db_path, &proj_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &proj, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: both dirty and committed subdir edits are caught via git_delta.
    assert_eq!(dirty_out.mode, "git_delta");
    assert_eq!(dirty_out.changed_keys, vec![key.clone()]);
    assert_eq!(commit_out.mode, "git_delta");
    assert_eq!(commit_out.changed_keys, vec![key]);
}

#[test]
#[cfg(unix)]
fn reconcile_repo_core_filemode_false_detects_executable_bit_change() {
    // Arrange: Git repo with core.fileMode=false and persisted tool.sh.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    run_git(&repo, &["config", "core.fileMode", "false"]);
    let tool = repo.join("tool.sh");
    fs::write(&tool, "echo hi\n").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "tool.sh");
        store.commit().unwrap();
        k
    };

    // Act: flip executable permission bit and reconcile.
    fs::set_permissions(&tool, Permissions::from_mode(0o755)).unwrap();
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: core.fileMode=true override detects the mode change via git_delta.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_already_gitignored_input_detects_later_edit() {
    // Arrange: gitignored file observed on the initial run and refreshed before commit.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "local.cfg\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("local.cfg"), "v1").unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "local.cfg");
        record_ignored_inputs_delta(&RepoId::root(), &repo, &["local.cfg".to_string()], &store);
        store.commit().unwrap();
        k
    };

    // Act: edit the already-gitignored file and reconcile.
    fs::write(repo.join("local.cfg"), "v2").unwrap();
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: already-gitignored input was tracked in baseline and edit invalidates it.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_missing_to_gitignored_file_under_git_delta_detects_transition() {
    // Arrange: a SourceFile initially missing that matches `.gitignore` rules.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "ignored.gen\n").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "ignored.gen");
        record_ignored_inputs_delta(&RepoId::root(), &repo, &["ignored.gen".to_string()], &store);
        store.commit().unwrap();
        k
    };

    // Act: create the ignored file on disk without editing .gitignore, then reconcile.
    fs::write(repo.join("ignored.gen"), "generated").unwrap();
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: git_delta still tracks ignored Missing->File transitions and reports the changed key.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_newly_gitignored_input_detects_later_edit() {
    // Arrange: tracked input that later becomes gitignored while retaining its bytes.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("secret.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "secret.txt");
        store.commit().unwrap();
        k
    };
    fs::write(repo.join(".gitignore"), "secret.txt\n").unwrap();
    run_git(&repo, &["rm", "--cached", "-q", "secret.txt"]);
    commit_all(&repo, "ignore secret");
    {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
    }

    // Act: edit the now-gitignored file and reconcile.
    fs::write(repo.join("secret.txt"), "v2").unwrap();
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: gitignored input stayed tracked in baseline and edit invalidates it.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_git_info_exclude_edit_invalidates_package_dir_and_repo_packages() {
    // Arrange: untracked file and subpackage recorded before `.git/info/exclude` changes.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("BUILD"), "").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("local.gen"), "g").unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/BUILD"), "").unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let (dir_key, pkg_key) = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let dk = record_package_dir(&repo, &store, "");
        let pk = record_repo_packages(&repo, &store);
        store.commit().unwrap();
        (dk, pk)
    };

    // Act: update `.git/info/exclude` and reconcile.
    fs::write(repo.join(".git/info/exclude"), "*.gen\nsub/\n").unwrap();
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: exclude digest mismatch forces rehash_fallback and updates both nodes.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert!(outcome.changed_keys.contains(&dir_key));
    assert!(outcome.changed_keys.contains(&pkg_key));
    assert_eq!(discover_repo_packages(&repo).unwrap(), vec!["".to_string()]);
}

#[test]
fn reconcile_repo_force_tracked_file_in_ignored_dir_stays_excluded_from_package_dir() {
    // Arrange: force-tracked file inside a `.gitignore`-matched directory with recorded PackageDir.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "gen/\n").unwrap();
    fs::create_dir_all(repo.join("gen")).unwrap();
    fs::write(repo.join("gen/forced.txt"), "same-bytes").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["add", "-f", "gen/forced.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let (dir_key, initial_has_gen) = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        record_source_file(&repo, &store, "gen/forced.txt");
        let dk = record_package_dir(&repo, &store, "");
        let has_gen = observe_dir(&repo, "")
            .unwrap()
            .entries
            .iter()
            .any(|e| e.name == "gen");
        store.commit().unwrap();
        (dk, has_gen)
    };

    // Act: untrack `gen/forced.txt` keeping identical bytes, commit, and reconcile.
    run_git(&repo, &["rm", "--cached", "-q", "gen/forced.txt"]);
    commit_all(&repo, "untrack forced");
    let outcome = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: `--no-index` rule matching excludes `gen` both before and after untracking, leaving PackageDir unchanged.
    assert!(!initial_has_gen);
    assert_eq!(outcome.mode, "git_delta");
    assert!(!outcome.changed_keys.contains(&dir_key));
    assert!(
        !observe_dir(&repo, "")
            .unwrap()
            .entries
            .iter()
            .any(|e| e.name == "gen")
    );
}

#[test]
fn reconcile_repo_dirty_and_deleted_ignored_submodule_falls_back_to_rehash() {
    // Arrange: tracked gitlink `vendor/` with `ignore=all` and persisted `vendor/data.txt`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    let vendor = repo.join("vendor");
    fs::create_dir_all(&vendor).unwrap();
    init_git_repo(&vendor);
    fs::write(vendor.join("data.txt"), "v1").unwrap();
    commit_all(&vendor, "vendor init");
    run_git(
        &repo,
        &["-c", "advice.addEmbeddedRepo=false", "add", "vendor"],
    );
    run_git(&repo, &["commit", "-q", "-m", "add gitlink"]);
    run_git(&repo, &["config", "diff.ignoreSubmodules", "all"]);
    run_git(&repo, &["config", "submodule.vendor.ignore", "all"]);
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "vendor/data.txt");
        store.commit().unwrap();
        k
    };

    // Act: dirty `vendor/data.txt`, revert it, then delete `vendor/`.
    fs::write(vendor.join("data.txt"), "v2").unwrap();
    let dirty_out = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };
    fs::write(vendor.join("data.txt"), "v1").unwrap();
    let revert_out = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };
    fs::remove_dir_all(&vendor).unwrap();
    let deleted_out = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        store.commit().unwrap();
        out
    };

    // Assert: every transition falls back conservatively and invalidates `vendor/data.txt`.
    assert_eq!(dirty_out.mode, "rehash_fallback");
    assert_eq!(dirty_out.changed_keys, vec![key.clone()]);
    assert_eq!(revert_out.mode, "rehash_fallback");
    assert_eq!(revert_out.changed_keys, vec![key.clone()]);
    assert_eq!(deleted_out.mode, "rehash_fallback");
    assert_eq!(deleted_out.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_relocated_checkout_uses_git_delta_with_logical_ignore_slots() {
    // Arrange: build repo and commit graph baseline in dir_a, then move checkout to dir_b.
    let dir = tempdir().unwrap();
    let dir_a = dir.path().join("checkout-a");
    let dir_b = dir.path().join("checkout-b");
    fs::create_dir_all(&dir_a).unwrap();
    init_git_repo(&dir_a);
    fs::write(dir_a.join("a.txt"), "v1").unwrap();
    commit_all(&dir_a, "c1");
    let key = {
        let db_a = dir_a.join("weld-out/state/graph.db");
        let store = GraphSession::open(&db_a, &dir_a.to_string_lossy()).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &dir_a, None, &store, &mut stats).unwrap();
        let k = record_source_file(&dir_a, &store, "a.txt");
        store.commit().unwrap();
        k
    };
    fs::rename(&dir_a, &dir_b).unwrap();
    fs::write(dir_b.join("a.txt"), "v2").unwrap();
    commit_all(&dir_b, "c2");

    // Act: reconcile the moved checkout at dir_b without rewriting baseline fields.
    let db_b = dir_b.join("weld-out/state/graph.db");
    let store = GraphSession::open(&db_b, &dir_b.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &dir_b, None, &store, &mut stats).unwrap();

    // Assert: ignore rules digest matches across relocation so Git delta runs directly.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_unreachable_saved_head_falls_back_to_rehash() {
    // Arrange: persist a baseline pointing at a nonexistent commit hash.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("a.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let k = record_source_file(&repo, &store, "a.txt");
        let baseline = store.get_baseline(&RepoId::root()).unwrap();
        let mut git_state = decode_git_baseline(&baseline).unwrap();
        git_state.git_head = Some("0".repeat(40));
        store.set_baseline(
            RepoId::root(),
            encode_git_baseline(
                &baseline.repo_root,
                baseline.checkout_rev.as_deref(),
                &git_state,
            ),
        );
        store.commit().unwrap();
        k
    };
    fs::write(repo.join("a.txt"), "v2").unwrap();

    // Act: reconcile when saved_head is missing from Git object storage.
    let store = GraphSession::open(&db_path, &repo_str).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: missing commit triggers rehash_fallback and detects edited file.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn discover_repo_packages_skips_nested_repo_weld_boundary() {
    // Arrange: root repo with a regular package and a nested fixture repo declaring WELD.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::write(repo.join("WELD"), "repo(name = \"root\")\n").unwrap();
    fs::create_dir_all(repo.join("pkg")).unwrap();
    fs::write(repo.join("pkg/BUILD"), "").unwrap();
    fs::create_dir_all(repo.join("fixtures/subrepo/inner")).unwrap();
    fs::write(repo.join("fixtures/subrepo/WELD"), "repo(name = \"sub\")\n").unwrap();
    fs::write(repo.join("fixtures/subrepo/BUILD"), "").unwrap();
    fs::write(repo.join("fixtures/subrepo/inner/BUILD"), "").unwrap();

    // Act: discover packages inside the root repository.
    let packages = discover_repo_packages(&repo).unwrap();

    // Assert: root package is discovered while nested WELD subtree is skipped entirely.
    assert_eq!(packages, vec!["pkg"]);
}

#[test]
fn reconcile_repo_nested_repo_weld_added_invalidates_repo_packages() {
    // Arrange: git repo with `pkg/BUILD`, recorded RepoPackages baseline, then a new `pkg/WELD`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("WELD"), "repo(name = \"root\")\n").unwrap();
    fs::create_dir_all(repo.join("pkg")).unwrap();
    fs::write(repo.join("pkg/BUILD"), "").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let pkg_key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let key = record_repo_packages(&repo, &store);
        store.commit().unwrap();
        key
    };
    fs::write(repo.join("pkg/WELD"), "repo(name = \"nested\")\n").unwrap();

    // Act: reconcile after adding the nested WELD marker.
    let store = GraphSession::open(&db_path, &repo_str).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: RepoPackages is invalidated and drops `pkg`.
    assert!(outcome.changed_keys.contains(&pkg_key));
    let node = store.get_node(&pkg_key).unwrap().unwrap();
    assert_eq!(
        node.value.as_deref(),
        Some(&Value::RepoPackages {
            packages: Vec::new(),
        })
    );
}

#[test]
#[cfg(unix)]
fn observe_host_file_follows_symlink_to_target_bytes() {
    // Arrange: create a real file and a symlink pointing to it.
    let dir = tempdir().unwrap();
    let target = dir.path().join("real_tool");
    let link = dir.path().join("link_tool");
    fs::write(&target, b"binary-v1").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut stats = Stats::default();

    // Act: observe the symlink as a host file.
    let obs = observe_host_file(link.to_str().unwrap(), &mut stats).unwrap();

    // Assert: observation follows the symlink and hashes the underlying file.
    assert!(matches!(obs, FileObservation::File { .. }));
    assert_eq!(stats.files_hashed, 1);
}

#[test]
fn reconcile_repo_immutable_checkout_rev_skips_hashing_and_invalidates_on_rev_change() {
    // Arrange: non-git external checkout pinned at rev1 with a recorded source file.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let ext_id = RepoId("ext_lib".to_string());
    let key = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&ext_id, &repo, Some("rev1"), &store, &mut stats).unwrap();
        let obs = observe_file(&repo, "lib.rs", &mut stats).unwrap();
        let key = Key::SourceFile {
            repo: ext_id.clone(),
            path: "lib.rs".to_string(),
        };
        store
            .update_observation_if_changed(&key, Value::SourceFile(obs))
            .unwrap();
        store.commit().unwrap();
        key.encode()
    };

    // Act: reconcile with the same rev, then edit the file and reconcile with a new rev.
    let (same_out, same_stats) = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&ext_id, &repo, Some("rev1"), &store, &mut stats).unwrap();
        store.commit().unwrap();
        (out, stats)
    };
    fs::write(repo.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    let (bumped_out, bumped_stats) = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&ext_id, &repo, Some("rev2"), &store, &mut stats).unwrap();
        store.commit().unwrap();
        (out, stats)
    };

    // Assert: matching rev short-circuits with zero hashing; rev change invalidates the edited file.
    assert_eq!(same_out.mode, "immutable_rev");
    assert!(same_out.changed_keys.is_empty());
    assert_eq!(same_stats.files_hashed, 0);
    assert_eq!(bumped_out.mode, "rehash_fallback");
    assert_eq!(bumped_out.changed_keys, vec![key]);
    assert_eq!(bumped_stats.files_hashed, 1);
}

#[test]
fn is_ignored_repo_path_matches_builtin_dirs_only() {
    // Arrange: representative built-in and regular paths.
    let paths = [".git/config", "weld-out", "buck-out/gen", "src/main.rs"];

    // Act: classify each path.
    let results: Vec<bool> = paths
        .iter()
        .map(|p| super::is_ignored_repo_path(p))
        .collect();

    // Assert: .git, weld-out, and buck-out are ignored; normal source files are kept.
    assert_eq!(results, vec![true, true, true, false]);
}

#[test]
fn find_repo_root_skips_enclosing_workspace_only_weld_manifest() {
    // Arrange: isolated workspace dir outside any enclosing WELD repo root.
    #[cfg(unix)]
    let dir = tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let dir = tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let app = ws.join("app");
    let nested = app.join("sub/pkg");
    fs::create_dir_all(&nested).unwrap();
    fs::write(ws.join("WELD"), "workspace(members = [\"app\"])\n").unwrap();
    fs::write(app.join("WELD"), "repo(name = \"app\")\n").unwrap();

    // Act: locate repo root from nested directory and from inside workspace dir itself.
    let from_nested = find_repo_root(None, &nested).unwrap();
    let from_ws = find_repo_root(None, &ws);

    // Assert: nested resolves to app/; workspace-only WELD is not treated as a repo root.
    assert_eq!(from_nested, app);
    assert!(from_ws.is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_reports_clean_delta_and_new_subdir_file() {
    // Arrange: git repo tracked by WatchChangeSource with one observed source file.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("a.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let first = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let a_key = record_source_file(&repo, &store, "a.txt");
    let root_dir_key = record_package_dir(&repo, &store, "");
    store.commit().unwrap();

    // Act: reconcile clean, edit a.txt, create sub/b.txt, then reconcile each.
    let clean = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    fs::write(repo.join("a.txt"), "v2").unwrap();
    let edited = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/b.txt"), "new").unwrap();
    let created = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let sub_b_key = record_source_file(&repo, &store, "sub/b.txt");
    fs::write(repo.join("sub/b.txt"), "new-v2").unwrap();
    let edited_sub = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();

    // Assert: clean reports watcher_clean, edits and new subdir files report watcher_delta.
    assert_eq!(first.mode, "cold");
    assert_eq!(clean.mode, "watcher_clean");
    assert!(clean.changed_keys.is_empty());
    assert_eq!(edited.mode, "watcher_delta");
    assert!(edited.changed_keys.contains(&a_key));
    assert_eq!(created.mode, "watcher_delta");
    assert!(created.changed_keys.contains(&root_dir_key));
    assert_eq!(edited_sub.mode, "watcher_delta");
    assert!(edited_sub.changed_keys.contains(&sub_b_key));
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_handles_dir_rename_delete_and_recreate() {
    // Arrange: git repo with sub/item.txt observed by WatchChangeSource.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/item.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let item_key = record_source_file(&repo, &store, "sub/item.txt");
    store.commit().unwrap();

    // Act: rename dir -> dir2, delete dir2, recreate dir/item.txt, and edit it.
    fs::rename(repo.join("sub"), repo.join("sub2")).unwrap();
    let after_rename = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let moved_key = record_source_file(&repo, &store, "sub2/item.txt");
    store.commit().unwrap();
    fs::remove_dir_all(repo.join("sub2")).unwrap();
    let after_delete = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    store.commit().unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/item.txt"), "v2").unwrap();
    let after_recreate = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let _ = record_source_file(&repo, &store, "sub/item.txt");
    store.commit().unwrap();
    fs::write(repo.join("sub/item.txt"), "v3").unwrap();
    let after_edit = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();

    // Assert: rename, delete, recreate, and subsequent edit all invalidate cleanly.
    assert!(after_rename.changed_keys.contains(&item_key));
    assert!(after_delete.changed_keys.contains(&moved_key));
    assert!(after_recreate.changed_keys.contains(&item_key));
    assert!(after_edit.changed_keys.contains(&item_key));
}

#[test]
fn reconcile_repo_git_prefix_change_falls_back_to_rehash() {
    // Arrange: one git repo with two subdirs at the same HEAD whose baseline was recorded for sub_a.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    init_git_repo(&root);
    let sub_a = root.join("sub_a");
    let sub_b = root.join("sub_b");
    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();
    fs::write(sub_a.join("file.txt"), "alpha").unwrap();
    fs::write(sub_b.join("file.txt"), "beta").unwrap();
    commit_all(&root, "init");
    let db_path = root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &sub_a.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let _ = reconcile_repo(&RepoId::root(), &sub_a, None, &store, &mut stats).unwrap();
    let file_key = record_source_file(&sub_a, &store, "file.txt");
    store.commit().unwrap();

    // Act: reconcile sub_b under the same RepoId (simulating repointing a same-repo local_dep subdir).
    let outcome = reconcile_repo(&RepoId::root(), &sub_b, None, &store, &mut stats).unwrap();

    // Assert: git_prefix mismatch triggers rehash_fallback and detects file.txt content change.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert!(outcome.changed_keys.contains(&file_key));
}

#[test]
fn reconcile_repo_corrupt_vcs_state_falls_back_to_rehash_and_detects_edit() {
    // Arrange: git repo with a cached source file and an unparseable saved Baseline vcs_state.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    init_git_repo(&root);
    fs::write(root.join("a.txt"), "v1").unwrap();
    commit_all(&root, "init");
    let db_path = root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let file_key = record_source_file(&root, &store, "a.txt");
    store.set_baseline(
        RepoId::root(),
        Baseline {
            repo_root: root.clone(),
            checkout_rev: None,
            vcs_kind: "git".to_string(),
            vcs_state: vec![0xff, 0x00, 0xde, 0xad],
        },
    );
    store.commit().unwrap();
    fs::write(root.join("a.txt"), "v2").unwrap();
    let mut stats = Stats::default();

    // Act: reconcile with the corrupt persisted vcs_state.
    let outcome = reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats).unwrap();

    // Assert: falls back to rehash instead of cold no-op and flags the edited file.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert!(outcome.changed_keys.contains(&file_key));
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_repo_with_existing_gitignore_uses_watcher_clean() {
    // Arrange: git repo containing a pre-existing .gitignore file.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    init_git_repo(&root);
    fs::write(root.join(".gitignore"), "ignored.log\n").unwrap();
    fs::write(root.join("a.txt"), "v1").unwrap();
    commit_all(&root, "init");
    let db_path = root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    let _ = record_source_file(&root, &store, "a.txt");
    store.commit().unwrap();

    // Act: reconcile a second time without any file edits.
    let second = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();

    // Assert: pre-existing .gitignore does not overflow initial watch registration.
    assert_eq!(second.mode, "watcher_clean");
    assert!(second.changed_keys.is_empty());
}

#[test]
fn reconcile_non_git_repo_unchanged_files_skips_rehash_via_stat_stamp() {
    // Arrange: non-git local repo with one observed file and persisted stat stamp cache.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("WELD"), r#"repo(name = "nongit")"#).unwrap();
    fs::write(root.join("data.txt"), "hello world").unwrap();
    let out_dir = root.join("weld-out");
    let db_path = out_dir.join("graph.db");
    let store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let cache = Arc::new(LocalCache::open(&out_dir).unwrap());
    let change_source = DefaultChangeSource::with_stamp_cache(Arc::clone(&cache));
    let _ = record_source_file(&root, &store, "data.txt");
    let mut cold_stats = Stats::default();
    let _ = super::ChangeSource::reconcile_repo(
        &change_source,
        &RepoId::root(),
        &root,
        None,
        &store,
        &mut cold_stats,
    )
    .unwrap();
    let mut warm_init_stats = Stats::default();
    let _ = super::ChangeSource::reconcile_repo(
        &change_source,
        &RepoId::root(),
        &root,
        None,
        &store,
        &mut warm_init_stats,
    )
    .unwrap();
    store.commit().unwrap();
    cache.flush_stamps().unwrap();

    // Act: reopen store and cache in a fresh process view and reconcile unchanged non-git repo.
    let reopened_store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let reopened_cache = Arc::new(LocalCache::open(&out_dir).unwrap());
    let reopened_source = DefaultChangeSource::with_stamp_cache(reopened_cache);
    let mut second_stats = Stats::default();
    let outcome = super::ChangeSource::reconcile_repo(
        &reopened_source,
        &RepoId::root(),
        &root,
        None,
        &reopened_store,
        &mut second_stats,
    )
    .unwrap();

    // Assert: first reconcile populates stat stamp and subsequent reconciles skip re-hashing.
    assert_eq!(cold_stats.files_hashed, 1);
    assert_eq!(warm_init_stats.files_hashed, 0);
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(second_stats.files_hashed, 0);
    assert!(outcome.changed_keys.is_empty());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn watch_change_source_notifies_on_file_edit_and_overflow_with_debounce() {
    // Arrange: git repo watched cleanly by WatchChangeSource.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    init_git_repo(&root);
    fs::write(root.join("a.txt"), "v1").unwrap();
    commit_all(&root, "init");
    let db_path = root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let watcher = Arc::new(super::WatchChangeSource::new());
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    let a_key = record_source_file(&root, &store, "a.txt");
    store.commit().unwrap();
    let clean = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    assert_eq!(clean.mode, "watcher_clean");
    let cancel = AtomicBool::new(false);

    // Act: verify timeout, cancel, debounced file edits, and overflow notification.
    let timed_out = watcher.wait_for_changes(
        Duration::from_millis(40),
        Duration::from_millis(80),
        &cancel,
    );
    cancel.store(true, Ordering::Release);
    let cancelled =
        watcher.wait_for_changes(Duration::from_millis(40), Duration::from_secs(2), &cancel);
    cancel.store(false, Ordering::Release);
    let edit_root = root.clone();
    let edit_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(edit_root.join("a.txt"), "v2").unwrap();
        thread::sleep(Duration::from_millis(20));
        fs::write(edit_root.join("a.txt"), "v3").unwrap();
    });
    let edit_started = Instant::now();
    let edit_status =
        watcher.wait_for_changes(Duration::from_millis(60), Duration::from_secs(5), &cancel);
    let edit_elapsed = edit_started.elapsed();
    edit_thread.join().unwrap();
    let edited = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    let overflow_watcher = Arc::clone(&watcher);
    let overflow_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        overflow_watcher.invalidate_watch_state();
    });
    let overflow_status =
        watcher.wait_for_changes(Duration::from_millis(30), Duration::from_secs(5), &cancel);
    overflow_thread.join().unwrap();

    // Assert: timeout, cancel, debounced file edit, and overflow wake wait_for_changes accurately.
    assert!(watcher.supports_watch_wait());
    assert_eq!(timed_out, WatchWaitStatus::Timeout);
    assert_eq!(cancelled, WatchWaitStatus::Cancelled);
    assert_eq!(edit_status, WatchWaitStatus::Changed);
    assert!(edit_elapsed >= Duration::from_millis(100));
    assert_eq!(edited.mode, "watcher_delta");
    assert!(edited.changed_keys.contains(&a_key));
    assert_eq!(overflow_status, WatchWaitStatus::Changed);
}

#[test]
fn observe_dir_unnormalized_package_filters_gitignored_and_supports_dot() {
    // Arrange: git repo with ignored file inside `pkg/` and a root `BUILD` file.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("BUILD"), "").unwrap();
    fs::write(repo.join(".gitignore"), "pkg/ignored.log\n").unwrap();
    fs::create_dir_all(repo.join("pkg")).unwrap();
    fs::write(repo.join("pkg/keep.txt"), "ok").unwrap();
    fs::write(repo.join("pkg/ignored.log"), "skip").unwrap();
    commit_all(&repo, "init");

    // Act: observe using unnormalized `"pkg/"`, `"./pkg"`, and `"."` package strings.
    let trailing = observe_dir(&repo, "pkg/").unwrap();
    let dotted = observe_dir(&repo, "./pkg").unwrap();
    let root = observe_dir(&repo, ".").unwrap();

    // Assert: gitignore filtering still excludes `ignored.log` and `"."` observes repo root.
    assert_eq!(
        trailing
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        vec!["keep.txt"]
    );
    assert_eq!(dotted, trailing);
    assert!(root.exists);
    assert!(root.has_build_file);
}

#[test]
fn observe_dir_traversal_package_returns_error() {
    // Arrange: an empty temporary repository root.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();

    // Act: observe escaping and absolute package paths.
    let traversal = observe_dir(&repo, "../escape");
    let absolute = observe_dir(&repo, "/abs");

    // Assert: invalid package paths fail explicitly instead of reporting a missing directory.
    assert!(traversal.is_err());
    assert!(absolute.is_err());
}

#[test]
fn observe_file_with_cache_missing_intermediate_removes_leaf_stamp() {
    // Arrange: repo with `sub/leaf.txt` cached in `LocalCache::source_stamps`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let sub = repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let leaf = sub.join("leaf.txt");
    fs::write(&leaf, "v1").unwrap();
    let cache = LocalCache::open(&repo.join("weld-out")).unwrap();
    let mut stats = Stats::default();
    let _ =
        super::observe::observe_file_with_cache(&repo, "sub/leaf.txt", Some(&cache), &mut stats)
            .unwrap();
    let saved_meta = fs::metadata(&leaf).unwrap();
    assert!(cache.lookup_source_stamp(&leaf, &saved_meta).is_some());

    // Act: remove intermediate directory `sub/` and re-observe `sub/leaf.txt`.
    fs::remove_dir_all(&sub).unwrap();
    let missing =
        super::observe::observe_file_with_cache(&repo, "sub/leaf.txt", Some(&cache), &mut stats)
            .unwrap();

    // Assert: observation is Missing and the stale leaf source stamp was evicted.
    assert!(matches!(missing, FileObservation::Missing));
    assert!(cache.lookup_source_stamp(&leaf, &saved_meta).is_none());
}

#[test]
fn reconcile_git_delta_reuses_stamp_cache_for_unchanged_dirty_file() {
    // Arrange: git repo with one dirty tracked file and a warm stat stamp cache.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("a.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let out_dir = repo.join("weld-out");
    let db_path = out_dir.join("graph.db");
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let cache = Arc::new(LocalCache::open(&out_dir).unwrap());
    let source = DefaultChangeSource::with_stamp_cache(cache);
    let mut init_stats = Stats::default();
    let _ = super::ChangeSource::reconcile_repo(
        &source,
        &RepoId::root(),
        &repo,
        None,
        &store,
        &mut init_stats,
    )
    .unwrap();
    let obs = source
        .observe_file(&repo, "a.txt", &mut init_stats)
        .unwrap();
    let key = Key::SourceFile {
        repo: RepoId::root(),
        path: "a.txt".to_string(),
    };
    store
        .update_observation_if_changed(&key, Value::SourceFile(obs))
        .unwrap();
    fs::write(repo.join("a.txt"), "v2").unwrap();
    let mut first_dirty_stats = Stats::default();
    let first = super::ChangeSource::reconcile_repo(
        &source,
        &RepoId::root(),
        &repo,
        None,
        &store,
        &mut first_dirty_stats,
    )
    .unwrap();

    // Act: reconcile again while `a.txt` remains dirty with identical contents.
    let mut second_dirty_stats = Stats::default();
    let second = super::ChangeSource::reconcile_repo(
        &source,
        &RepoId::root(),
        &repo,
        None,
        &store,
        &mut second_dirty_stats,
    )
    .unwrap();

    // Assert: first dirty reconcile hashes once; second git_delta reuses the cached stamp.
    assert_eq!(first.mode, "git_delta");
    assert_eq!(first_dirty_stats.files_hashed, 1);
    assert_eq!(second.mode, "git_delta");
    assert_eq!(second_dirty_stats.files_hashed, 0);
    assert!(second.changed_keys.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_non_git_overflow_does_not_leave_pending_dirty() {
    // Arrange: non-git repo watched by WatchChangeSource.
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db_path = root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &root.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    let _ = record_source_file(&root, &store, "missing.txt");

    // Act: write more than 512 files so delta tracking exceeds MAX_TRACKED_DIRTY_PATHS if tracked.
    for idx in 0..520 {
        fs::write(root.join(format!("f_{idx}.txt")), "x").unwrap();
    }
    let delta = watcher
        .reconcile_repo(&RepoId::root(), &root, None, &store, &mut stats)
        .unwrap();
    let baseline = store.get_baseline(&RepoId::root()).unwrap();
    let git_state = decode_git_baseline(&baseline).unwrap();
    let wait_status = watcher.wait_for_changes(
        Duration::from_millis(10),
        Duration::from_millis(60),
        &AtomicBool::new(false),
    );

    // Assert: non-git dirty_paths stays empty and wait_for_changes does not spuriously wake.
    assert!(matches!(delta.mode, "watcher_delta" | "rehash_fallback"));
    assert!(git_state.dirty_paths.is_empty());
    assert_eq!(wait_status, WatchWaitStatus::Timeout);
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_unwatched_repo_does_not_spin_active_watcher() {
    // Arrange: one valid watched repo and one repo whose watcher startup fails (missing directory).
    let dir = tempdir().unwrap();
    let good_root = dir.path().join("good");
    fs::create_dir_all(&good_root).unwrap();
    let good_root = good_root.canonicalize().unwrap();
    let missing_root = dir.path().join("does-not-exist");
    let db_path = good_root.join("weld-out/graph.db");
    let store = GraphSession::open(&db_path, &good_root.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &good_root, None, &store, &mut stats)
        .unwrap();
    let _ = watcher
        .reconcile_repo(
            &RepoId("broken".to_string()),
            &missing_root,
            None,
            &store,
            &mut stats,
        )
        .unwrap();

    // Act: wait for changes with no edits in the healthy watched repo.
    let status = watcher.wait_for_changes(
        Duration::from_millis(10),
        Duration::from_millis(60),
        &AtomicBool::new(false),
    );

    // Assert: overflow flag on the unwatched repo does not spin wait_for_changes.
    assert_eq!(status, WatchWaitStatus::Timeout);
}

#[cfg(unix)]
#[test]
fn filter_git_ignored_with_symlink_ancestor_preserves_other_ignored_paths() {
    // Arrange: git repo ignoring `ignored.txt` with a symlinked directory alongside it.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
    fs::create_dir_all(repo.join("real")).unwrap();
    fs::write(repo.join("real/file.txt"), "data").unwrap();
    fs::write(repo.join("ignored.txt"), "secret").unwrap();
    symlink(repo.join("real"), repo.join("link")).unwrap();
    commit_all(&repo, "init");

    // Act: query both a path traversing the symlink and the gitignored file in one batch.
    let ignored = filter_git_ignored(
        &repo,
        &["link/file.txt".to_string(), "ignored.txt".to_string()],
    );

    // Assert: the symlink pathspec error does not drop `ignored.txt` from ignore tracking.
    assert!(ignored.contains("ignored.txt"));
}

#[test]
fn reconcile_git_delta_pruned_ignored_input_returns_noop_clean() {
    // Arrange: git repo with a gitignored file whose SourceFile node is no longer in the graph.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "local.cfg\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("local.cfg"), "v1").unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let baseline = store.get_baseline(&RepoId::root()).unwrap();
        let mut git_state = decode_git_baseline(&baseline).unwrap();
        git_state.ignored_inputs.insert("local.cfg".to_string());
        store.set_baseline(
            RepoId::root(),
            encode_git_baseline(
                &baseline.repo_root,
                baseline.checkout_rev.as_deref(),
                &git_state,
            ),
        );
        store.commit().unwrap();
    }

    // Act: reconcile after the ignored input node is absent (post-prune).
    let (outcome, persisted_ignored) = {
        let store = GraphSession::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();
        let baseline = store.get_baseline(&RepoId::root()).unwrap();
        let ignored = decode_git_baseline(&baseline).unwrap().ignored_inputs;
        store.commit().unwrap();
        (out, ignored)
    };

    // Assert: stale ignored entry is evicted so reconcile takes the `noop_clean` fast path.
    assert_eq!(outcome.mode, "noop_clean");
    assert!(persisted_ignored.is_empty());
}

#[cfg(unix)]
#[test]
fn discover_repo_packages_symlink_named_weld_does_not_prune_subtree() {
    // Arrange: directory with a symlink named `WELD` and a nested package under `child/BUILD`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::create_dir_all(repo.join("sub/child")).unwrap();
    fs::write(repo.join("target.weld"), "").unwrap();
    symlink(repo.join("target.weld"), repo.join("sub/WELD")).unwrap();
    fs::write(repo.join("sub/child/BUILD"), "").unwrap();

    // Act: discover packages inside the repository root.
    let packages = discover_repo_packages(&repo).unwrap();

    // Assert: symlinked `WELD` is not treated as a nested repository boundary.
    assert_eq!(packages, vec!["sub/child".to_string()]);
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_cancel_before_dirty_returns_cancelled_with_zero_debounce() {
    // Arrange: active watcher with a pending dirty edit and cancellation already requested.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::write(repo.join("a.txt"), "v1").unwrap();
    let store =
        GraphSession::open(&repo.join("weld-out/graph.db"), &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    fs::write(repo.join("a.txt"), "v2").unwrap();
    assert_eq!(
        watcher.wait_for_changes(
            Duration::ZERO,
            Duration::from_secs(2),
            &AtomicBool::new(false),
        ),
        WatchWaitStatus::Changed
    );
    let cancel = AtomicBool::new(true);

    // Act: call wait_for_changes with zero debounce while cancel is already true.
    let status = watcher.wait_for_changes(Duration::ZERO, Duration::from_secs(1), &cancel);

    // Assert: cancellation takes priority over pending dirty paths and zero debounce.
    assert_eq!(status, WatchWaitStatus::Cancelled);
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_checkout_rev_roundtrip_triggers_full_rescan() {
    // Arrange: watch repo on None, transition to Some("rev1"), then back to None.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::write(repo.join("a.txt"), "v1").unwrap();
    let store =
        GraphSession::open(&repo.join("weld-out/graph.db"), &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, Some("rev1"), &store, &mut stats)
        .unwrap();

    // Act: reconcile back to mutable working tree (`checkout_rev = None`).
    let outcome = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();

    // Assert: transition clears prior watcher state and performs a full rescan instead of `watcher_clean`.
    assert_ne!(outcome.mode, "watcher_clean");
    let baseline = store.get_baseline(&RepoId::root()).unwrap();
    assert_eq!(baseline.checkout_rev, None);
}

fn setup_repo_with_gitlink(repo: &Path, gitlink_name: &str) -> (PathBuf, Vec<u8>) {
    init_git_repo(repo);
    let sub = repo.join(gitlink_name);
    fs::create_dir_all(&sub).unwrap();
    init_git_repo(&sub);
    fs::write(sub.join("data.txt"), "v1").unwrap();
    commit_all(&sub, "sub init");
    run_git(
        repo,
        &[
            "--literal-pathspecs",
            "-c",
            "advice.addEmbeddedRepo=false",
            "add",
            "--",
            gitlink_name,
        ],
    );
    run_git(repo, &["commit", "-q", "-m", "add gitlink"]);
    let db_path = repo.join("weld-out/state/graph.db");
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    reconcile_repo(&RepoId::root(), repo, None, &store, &mut stats).unwrap();
    let key = record_source_file(repo, &store, &format!("{gitlink_name}/data.txt"));
    store.commit().unwrap();
    (db_path, key)
}

#[test]
fn reconcile_repo_gitlink_replaced_by_file_falls_back_to_rehash() {
    // Arrange: tracked gitlink `vendor/` with persisted `vendor/data.txt`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let (db_path, key) = setup_repo_with_gitlink(&repo, "vendor");
    let vendor = repo.join("vendor");
    fs::remove_dir_all(&vendor).unwrap();
    fs::write(&vendor, "now a regular file").unwrap();

    // Act: reconcile after gitlink `T` typechange to a regular file.
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: gitlink promotion triggers rehash fallback and invalidates `vendor/data.txt`.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_gitlink_staged_delete_and_untracked_file_falls_back_to_rehash() {
    // Arrange: tracked gitlink `vendor/` staged for deletion and replaced by an untracked file.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let (db_path, key) = setup_repo_with_gitlink(&repo, "vendor");
    let vendor = repo.join("vendor");
    run_git(&repo, &["rm", "-q", "-f", "--cached", "vendor"]);
    fs::remove_dir_all(&vendor).unwrap();
    fs::write(&vendor, "untracked replacement").unwrap();

    // Act: reconcile after staged `D` + untracked file at the former gitlink path.
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: gitlink promotion triggers rehash fallback and invalidates `vendor/data.txt`.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[cfg(unix)]
#[test]
fn reconcile_repo_gitlink_with_pathspec_magic_name_falls_back_to_rehash() {
    // Arrange: tracked gitlink whose name begins with Git pathspec magic `:(exclude)sub`.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let (db_path, key) = setup_repo_with_gitlink(&repo, ":(exclude)sub");
    let sub = repo.join(":(exclude)sub");
    fs::remove_dir_all(&sub).unwrap();
    fs::write(&sub, "replacement file").unwrap();

    // Act: reconcile after replacing the pathspec-magic gitlink with a regular file.
    let store = GraphSession::open(&db_path, &repo.to_string_lossy()).unwrap();
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: `--literal-pathspecs` preserves gitlink detection and invalidates `:(exclude)sub/data.txt`.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_repo_missing_baseline_with_existing_observation_rehashes_instead_of_cold() {
    // Arrange: persisted `a.txt` observation with no saved baseline in the store.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("a.txt"), "v1").unwrap();
    commit_all(&repo, "init");
    let store =
        GraphSession::open(&repo.join("weld-out/graph.db"), &repo.to_string_lossy()).unwrap();
    let a_key = record_source_file(&repo, &store, "a.txt");
    fs::write(repo.join("a.txt"), "v2").unwrap();

    // Act: reconcile without a saved baseline.
    let mut stats = Stats::default();
    let outcome = reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats).unwrap();

    // Assert: pre-existing observations are rehashed instead of silently sealed as cold.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert_eq!(outcome.changed_keys, vec![a_key]);
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_wait_for_changes_max_duration_does_not_panic() {
    // Arrange: watched repo and a cancel flag tripped by a background thread.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let store =
        GraphSession::open(&repo.join("weld-out/graph.db"), &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        cancel_worker.store(true, Ordering::Release);
    });

    // Act: wait with `Duration::MAX` for both debounce and timeout.
    let status = watcher.wait_for_changes(Duration::MAX, Duration::MAX, &cancel);
    stopper.join().unwrap();

    // Assert: checked deadline arithmetic avoids panic and honors cancellation.
    assert_eq!(status, WatchWaitStatus::Cancelled);
}

#[cfg(target_os = "linux")]
#[test]
fn watch_change_source_new_subdir_with_non_utf8_entry_overflows_to_rehash() {
    // Arrange: watched non-git repo with a persisted `a.txt` observation.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    fs::write(repo.join("a.txt"), "v1").unwrap();
    let store =
        GraphSession::open(&repo.join("weld-out/graph.db"), &repo.to_string_lossy()).unwrap();
    let watcher = super::WatchChangeSource::new();
    let mut stats = Stats::default();
    let _ = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();
    let _ = record_source_file(&repo, &store, "a.txt");
    let subdir = repo.join("sub");
    fs::create_dir_all(&subdir).unwrap();
    fs::write(subdir.join(OsStr::from_bytes(b"bad-\xff.txt")), "x").unwrap();

    // Act: reconcile after creating a subdirectory containing a non-UTF-8 filename.
    let outcome = watcher
        .reconcile_repo(&RepoId::root(), &repo, None, &store, &mut stats)
        .unwrap();

    // Assert: non-UTF-8 entry in a new subdirectory overflows instead of mangling with U+FFFD.
    assert_eq!(outcome.mode, "rehash_fallback");
}
