use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use tempfile::tempdir;

use super::discover_repo_packages;
use super::find_repo_root;
use super::observe_dir;
use super::observe_file;
use super::parse_porcelain_z;
use super::reconcile;
use crate::model::FileObservation;
use crate::model::Key;
use crate::model::NodeRecord;
use crate::model::NodeState;
use crate::model::Stats;
use crate::model::Value;
use crate::store::GraphStore;

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {:?} failed", args);
}

fn init_git_repo(repo: &Path) {
    run_git(repo, &["init", "-q"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "Weld Test"]);
}

fn commit_all(repo: &Path, msg: &str) {
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", msg]);
}

fn record_source_file(repo: &Path, store: &mut GraphStore, rel_path: &str) -> String {
    let mut stats = Stats::default();
    let obs = observe_file(repo, rel_path, &mut stats).unwrap();
    let key = Key::SourceFile {
        path: rel_path.to_string(),
    }
    .encode();
    let rev = store.alloc_rev();
    store
        .put_node(
            NodeRecord {
                key: key.clone(),
                kind: "source_file".to_string(),
                state: NodeState::Valid,
                value_rev: rev,
                value: Some(Value::SourceFile(obs)),
                error: None,
                updated_run_id: store.run_id,
            },
            Some(Vec::new()),
            &mut stats,
        )
        .unwrap();
    key
}

#[test]
fn find_repo_root_nested_package_with_repo_toml_selects_root() {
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
fn parse_porcelain_z_modified_rename_and_untracked_captures_all_paths() {
    // Arrange: NUL-separated porcelain v1 status with modified, renamed, and untracked entries.
    let raw = " M src/a.txt\0R  new.txt\0old.txt\0?? extra.txt\0";

    // Act: parse porcelain output.
    let (dirty, untracked) = parse_porcelain_z(raw, "").unwrap();

    // Assert: both rename endpoints are marked dirty and untracked is separated.
    assert!(dirty.contains("src/a.txt"));
    assert!(dirty.contains("new.txt"));
    assert!(dirty.contains("old.txt"));
    assert!(untracked.contains("extra.txt"));
}

#[test]
fn parse_porcelain_z_parent_traversal_path_returns_none() {
    // Arrange: malformed status entry with escaping path.
    let raw = " M ../outside.txt\0";

    // Act: parse porcelain output.
    let parsed = parse_porcelain_z(raw, "");

    // Assert: unsupported paths fall back instead of being silently dropped.
    assert!(parsed.is_none());
}

#[test]
fn parse_porcelain_z_subdir_prefix_strips_prefix_and_maps_ancestor_gitignore() {
    // Arrange: status entries from a parent Git repo with repo_root at `p/app/`.
    let raw =
        " M p/app/data.txt\0?? p/app/new.txt\0 M .gitignore\0 M p/.gitignore\0 M other/x.txt\0";

    // Act: parse porcelain output using the subdir prefix.
    let (dirty, untracked) = parse_porcelain_z(raw, "p/app/").unwrap();

    // Assert: subdir paths are stripped, ancestor .gitignore triggers fallback marker, and sibling paths are ignored.
    assert!(dirty.contains("data.txt"));
    assert!(dirty.contains(".gitignore"));
    assert!(!dirty.contains("other/x.txt"));
    assert!(untracked.contains("new.txt"));
}

#[test]
fn observe_file_leaf_and_intermediate_symlinks_return_symlink_observation() {
    // Arrange: a regular file, a leaf symlink, and an intermediate directory symlink.
    let dir = tempdir().unwrap();
    let real_dir = dir.path().join("real_dir");
    fs::create_dir_all(&real_dir).unwrap();
    fs::write(real_dir.join("file.txt"), "hello").unwrap();
    symlink("real_dir/file.txt", dir.path().join("leaf.txt")).unwrap();
    symlink("real_dir", dir.path().join("link_dir")).unwrap();
    let mut stats = Stats::default();

    // Act: observe leaf symlink, path through symlinked directory, and symlinked package dir.
    let leaf_obs = observe_file(dir.path(), "leaf.txt", &mut stats).unwrap();
    let nested_obs = observe_file(dir.path(), "link_dir/file.txt", &mut stats).unwrap();
    let dir_obs = observe_dir(dir.path(), "link_dir").unwrap();

    // Assert: symlinks are reported without hashing targets and symlinked dirs are not traversed.
    assert!(matches!(leaf_obs, FileObservation::Symlink { .. }));
    assert!(matches!(nested_obs, FileObservation::Symlink { .. }));
    assert!(!dir_obs.exists);
    assert_eq!(stats.files_hashed, 0);
}

#[test]
fn reconcile_subdir_repo_toml_detects_dirty_and_committed_edits() {
    // Arrange: Git repo at root with a nested Weld repo at `app/` and persisted source observation.
    let dir = tempdir().unwrap();
    let mono = dir.path().canonicalize().unwrap();
    init_git_repo(&mono);
    let app = mono.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("REPO.toml"), "[repo]\nname = \"app\"\n").unwrap();
    fs::write(app.join("data.txt"), "v1").unwrap();
    commit_all(&mono, "init");
    let db_path = app.join("weld-out/state/graph.db");
    let app_str = app.to_string_lossy().to_string();
    let key = {
        let mut store = GraphStore::open(&db_path, &app_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&app, &mut store, &mut stats).unwrap();
        let k = record_source_file(&app, &mut store, "data.txt");
        store.commit(&mut stats).unwrap();
        k
    };

    // Act: modify `data.txt` as dirty, reconcile, then modify again, commit, and reconcile.
    fs::write(app.join("data.txt"), "v2").unwrap();
    let dirty_outcome = {
        let mut store = GraphStore::open(&db_path, &app_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&app, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    fs::write(app.join("data.txt"), "v3").unwrap();
    commit_all(&mono, "v3");
    let committed_outcome = {
        let mut store = GraphStore::open(&db_path, &app_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&app, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: both dirty and committed edits inside the subdir repo are detected via git_delta.
    assert_eq!(dirty_outcome.mode, "git_delta");
    assert_eq!(dirty_outcome.changed_keys, vec![key.clone()]);
    assert_eq!(committed_outcome.mode, "git_delta");
    assert_eq!(committed_outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_core_filemode_false_detects_executable_bit_change() {
    // Arrange: Git repo with `core.fileMode = false` and persisted non-executable script.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    run_git(&repo, &["config", "core.fileMode", "false"]);
    let script = repo.join("run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let k = record_source_file(&repo, &mut store, "run.sh");
        store.commit(&mut stats).unwrap();
        k
    };

    // Act: flip executable bit without changing file contents and reconcile.
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let outcome = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: git_delta observes the executable bit change despite core.fileMode=false.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}

#[test]
fn reconcile_newly_gitignored_input_repopulates_ignored_inputs_and_detects_later_edit() {
    // Arrange: untracked input recorded before `.gitignore` is added and committed.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join("REPO.toml"), "[repo]\nname = \"ign\"\n").unwrap();
    commit_all(&repo, "init");
    fs::write(repo.join("secret.txt"), "v1").unwrap();
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let key = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let k = record_source_file(&repo, &mut store, "secret.txt");
        store.commit(&mut stats).unwrap();
        k
    };
    fs::write(repo.join(".gitignore"), "secret.txt\n").unwrap();
    commit_all(&repo, "ignore secret");

    // Act: reconcile after `.gitignore` commit (rehash_fallback), then edit `secret.txt` and reconcile again.
    let fallback_outcome = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    fs::write(repo.join("secret.txt"), "v2").unwrap();
    let edit_outcome = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: rehash_fallback records `secret.txt` in ignored_inputs so subsequent edits are detected.
    assert_eq!(fallback_outcome.mode, "rehash_fallback");
    assert_eq!(edit_outcome.mode, "git_delta");
    assert_eq!(edit_outcome.changed_keys, vec![key]);
}

fn record_package_dir(repo: &Path, store: &mut GraphStore, package: &str) -> String {
    let mut stats = Stats::default();
    let obs = observe_dir(repo, package).unwrap();
    let key = Key::PackageDir {
        package: package.to_string(),
    }
    .encode();
    let rev = store.alloc_rev();
    store
        .put_node(
            NodeRecord {
                key: key.clone(),
                kind: "package_dir".to_string(),
                state: NodeState::Valid,
                value_rev: rev,
                value: Some(Value::PackageDir(obs)),
                error: None,
                updated_run_id: store.run_id,
            },
            Some(Vec::new()),
            &mut stats,
        )
        .unwrap();
    key
}

fn record_repo_packages(repo: &Path, store: &mut GraphStore) -> String {
    let mut stats = Stats::default();
    let packages = discover_repo_packages(repo).unwrap();
    let key = Key::RepoPackages.encode();
    let rev = store.alloc_rev();
    store
        .put_node(
            NodeRecord {
                key: key.clone(),
                kind: "repo_packages".to_string(),
                state: NodeState::Valid,
                value_rev: rev,
                value: Some(Value::RepoPackages { packages }),
                error: None,
                updated_run_id: store.run_id,
            },
            Some(Vec::new()),
            &mut stats,
        )
        .unwrap();
    key
}

#[test]
fn reconcile_new_gitignored_file_in_glob_dir_stays_excluded_until_gitignore_changes() {
    // Arrange: Git repo ignoring `*.gen`, with persisted root PackageDir observation.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    fs::write(repo.join(".gitignore"), "*.gen\n").unwrap();
    fs::write(repo.join("keep.txt"), "ok").unwrap();
    fs::write(repo.join("first.gen"), "g1").unwrap();
    commit_all(&repo, "init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let dir_key = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let k = record_package_dir(&repo, &mut store, "");
        store.commit(&mut stats).unwrap();
        k
    };

    // Act: add a second gitignored file, reconcile (noop), then remove the ignore rule and reconcile.
    fs::write(repo.join("second.gen"), "g2").unwrap();
    let after_new_ignored = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    let obs_while_ignored = observe_dir(&repo, "").unwrap();
    fs::write(repo.join(".gitignore"), "").unwrap();
    let after_unignore = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    let obs_after_unignore = observe_dir(&repo, "").unwrap();

    // Assert: gitignored files stay excluded on both cold/incremental runs, and un-ignoring invalidates PackageDir.
    assert_eq!(after_new_ignored.mode, "noop_clean");
    assert!(
        !obs_while_ignored
            .entries
            .iter()
            .any(|e| e.name.ends_with(".gen"))
    );
    assert_eq!(after_unignore.mode, "rehash_fallback");
    assert_eq!(after_unignore.changed_keys, vec![dir_key]);
    assert!(
        obs_after_unignore
            .entries
            .iter()
            .any(|e| e.name == "second.gen")
    );
}

#[test]
fn reconcile_git_info_exclude_edit_invalidates_package_dir_and_repo_packages() {
    // Arrange: Git repo with untracked file and subpackage recorded before `.git/info/exclude` is edited.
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
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let dk = record_package_dir(&repo, &mut store, "");
        let pk = record_repo_packages(&repo, &mut store);
        store.commit(&mut stats).unwrap();
        (dk, pk)
    };

    // Act: add ignore rules to `.git/info/exclude` and reconcile.
    fs::write(repo.join(".git/info/exclude"), "*.gen\nsub/\n").unwrap();
    let outcome = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    let pkgs = discover_repo_packages(&repo).unwrap();

    // Assert: exclude change triggers rehash_fallback and updates both PackageDir and RepoPackages.
    assert_eq!(outcome.mode, "rehash_fallback");
    assert!(outcome.changed_keys.contains(&dir_key));
    assert!(outcome.changed_keys.contains(&pkg_key));
    assert_eq!(pkgs, vec!["".to_string()]);
}

#[test]
fn reconcile_git_rm_cached_in_ignored_dir_invalidates_package_dir() {
    // Arrange: force-tracked file inside a gitignored directory with persisted SourceFile and PackageDir.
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
    let dir_key = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        record_source_file(&repo, &mut store, "gen/forced.txt");
        let dk = record_package_dir(&repo, &mut store, "");
        store.commit(&mut stats).unwrap();
        dk
    };

    // Act: untrack `gen/forced.txt` while keeping identical bytes on disk, commit, and reconcile.
    run_git(&repo, &["rm", "--cached", "-q", "gen/forced.txt"]);
    commit_all(&repo, "untrack forced");
    let outcome = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    let obs = observe_dir(&repo, "").unwrap();

    // Assert: PackageDir is invalidated and drops the now-ignored `gen` directory.
    assert_eq!(outcome.mode, "git_delta");
    assert!(outcome.changed_keys.contains(&dir_key));
    assert!(!obs.entries.iter().any(|e| e.name == "gen"));
}

#[test]
fn reconcile_dirty_and_deleted_ignored_submodule_falls_back_to_rehash() {
    // Arrange: tracked gitlink `vendor/` with `ignore=all` configured and persisted `vendor/data.txt`.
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
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let k = record_source_file(&repo, &mut store, "vendor/data.txt");
        store.commit(&mut stats).unwrap();
        k
    };

    // Act: dirty `vendor/data.txt`, reconcile, revert it, reconcile, then delete `vendor/` and reconcile.
    fs::write(vendor.join("data.txt"), "v2").unwrap();
    let dirty_out = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    fs::write(vendor.join("data.txt"), "v1").unwrap();
    let revert_out = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    fs::remove_dir_all(&vendor).unwrap();
    let deleted_out = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: dirty ignored submodule, revert, and unstaged deletion all fall back and detect `vendor/data.txt`.
    assert_eq!(dirty_out.mode, "rehash_fallback");
    assert_eq!(dirty_out.changed_keys, vec![key.clone()]);
    assert_eq!(revert_out.mode, "rehash_fallback");
    assert_eq!(revert_out.changed_keys, vec![key.clone()]);
    assert_eq!(deleted_out.mode, "rehash_fallback");
    assert_eq!(deleted_out.changed_keys, vec![key]);
}

#[test]
fn reconcile_committed_gitlink_deletion_and_untracked_nested_repo_fall_back_to_rehash() {
    // Arrange: tracked gitlink `vendor/` and untracked nested repo `nested/` with persisted files.
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    init_git_repo(&repo);
    let vendor = repo.join("vendor");
    fs::create_dir_all(&vendor).unwrap();
    init_git_repo(&vendor);
    fs::write(vendor.join("a.txt"), "a1").unwrap();
    commit_all(&vendor, "v init");
    run_git(
        &repo,
        &["-c", "advice.addEmbeddedRepo=false", "add", "vendor"],
    );
    run_git(&repo, &["commit", "-q", "-m", "add vendor"]);
    let nested = repo.join("nested");
    fs::create_dir_all(&nested).unwrap();
    init_git_repo(&nested);
    fs::write(nested.join("b.txt"), "b1").unwrap();
    commit_all(&nested, "n init");
    let db_path = repo.join("weld-out/state/graph.db");
    let repo_str = repo.to_string_lossy().to_string();
    let (v_key, n_key) = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&repo, &mut store, &mut stats).unwrap();
        let vk = record_source_file(&repo, &mut store, "vendor/a.txt");
        let nk = record_source_file(&repo, &mut store, "nested/b.txt");
        store.commit(&mut stats).unwrap();
        (vk, nk)
    };

    // Act: remove untracked `nested/` first, then commit `git rm vendor`.
    fs::remove_dir_all(&nested).unwrap();
    let after_nested_rm = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };
    fs::remove_dir_all(&vendor).unwrap();
    run_git(&repo, &["rm", "-q", "vendor"]);
    run_git(&repo, &["commit", "-q", "-m", "rm vendor"]);
    let after_vendor_commit_rm = {
        let mut store = GraphStore::open(&db_path, &repo_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&repo, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: both deletions trigger conservative rehash_fallback and invalidate nested files.
    assert_eq!(after_nested_rm.mode, "rehash_fallback");
    assert_eq!(after_nested_rm.changed_keys, vec![n_key]);
    assert_eq!(after_vendor_commit_rm.mode, "rehash_fallback");
    assert_eq!(after_vendor_commit_rm.changed_keys, vec![v_key]);
}

#[test]
fn reconcile_subdir_repo_with_diff_relative_true_detects_committed_edits() {
    // Arrange: parent Git repo with `diff.relative = true` and subdir Weld repo at `app/`.
    let dir = tempdir().unwrap();
    let mono = dir.path().canonicalize().unwrap();
    init_git_repo(&mono);
    run_git(&mono, &["config", "diff.relative", "true"]);
    let app = mono.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("REPO.toml"), "[repo]\nname = \"app\"\n").unwrap();
    fs::write(app.join("data.txt"), "v1").unwrap();
    commit_all(&mono, "init");
    let db_path = app.join("weld-out/state/graph.db");
    let app_str = app.to_string_lossy().to_string();
    let key = {
        let mut store = GraphStore::open(&db_path, &app_str).unwrap();
        let mut stats = Stats::default();
        reconcile(&app, &mut store, &mut stats).unwrap();
        let k = record_source_file(&app, &mut store, "data.txt");
        store.commit(&mut stats).unwrap();
        k
    };

    // Act: modify and commit `app/data.txt`, then reconcile.
    fs::write(app.join("data.txt"), "v2").unwrap();
    commit_all(&mono, "v2");
    let outcome = {
        let mut store = GraphStore::open(&db_path, &app_str).unwrap();
        let mut stats = Stats::default();
        let out = reconcile(&app, &mut store, &mut stats).unwrap();
        store.commit(&mut stats).unwrap();
        out
    };

    // Assert: diff overrides `diff.relative=true` and detects the committed edit via git_delta.
    assert_eq!(outcome.mode, "git_delta");
    assert_eq!(outcome.changed_keys, vec![key]);
}
