use std::env;
use std::fs;
use std::fs::File;
use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::BufRead;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::BufReader;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Child;
use std::process::Command;
use std::process::Output;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Stdio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::mpsc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::thread;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;
use std::time::SystemTime;

use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use tempfile::tempdir;

fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    #[cfg(windows)]
    if let Some(text) = canonical.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(canonical)
}

fn starlark_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn file_url(path: &Path) -> String {
    let normalized = starlark_path(path);
    if normalized.starts_with('/') {
        return format!("file://{normalized}");
    }
    format!("file:///{normalized}")
}

fn abs_env_bin(var_name: &str) -> PathBuf {
    let raw = env::var(var_name).unwrap_or_else(|_| panic!("{var_name} must be set"));
    canonicalize_clean(Path::new(&raw))
        .unwrap_or_else(|err| panic!("canonicalize {var_name}={raw}: {err}"))
}

fn weld_bin() -> PathBuf {
    abs_env_bin("WELD_BIN")
}

fn fixture_bin() -> PathBuf {
    abs_env_bin("WELD_FIXTURE")
}

fn fixture_arg() -> String {
    let path = fixture_bin();
    let text = path.to_str().expect("WELD_FIXTURE must be valid UTF-8");
    serde_json::to_string(text).expect("quote fixture path for Starlark")
}

fn run_weld(repo: &Path, args: &[&str]) -> (Output, Value) {
    let (subcommand, rest) = args.split_first().expect("non-empty weld args");
    let output = Command::new(weld_bin())
        .arg(subcommand)
        .arg("--repo")
        .arg(repo)
        .arg("--json")
        .env("WELD_CONFIG", "")
        .env("WELD_NO_DAEMON", "1")
        .args(rest)
        .output()
        .expect("spawn weld");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, json)
}

fn git_cmd(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed with {status}");
}

fn init_git_repo(repo: &Path) {
    git_cmd(repo, &["init", "-q", "-b", "main"]);
    git_cmd(repo, &["config", "user.email", "test@example.com"]);
    git_cmd(repo, &["config", "user.name", "Test User"]);
}

fn git_commit_all(repo: &Path, message: &str) {
    git_cmd(repo, &["add", "-A"]);
    git_cmd(repo, &["commit", "-q", "-m", message]);
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).unwrap();
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_path).unwrap();
                symlink(target, &dst_path).unwrap();
            }
            #[cfg(not(unix))]
            if src_path.is_dir() {
                copy_dir_recursive(&src_path, &dst_path);
            } else {
                fs::copy(&src_path, &dst_path).unwrap();
            }
        } else if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(&dst_path, meta.permissions());
            }
        }
    }
}

fn create_weld_repo() -> TempDir {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("WELD"), "");
    dir
}

fn create_git_weld_repo() -> TempDir {
    let dir = create_weld_repo();
    init_git_repo(dir.path());
    write_file(&dir.path().join(".gitignore"), "weld-out/\n");
    dir
}

fn first_materialized_path(json: &Value) -> PathBuf {
    PathBuf::from(json["materialized"][0]["path"].as_str().unwrap())
}

fn install_repo_fixture(repo: &Path) -> &'static str {
    #[cfg(windows)]
    let rel = "tools/fixture_tool.exe";
    #[cfg(not(windows))]
    let rel = "tools/fixture_tool";
    let dest = repo.join(rel);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::copy(fixture_bin(), &dest).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
    rel
}

#[test]
fn build_fresh_second_process_noop_skips_starlark_and_actions() {
    // Arrange: a committed git repo with a .bzl macro and genrule action.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture_rel = install_repo_fixture(repo);
    write_file(&repo.join("in.txt"), "hello\n");
    write_file(
        &repo.join("defs.bzl"),
        &format!(
            r#"
def upper(name, src, out):
    genrule(
        name = name,
        srcs = [src, "{fixture_rel}"],
        outs = [out],
        cmd = ["{fixture_rel}", "upper", "$(location " + src + ")", "$(OUT " + out + ")"],
    )
"#
        ),
    );
    write_file(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "upper")
upper(name = "app", src = "in.txt", out = "app.txt")
"#,
    );
    git_commit_all(repo, "initial");

    // Act: cold build in process 1, then clean no-op rebuild in process 2.
    let (out1, json1) = run_weld(repo, &["build", "//:app"]);
    let (out2, json2) = run_weld(repo, &["build", "//:app"]);

    // Assert: process 1 builds once; process 2 skips Starlark, hashing, and actions.
    assert!(out1.status.success(), "{json1}");
    assert_eq!(json1["stats"]["cold_start"], true);
    assert_eq!(json1["stats"]["actions_executed"], 1);
    assert!(out2.status.success(), "{json2}");
    assert_eq!(json2["stats"]["cold_start"], false);
    assert_eq!(json2["stats"]["baseline_mode"], "noop_clean");
    assert_eq!(json2["stats"]["starlark_build_evals"], 0);
    assert_eq!(json2["stats"]["starlark_bzl_evals"], 0);
    assert_eq!(json2["stats"]["actions_executed"], 0);
    assert_eq!(json2["stats"]["files_hashed"], 0);
    assert_eq!(json2["stats"]["forward_edges_read"], 0);
    assert_eq!(json2["stats"]["reverse_edges_read"], 0);
    assert_eq!(json2["stats"]["targets_skipped_clean"], 1);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json1)).unwrap(),
        "HELLO\n"
    );
}

#[test]
fn build_changed_edge_with_equal_value_cuts_off_downstream_then_follows_new_edge() {
    // Arrange: `:mid` aliases `//pkg_a:data`; both packages export `data.txt` with identical bytes.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    for pkg in ["pkg_a", "pkg_b"] {
        write_file(&repo.join(pkg).join("data.txt"), "same\n");
        write_file(
            &repo.join(pkg).join("BUILD"),
            r#"export_file(name = "data", src = "data.txt", visibility = ["PUBLIC"])"#,
        );
    }
    let build_template = |actual: &str| {
        format!(
            r#"
alias(name = "mid", actual = "{actual}")
genrule(
    name = "top",
    deps = [":mid"],
    outs = ["top.txt"],
    cmd = [{fixture}, "copy", "--prefix", "TOP:", "$(location :mid)", "$(OUT top.txt)"],
)
"#
        )
    };
    write_file(&repo.join("BUILD"), &build_template("//pkg_a:data"));
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:top"]).0.status.success());

    // Act: rewire `:mid` from `//pkg_a:data` to `//pkg_b:data` (equal value), then edit `pkg_b/data.txt`.
    write_file(&repo.join("BUILD"), &build_template("//pkg_b:data"));
    let (out2, json2) = run_weld(repo, &["build", "//:top"]);
    write_file(&repo.join("pkg_b/data.txt"), "changed\n");
    let (out3, json3) = run_weld(repo, &["build", "//:top"]);

    // Assert: rewiring follows the new canonical producer path (updating argv); editing pkg_b propagates through the new edge.
    assert!(out2.status.success(), "{json2}");
    assert_eq!(json2["stats"]["actions_executed"], 1);
    assert!(out3.status.success(), "{json3}");
    assert_eq!(json3["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json3)).unwrap(),
        "TOP:changed\n"
    );
}

#[test]
fn build_partial_build_and_dirty_revert_persists_suspect_marks_and_rechecks() {
    // Arrange: shared source feeding `:left` and `:right`.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("shared.txt"), "v1\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "left",
    srcs = ["shared.txt"],
    outs = ["left.txt"],
    cmd = [{fixture}, "copy", "--prefix", "L:", "$(location shared.txt)", "$(OUT left.txt)"],
)
genrule(
    name = "right",
    srcs = ["shared.txt"],
    outs = ["right.txt"],
    cmd = [{fixture}, "copy", "--prefix", "R:", "$(location shared.txt)", "$(OUT right.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    assert!(
        run_weld(repo, &["build", "//:left", "//:right"])
            .0
            .status
            .success()
    );

    // Act: edit shared.txt, build only `:left`, then build `:right`, then revert shared.txt and rebuild `:left`.
    write_file(&repo.join("shared.txt"), "v2\n");
    let (out_left, json_left) = run_weld(repo, &["build", "//:left"]);
    let (out_right, json_right) = run_weld(repo, &["build", "//:right"]);
    write_file(&repo.join("shared.txt"), "v1\n");
    let (out_revert, json_revert) = run_weld(repo, &["build", "//:left"]);

    // Assert: `:right` picks up persisted suspect invalidation and revert is detected via previous dirty paths.
    assert!(out_left.status.success(), "{json_left}");
    assert_eq!(json_left["stats"]["actions_executed"], 1);
    assert!(out_right.status.success(), "{json_right}");
    assert_eq!(json_right["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json_right)).unwrap(),
        "R:v2\n"
    );
    assert!(out_revert.status.success(), "{json_revert}");
    assert!(
        json_revert["stats"]["dirty_rechecked_paths"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json_revert)).unwrap(),
        "L:v1\n"
    );
}

#[test]
fn build_deleted_output_and_evicted_cas_blob_rematerializes_and_recovers() {
    // Arrange: build a target once so output and CAS blob exist.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "payload\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "app",
    srcs = ["in.txt"],
    outs = ["app.txt"],
    cmd = [{fixture}, "copy", "--prefix", "OUT:", "$(location in.txt)", "$(OUT app.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (init_ok, init_json) = run_weld(repo, &["build", "//:app"]);
    assert!(init_ok.status.success(), "{init_json}");
    let out_file = first_materialized_path(&init_json);

    // Act: delete only materialized output, then delete both output and CAS directory.
    fs::remove_file(&out_file).unwrap();
    let (out_remat, json_remat) = run_weld(repo, &["build", "//:app"]);
    fs::remove_file(&out_file).unwrap();
    fs::remove_dir_all(repo.join("weld-out/cas/sha256")).unwrap();
    let (out_rec, json_rec) = run_weld(repo, &["build", "//:app"]);

    // Assert: deleted output re-materializes without re-running; evicted blob triggers recovery.
    assert!(out_remat.status.success(), "{json_remat}");
    assert_eq!(json_remat["stats"]["actions_executed"], 0);
    assert_eq!(json_remat["stats"]["artifacts_materialized"], 1);
    assert!(out_rec.status.success(), "{json_rec}");
    assert_eq!(json_rec["stats"]["cas_evictions_recovered"], 1);
    assert_eq!(fs::read_to_string(&out_file).unwrap(), "OUT:payload\n");
}

#[test]
fn test_mapped_batch_rule_reuses_unaffected_retains_mixed_passes_and_handles_removal() {
    // Arrange: a mapped_test_rule with discovery and batched runner reading a source JSON file.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(
        &repo.join("cases.json"),
        r#"{"tst1": {"fp": "A", "pass": true}, "tst2": {"fp": "B", "pass": true}}"#,
    );
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
mapped_test_rule(
    name = "suite",
    discover_tool = {fixture},
    discover_args = ["discover-json"],
    run_tool = {fixture},
    run_args = ["run-cases"],
    srcs = ["cases.json"],
    fingerprint_covered_srcs = ["cases.json"],
    env = {{"SRC": "cases.json"}},
    batch = True,
)
"#
        ),
    );
    git_commit_all(repo, "initial");

    // Act: initial batch run, mixed failure, retry without edits, forced rerun, then case removal.
    let (r1, j1) = run_weld(repo, &["test", "//:suite"]);
    write_file(
        &repo.join("cases.json"),
        r#"{"tst1": {"fp": "A2", "pass": false}, "tst2": {"fp": "B", "pass": true}}"#,
    );
    let (r2, j2) = run_weld(repo, &["test", "//:suite"]);
    let (r3, j3) = run_weld(repo, &["test", "//:suite"]);
    let (r4, j4) = run_weld(repo, &["test", "//:suite", "--case", "tst2", "--rerun"]);
    write_file(
        &repo.join("cases.json"),
        r#"{"tst2": {"fp": "B", "pass": true}}"#,
    );
    let (r5, j5) = run_weld(repo, &["test", "//:suite"]);

    // Assert: batching, partial reuse, mixed failure retry, forced rerun, and removal all match spec.
    assert!(r1.status.success(), "{j1}");
    assert_eq!(j1["stats"]["map_batches_executed"], 1);
    assert_eq!(j1["stats"]["map_items_executed"], 2);
    assert!(!r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["map_batches_executed"], 1);
    assert_eq!(j2["stats"]["map_items_executed"], 1);
    assert_eq!(j2["stats"]["map_items_reused"], 1);
    assert_eq!(j2["stats"]["map_items_failed"], 1);
    assert!(!r3.status.success(), "{j3}");
    assert_eq!(j3["stats"]["map_items_executed"], 1);
    assert_eq!(j3["stats"]["map_items_reused"], 1);
    assert!(r4.status.success(), "{j4}");
    assert_eq!(j4["stats"]["map_items_executed"], 1);
    assert_eq!(j4["stats"]["map_items_reused"], 0);
    assert!(r5.status.success(), "{j5}");
    assert_eq!(j5["test_reports"][0]["cases"].as_array().unwrap().len(), 1);
    assert_eq!(j5["test_reports"][0]["cases"][0]["id"], "tst2");
}

#[test]
fn build_non_git_repo_falls_back_to_rehash_and_detects_edits() {
    // Arrange: a directory with WELD and no .git folder.
    let dir = create_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "one");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "app",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = [{fixture}, "copy", "$(location in.txt)", "$(OUT out.txt)"],
)
"#
        ),
    );

    // Act: build cold, edit input, rebuild.
    let (r1, _) = run_weld(repo, &["build", "//:app"]);
    write_file(&repo.join("in.txt"), "two");
    let (r2, j2) = run_weld(repo, &["build", "//:app"]);

    // Assert: rehash fallback detects the edit and rebuilds accurately.
    assert!(r1.status.success());
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["baseline_mode"], "rehash_fallback");
    assert_eq!(j2["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&j2)).unwrap(),
        "two"
    );
}

#[test]
fn build_neighbor_target_edit_cuts_off_unchanged_target() {
    // Arrange: two independent targets in one BUILD file.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("a.txt"), "alpha");
    write_file(&repo.join("b.txt"), "beta");
    let build_file = |second_out: &str| {
        format!(
            r#"
genrule(name = "first", srcs = ["a.txt"], outs = ["a.out"], cmd = [{fixture}, "copy", "$(location a.txt)", "$(OUT a.out)"])
genrule(name = "second", srcs = ["b.txt"], outs = ["{second_out}"], cmd = [{fixture}, "copy", "$(location b.txt)", "$(OUT {second_out})"])
"#
        )
    };
    write_file(&repo.join("BUILD"), &build_file("b.out"));
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:first"]).0.status.success());

    // Act: modify only `:second` in BUILD and rebuild `:first`.
    write_file(&repo.join("BUILD"), &build_file("b2.out"));
    let (res, json) = run_weld(repo, &["build", "//:first"]);

    // Assert: `:first` hits early cutoff without re-running its action.
    assert!(res.status.success(), "{json}");
    assert_eq!(json["stats"]["actions_executed"], 0);
    assert!(json["stats"]["targets_early_cutoff"].as_u64().unwrap() >= 1);
}

#[test]
fn build_dependency_cycle_reports_cycle_path() {
    // Arrange: two aliases referencing each other in a cycle.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    write_file(
        &repo.join("BUILD"),
        r#"
alias(name = "a", actual = ":b")
alias(name = "b", actual = ":a")
"#,
    );
    git_commit_all(repo, "initial");

    // Act: build one target in the cycle.
    let (res, json) = run_weld(repo, &["build", "//:a"]);

    // Assert: command fails and names the cycle.
    assert!(!res.status.success());
    let err = json["error"].as_str().unwrap_or("");
    assert!(err.contains("cycle"), "{json}");
    assert!(err.contains("//:a"), "{json}");
    assert!(err.contains("//:b"), "{json}");
}

#[test]
fn build_broken_bzl_module_fails_without_partial_exports() {
    // Arrange: a BUILD file loading a `.bzl` module that fails validation.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    write_file(
        &repo.join("broken.bzl"),
        r#"
def good():
    return 1
FAIL = 1 / 0
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"
load(":broken.bzl", "good")
filegroup(name = "ok", srcs = [])
"#,
    );
    git_commit_all(repo, "initial");

    // Act: build a target in the package.
    let (res, json) = run_weld(repo, &["build", "//:ok"]);

    // Assert: broken module fails evaluation cleanly.
    assert!(!res.status.success());
    assert_eq!(json["ok"], false);
}

#[test]
fn test_mapped_batch_rule_malformed_report_commits_zero_partial_passes() {
    // Arrange: runner reports only `tst1` pass and omits `tst2`.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
mapped_test_rule(
    name = "suite",
    discover_tool = {fixture},
    discover_args = ["discover-static", "tst1:A", "tst2:B"],
    run_tool = {fixture},
    run_args = ["run-malformed"],
    batch = True,
)
"#
        ),
    );
    git_commit_all(repo, "initial");

    // Act: run malformed suite twice.
    let (r1, j1) = run_weld(repo, &["test", "//:suite"]);
    let (r2, j2) = run_weld(repo, &["test", "//:suite"]);

    // Assert: both fail with missing case error and zero cached passes were committed.
    assert!(!r1.status.success(), "{j1}");
    assert!(j1["error"].as_str().unwrap().contains("missing"), "{j1}");
    assert!(!r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["map_items_reused"], 0);
}

#[test]
fn run_built_executable_forwards_args_and_exit_status() {
    // Arrange: an exported fixture executable invoked with forwarded subcommand arguments.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture_rel = install_repo_fixture(repo);
    write_file(
        &repo.join("BUILD"),
        &format!(r#"export_file(name = "app", src = "{fixture_rel}", executable = True)"#),
    );
    git_commit_all(repo, "initial");

    // Act: run with exit code 0 then exit code 7.
    let (r_ok, j_ok) = run_weld(repo, &["run", "//:app", "--", "exit-with", "0"]);
    let (r_fail, j_fail) = run_weld(repo, &["run", "//:app", "--", "exit-with", "7"]);

    // Assert: exit statuses are forwarded faithfully.
    assert!(r_ok.status.success(), "{j_ok}");
    assert_eq!(j_ok["run_exit_code"], 0);
    assert_eq!(r_fail.status.code(), Some(7));
    assert_eq!(j_fail["run_exit_code"], 7);
}

#[test]
fn test_recursive_pattern_discovers_added_package() {
    // Arrange: repo with one test package initially.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture_rel = install_repo_fixture(repo);
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"export_file(name = "ok", src = "{fixture_rel}", executable = True, visibility = ["PUBLIC"])"#
        ),
    );
    write_file(
        &repo.join("pkg1/BUILD"),
        r#"test_rule(name = "t1", tool = "//:ok", args = ["exit-with", "0"])"#,
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//..."]);
    assert!(r1.status.success(), "{j1}");
    assert_eq!(j1["targets"].as_array().unwrap().len(), 1);

    // Act: add a second package with a test target and run `weld test //...`.
    write_file(
        &repo.join("pkg2/BUILD"),
        r#"test_rule(name = "t2", tool = "//:ok", args = ["exit-with", "0"])"#,
    );
    let (r2, j2) = run_weld(repo, &["test", "//..."]);

    // Assert: newly added package is discovered and both test targets run.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["targets"].as_array().unwrap().len(), 2);
}

#[test]
fn test_broken_shared_binary_blocks_cached_pass_verdicts() {
    // Arrange: mapped test depending on a generated runner binary that initially builds and passes.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("flag.txt"), "OK");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "shared_runner",
    srcs = ["flag.txt"],
    outs = ["runner"],
    cmd = [{fixture}, "make-runner", "$(location flag.txt)", "$(OUT runner)"],
    executable = True,
)
mapped_test_rule(
    name = "suite",
    discover_tool = {fixture},
    discover_args = ["discover-static", "tst1:A"],
    run_tool = ":shared_runner",
    run_args = ["run-pass"],
    batch = True,
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (init_res, init_json) = run_weld(repo, &["test", "//:suite"]);
    assert!(init_res.status.success(), "{init_json}");

    // Act: break the shared runner build while keeping discovery fingerprint identical.
    write_file(&repo.join("flag.txt"), "BROKEN");
    let (res, json) = run_weld(repo, &["test", "//:suite"]);

    // Assert: test fails instead of serving the cached pass verdict.
    assert!(!res.status.success(), "{json}");
    assert_eq!(json["stats"]["map_items_reused"], 0);
}

#[test]
fn build_copied_snapshot_at_new_path_revalidates_and_reuses_unchanged_outputs() {
    // Arrange: build repo A, then copy repo A (including weld-out/state) to repo B.
    let dir_a = create_git_weld_repo();
    let dir_b = tempdir().unwrap();
    let repo_a = dir_a.path();
    let repo_b = dir_b.path();
    let fixture = fixture_arg();
    write_file(&repo_a.join("in.txt"), "hello");
    write_file(
        &repo_a.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["in.txt"], outs = ["out.txt"], cmd = [{fixture}, "copy", "--prefix", "C:", "$(location in.txt)", "$(OUT out.txt)"])"#
        ),
    );
    git_commit_all(repo_a, "initial");
    assert!(run_weld(repo_a, &["build", "//:app"]).0.status.success());
    copy_dir_recursive(repo_a, repo_b);

    // Act: build in repo B without editing files.
    let (res, json) = run_weld(repo_b, &["build", "//:app"]);

    // Assert: relocated clean Git checkout hits noop_clean with zero cold start and zero actions executed.
    assert!(res.status.success(), "{json}");
    assert_eq!(json["stats"]["cold_start"], false);
    assert_eq!(json["stats"]["baseline_mode"], "noop_clean");
    assert_eq!(json["stats"]["actions_executed"], 0);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json)).unwrap(),
        "C:hello"
    );
}

#[test]
fn build_transitive_bzl_edit_propagates_through_chain() {
    // Arrange: base.bzl -> mid.bzl -> top.bzl -> BUILD using BASE_TAG as a prefix.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "payload");
    write_file(&repo.join("base.bzl"), r#"BASE_TAG = "base-v1:""#);
    write_file(
        &repo.join("mid.bzl"),
        r#"
load(":base.bzl", "BASE_TAG")
def mid_tag():
    return BASE_TAG
"#,
    );
    write_file(
        &repo.join("top.bzl"),
        &format!(
            r#"
load(":mid.bzl", "mid_tag")
def emit(name, src, out):
    genrule(
        name = name,
        srcs = [src],
        outs = [out],
        cmd = [{fixture}, "copy", "--prefix", mid_tag(), "$(location " + src + ")", "$(OUT " + out + ")"],
    )
"#
        ),
    );
    write_file(
        &repo.join("BUILD"),
        r#"
load(":top.bzl", "emit")
emit(name = "app", src = "in.txt", out = "out.txt")
"#,
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["build", "//:app"]);
    assert!(r1.status.success(), "{j1}");
    assert_eq!(
        fs::read_to_string(first_materialized_path(&j1)).unwrap(),
        "base-v1:payload"
    );

    // Act: update only base.bzl and rebuild.
    write_file(&repo.join("base.bzl"), r#"BASE_TAG = "base-v2:""#);
    let (r2, j2) = run_weld(repo, &["build", "//:app"]);

    // Assert: transitive .bzl change propagates through mid and top to rebuild app.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&j2)).unwrap(),
        "base-v2:payload"
    );
}

#[test]
fn build_removing_subpackage_build_invalidates_enclosing_glob() {
    // Arrange: bundle/BUILD globs items/**/*.txt while bundle/items/sub/BUILD initially marks a subpackage.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    write_file(&repo.join("bundle/items/root.txt"), "root");
    write_file(&repo.join("bundle/items/sub/BUILD"), "");
    write_file(&repo.join("bundle/items/sub/nested.txt"), "nested");
    write_file(
        &repo.join("bundle/BUILD"),
        r#"filegroup(name = "list", srcs = glob(["items/**/*.txt"]))"#,
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["build", "//bundle:list"]);
    assert!(r1.status.success(), "{j1}");
    let first = j1["materialized"].to_string();
    assert!(first.contains("root.txt"), "{first}");
    assert!(!first.contains("nested.txt"), "{first}");

    // Act: remove bundle/items/sub/BUILD and rebuild //bundle:list.
    fs::remove_file(repo.join("bundle/items/sub/BUILD")).unwrap();
    let (r2, j2) = run_weld(repo, &["build", "//bundle:list"]);

    // Assert: enclosing glob invalidates and now includes nested.txt.
    assert!(r2.status.success(), "{j2}");
    let second = j2["materialized"].to_string();
    assert!(second.contains("nested.txt"), "{second}");
}

#[test]
fn build_genrule_cmd0_location_label_executes_built_tool() {
    // Arrange: formatter target in //tools executed via cmd[0] = "$(location //tools:formatter)".
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture_rel = install_repo_fixture(repo);
    let fixture_name = Path::new(fixture_rel)
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    write_file(
        &repo.join("tools/BUILD"),
        &format!(
            r#"export_file(name = "formatter", src = "{fixture_name}", executable = True, visibility = ["PUBLIC"])"#
        ),
    );
    write_file(&repo.join("in.txt"), "hello");
    write_file(
        &repo.join("BUILD"),
        r#"
genrule(
    name = "app",
    srcs = ["in.txt"],
    tools = ["//tools:formatter"],
    outs = ["out.txt"],
    cmd = ["$(location //tools:formatter)", "copy", "--prefix", "FMT:", "$(location in.txt)", "$(OUT out.txt)"],
)
"#,
    );
    git_commit_all(repo, "initial");

    // Act: build //:app.
    let (res, json) = run_weld(repo, &["build", "//:app"]);

    // Assert: $(location //tools:formatter) executes cleanly without path mangling.
    assert!(res.status.success(), "{json}");
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json)).unwrap(),
        "FMT:hello"
    );
}

#[test]
fn build_corrupt_and_truncated_graph_db_recovers_cold() {
    // Arrange: build once to create graph.db.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "data");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["in.txt"], outs = ["out.txt"], cmd = [{fixture}, "copy", "$(location in.txt)", "$(OUT out.txt)"])"#
        ),
    );
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:app"]).0.status.success());
    let db = repo.join("weld-out/graph.db");

    // Act: overwrite graph.db with garbage bytes, rebuild, then truncate graph.db and rebuild.
    fs::write(&db, b"not a sqlite database").unwrap();
    let (r1, j1) = run_weld(repo, &["build", "//:app"]);
    let raw = fs::read(&db).unwrap();
    fs::write(&db, &raw[..raw.len().min(64)]).unwrap();
    let (r2, j2) = run_weld(repo, &["build", "//:app"]);

    // Assert: both corrupt states recover cleanly via cold rebuild.
    assert!(r1.status.success(), "{j1}");
    assert_eq!(j1["stats"]["cold_start"], true);
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["cold_start"], true);
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) {
    let _ = fs::remove_file(path);
    write_file(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn test_single_test_rule_tool_change_invalidates_stale_pass() {
    // Arrange: test_rule passes using fixture_tool exit-with 0.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(
        &repo.join("BUILD"),
        &format!(r#"test_rule(name = "t", tool = {fixture}, args = ["exit-with", "0"])"#),
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//:t"]);
    assert!(r1.status.success(), "{j1}");

    // Act: switch exit code argument to 1 and rerun without --rerun.
    write_file(
        &repo.join("BUILD"),
        &format!(r#"test_rule(name = "t", tool = {fixture}, args = ["exit-with", "1"])"#),
    );
    let (r2, j2) = run_weld(repo, &["test", "//:t"]);

    // Assert: TargetDecl edge invalidates the cached pass and exit-with 1 fails.
    assert!(!r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["map_items_reused"], 0);
}

#[test]
fn build_alias_to_filegroup_does_not_expose_run_executable() {
    // Arrange: a filegroup containing an executable file, wrapped by an alias.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture_rel = install_repo_fixture(repo);
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
filegroup(name = "fg", srcs = ["{fixture_rel}"])
alias(name = "aliased", actual = ":fg")
"#
        ),
    );
    git_commit_all(repo, "initial");

    // Act: attempt to run the alias to the filegroup.
    let (res, json) = run_weld(repo, &["run", "//:aliased"]);

    // Assert: alias preserves filegroup's non-runnable semantics.
    assert!(!res.status.success(), "{json}");
    assert!(
        json["error"]
            .as_str()
            .unwrap_or("")
            .contains("no runnable executable"),
        "{json}"
    );
}

#[test]
fn test_mapped_test_clean_noop_writes_zero_nodes_and_no_checkpoint() {
    // Arrange: mapped test suite that already passed cleanly.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(
        &repo.join("cases.json"),
        r#"{"tst1": {"fp": "A", "pass": true}, "tst2": {"fp": "B", "pass": true}}"#,
    );
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
mapped_test_rule(
    name = "suite",
    discover_tool = {fixture},
    discover_args = ["discover-json"],
    run_tool = {fixture},
    run_args = ["run-cases"],
    srcs = ["cases.json"],
    fingerprint_covered_srcs = ["cases.json"],
    env = {{"SRC": "cases.json"}},
    batch = True,
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//:suite"]);
    assert!(r1.status.success(), "{j1}");

    // Act: repeat the exact same test command with zero edits.
    let (r2, j2) = run_weld(repo, &["test", "//:suite"]);

    // Assert: truly clean no-op reuses both items with zero writes and no checkpoint.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["map_items_reused"], 2);
    assert_eq!(j2["stats"]["map_items_executed"], 0);
    assert_eq!(j2["stats"]["nodes_written"], 0);
    assert_eq!(j2["stats"]["checkpoint_written"], false);
}

#[test]
fn build_prunes_stale_output_when_genrule_outs_changes() {
    // Arrange: genrule initially declares out1.txt.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "hello");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["in.txt"], outs = ["out1.txt"], cmd = [{fixture}, "copy", "$(location in.txt)", "$(OUT out1.txt)"])"#
        ),
    );
    git_commit_all(repo, "initial");
    let (first_ok, first_json) = run_weld(repo, &["build", "//:app"]);
    assert!(first_ok.status.success(), "{first_json}");
    let old_out = first_materialized_path(&first_json);
    assert!(old_out.exists());

    // Act: rename declared output to out2.txt and rebuild.
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["in.txt"], outs = ["out2.txt"], cmd = [{fixture}, "copy", "$(location in.txt)", "$(OUT out2.txt)"])"#
        ),
    );
    let (res, json) = run_weld(repo, &["build", "//:app"]);

    // Assert: out1.txt is pruned and out2.txt is present.
    assert!(res.status.success(), "{json}");
    assert!(!old_out.exists());
    assert_eq!(
        fs::read_to_string(first_materialized_path(&json)).unwrap(),
        "hello"
    );
}

#[test]
fn test_mapped_test_uncovered_src_invalidates_without_fingerprint_change() {
    // Arrange: fixture.txt is in srcs but NOT in fingerprint_covered_srcs.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(
        &repo.join("cases.json"),
        r#"{"tst1": {"fp": "A", "pass": true}}"#,
    );
    write_file(&repo.join("fixture.txt"), "v1");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
mapped_test_rule(
    name = "suite",
    discover_tool = {fixture},
    discover_args = ["discover-json"],
    run_tool = {fixture},
    run_args = ["run-cases"],
    srcs = ["cases.json", "fixture.txt"],
    fingerprint_covered_srcs = ["cases.json"],
    env = {{"SRC": "cases.json"}},
    batch = True,
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//:suite"]);
    assert!(r1.status.success(), "{j1}");

    // Act: modify uncovered fixture.txt without changing cases.json fingerprint.
    write_file(&repo.join("fixture.txt"), "v2");
    let (r2, j2) = run_weld(repo, &["test", "//:suite"]);

    // Assert: uncovered runtime fixture invalidates the test instead of serving a stale hit.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["map_items_executed"], 1);
    assert_eq!(j2["stats"]["map_items_reused"], 0);
}

#[cfg(unix)]
#[test]
fn build_and_test_host_tool_update_invalidates_clean_noop() {
    // Arrange: place real host executables outside the repo and use them as absolute tool paths.
    let dir = create_git_weld_repo();
    let host_dir = tempdir().unwrap();
    let repo = dir.path();
    let host_test_tool = host_dir.path().join("host_check");
    write_exec_script(&host_test_tool, "#!/bin/sh\nexit 0\n");
    let host_build_tool = host_dir.path().join("host_gen");
    fs::copy(fixture_bin(), &host_build_tool).unwrap();
    fs::set_permissions(&host_build_tool, fs::Permissions::from_mode(0o755)).unwrap();
    let host_test_str = serde_json::to_string(host_test_tool.to_str().unwrap()).unwrap();
    let host_build_str = serde_json::to_string(host_build_tool.to_str().unwrap()).unwrap();
    write_file(&repo.join("in.txt"), "hello");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "app",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = [{host_build_str}, "copy", "$(location in.txt)", "$(OUT out.txt)"],
)
test_rule(
    name = "check",
    tool = {host_test_str},
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:app"]).0.status.success());
    assert!(run_weld(repo, &["test", "//:check"]).0.status.success());

    // Act: replace both absolute host tools and rerun build + test with no repo edits.
    write_exec_script(&host_test_tool, "#!/bin/sh\nexit 1\n");
    let (test_res, test_json) = run_weld(repo, &["test", "//:check"]);
    write_exec_script(&host_build_tool, "#!/bin/sh\nexit 1\n");
    let (build_res, build_json) = run_weld(repo, &["build", "//:app"]);

    // Assert: both test and build detect the host tool replacement on no-op and fail.
    assert!(!test_res.status.success(), "{test_json}");
    assert_eq!(test_json["stats"]["map_items_reused"], 0);
    assert!(!build_res.status.success(), "{build_json}");
}

#[test]
fn state_graph_only_transfer_reuses_verdict_and_reproduces_missing_output() {
    // Arrange: two checkouts with matching sources but separate artifact stores.
    let source = create_git_weld_repo();
    let destination = create_git_weld_repo();
    let fixture = fixture_arg();
    let rules = format!(
        r#"
genrule(name = "index", srcs = ["in.txt"], outs = ["index.txt"], cmd = [{fixture}, "upper", "$(location in.txt)", "$(OUT index.txt)"])
test_rule(name = "check", tool = {fixture}, args = ["exit-with", "0"], deps = [":index"])
"#
    );
    for repo in [source.path(), destination.path()] {
        write_file(&repo.join("BUILD"), &rules);
        write_file(&repo.join("in.txt"), "hello");
        git_commit_all(repo, "initial");
    }
    let baseline = source.path().join("weld-out/baseline.sqlite");
    let file = baseline.to_str().unwrap();
    let (first, report) = run_weld(source.path(), &["test", "//:check"]);
    assert!(first.status.success(), "{report}");

    // Act: restore only the graph, request the verdict, then ask for the actual file.
    for (repo, operation) in [(source.path(), "save"), (destination.path(), "restore")] {
        let (result, json) = run_weld(repo, &["state", operation, file]);
        assert!(result.status.success(), "{json}");
    }
    let (test, verdict) = run_weld(destination.path(), &["test", "//:check"]);
    let (build, output) = run_weld(destination.path(), &["build", "//:index"]);

    // Assert: reuse the test without recompiling, then regenerate just the missing bytes.
    assert!(test.status.success(), "{verdict}");
    assert_eq!(verdict["test_reports"][0]["cases"][0]["cached"], true);
    assert_eq!(verdict["stats"]["actions_executed"], 0);
    assert!(build.status.success(), "{output}");
    assert_eq!(output["stats"]["cas_evictions_recovered"], 1);
    let path = output["materialized"][0]["path"].as_str().unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "HELLO");
}

#[test]
fn build_nested_packages_preserve_disjoint_output_trees() {
    // Arrange: the outer target has the same name as the nested package.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    write_file(
        &repo.join("foo/BUILD"),
        r#"export_file(name = "bar", src = "input")"#,
    );
    write_file(&repo.join("foo/input"), "outer");
    write_file(
        &repo.join("foo/bar/BUILD"),
        r#"export_file(name = "baz", src = "input")"#,
    );
    write_file(&repo.join("foo/bar/input"), "inner");
    git_commit_all(repo, "nested packages");

    // Act: materialize the inner target before pruning the outer target's outputs.
    let (inner, inner_report) = run_weld(repo, &["build", "//foo/bar:baz"]);
    let (outer, outer_report) = run_weld(repo, &["build", "//foo:bar"]);

    // Assert: both targets still own their content after the second invocation.
    assert!(inner.status.success(), "{inner_report}");
    assert!(outer.status.success(), "{outer_report}");
    for (report, expected) in [(inner_report, "inner"), (outer_report, "outer")] {
        let output = report["materialized"][0]["path"].as_str().unwrap();
        assert_eq!(fs::read_to_string(output).unwrap(), expected);
    }
}

#[test]
fn build_reverted_input_recovers_a_previous_action_result() {
    // Arrange: build two revisions of a single action.
    let repo = create_git_weld_repo();
    let root = repo.path();
    let fixture = fixture_arg();
    write_file(
        &root.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["input"], outs = ["result"], cmd = [{fixture}, "upper", "$(SRCS)", "$(OUTS)"])"#
        ),
    );
    write_file(&root.join("input"), "one");
    git_commit_all(root, "initial");
    let args = ["build", "//:app"];
    assert!(run_weld(root, &args).0.status.success());
    write_file(&root.join("input"), "two");
    assert_eq!(run_weld(root, &args).1["stats"]["actions_executed"], 1);

    // Act: revert, then repeat without any new edit.
    write_file(&root.join("input"), "one");
    let (status, report) = run_weld(root, &args);
    let (_, repeat) = run_weld(root, &args);

    // Assert: a historical hit needs a cache lookup. A clean graph hit does not.
    assert!(status.status.success(), "{report}");
    assert_eq!(report["stats"]["actions_executed"], 0);
    assert_eq!(report["stats"]["action_cache_hits"], 1);
    assert_eq!(
        fs::read_to_string(report["materialized"][0]["path"].as_str().unwrap()).unwrap(),
        "ONE"
    );
    assert_eq!(repeat["stats"]["action_cache_lookups"], 0);
}

#[cfg(unix)]
#[test]
fn build_redirected_output_directory_preserves_unrelated_files() {
    // Arrange: a local link points outside the target's owned output tree.
    let repo = create_git_weld_repo();
    let other = tempdir().unwrap();
    let marker = other.path().join("keep");
    write_file(&marker, "unrelated");
    let fixture = fixture_arg();
    write_file(&repo.path().join("input"), "data");
    write_file(
        &repo.path().join("BUILD"),
        &format!(
            r#"genrule(name = "data", srcs = ["input"], outs = ["out.txt"], cmd = [{fixture}, "copy", "$(location input)", "$(OUT out.txt)"])"#
        ),
    );
    let (warm_status, warm_json) = run_weld(repo.path(), &["build", "//:data"]);
    assert!(warm_status.status.success(), "{warm_json}");
    let target_dir = first_materialized_path(&warm_json)
        .parent()
        .unwrap()
        .to_path_buf();
    fs::remove_dir_all(&target_dir).unwrap();
    std::os::unix::fs::symlink(other.path(), &target_dir).unwrap();

    // Act: request output materialization.
    let (status, report) = run_weld(repo.path(), &["build", "//:data"]);

    // Assert: the redirected directory was neither pruned nor written to.
    assert!(!status.status.success(), "{report}");
    assert_eq!(fs::read_to_string(marker).unwrap(), "unrelated");
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 1);
}

#[test]
fn build_declared_host_helper_edit_invalidates_historical_action() {
    // Arrange: the command and the extra input are both absolute host paths.
    let repo = create_git_weld_repo();
    let host = tempdir().unwrap();
    let helper = host.path().join("helper");
    let path = serde_json::to_string(&helper).unwrap();
    let fixture = fixture_arg();
    write_file(&helper, "first");
    write_file(
        &repo.path().join("BUILD"),
        &format!(
            r#"genrule(name = "app", tools = [{path}], outs = ["out"], cmd = [{fixture}, "upper", {path}, "$(OUTS)"])"#
        ),
    );
    git_commit_all(repo.path(), "original");
    let args = ["build", "//:app"];
    assert!(run_weld(repo.path(), &args).0.status.success());

    // Act: retain the same command line, but change the helper's contents.
    write_file(&helper, "second");
    let (status, report) = run_weld(repo.path(), &args);

    // Assert: neither the graph nor the action cache supplied the previous result.
    assert!(status.status.success(), "{report}");
    assert_eq!(report["stats"]["action_cache_hits"], 0);
    assert_eq!(
        fs::read_to_string(report["materialized"][0]["path"].as_str().unwrap()).unwrap(),
        "SECOND"
    );
}

#[test]
fn build_multi_output_subtarget_change_cuts_off_sibling_consumer_without_ac_probe() {
    // Arrange: one multi-output genrule feeding two independent subtarget consumers.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("a.in"), "alpha-v1\n");
    write_file(&repo.join("b.in"), "beta-v1\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "multi",
    srcs = ["a.in", "b.in"],
    outs = ["a.txt", "b.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location a.in)", "$(OUT a.txt)", "$(location b.in)", "$(OUT b.txt)"],
)
genrule(
    name = "use_a",
    deps = [":multi[a.txt]"],
    outs = ["out_a.txt"],
    cmd = [{fixture}, "copy", "--prefix", "A:", "$(location :multi[a.txt])", "$(OUT out_a.txt)"],
)
genrule(
    name = "use_b",
    deps = [":multi[b.txt]"],
    outs = ["out_b.txt"],
    cmd = [{fixture}, "copy", "--prefix", "B:", "$(location :multi[b.txt])", "$(OUT out_b.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (warm_status, warm) = run_weld(repo, &["build", "//:use_a", "//:use_b"]);
    assert!(warm_status.status.success(), "{warm}");
    assert_eq!(warm["stats"]["actions_executed"], 3);
    assert_eq!(warm["stats"]["action_cache_lookups"], 3);

    // Act: verify clean no-op, edit only a.in, rebuild use_b, verify no-op, then rebuild use_a and clean cache.
    let (noop1_status, noop1) = run_weld(repo, &["build", "//:use_b"]);
    write_file(&repo.join("a.in"), "alpha-v2\n");
    let (cutoff_status, cutoff) = run_weld(repo, &["build", "//:use_b"]);
    let (noop2_status, noop2) = run_weld(repo, &["build", "//:use_b"]);
    let (partial_a_status, partial_a) = run_weld(repo, &["build", "//:use_a"]);
    write_file(&repo.join("a.in"), "alpha-v3\n");
    let (both_status, both) = run_weld(repo, &["build", "//:use_a", "//:use_b"]);
    fs::remove_dir_all(repo.join("weld-out")).unwrap();
    let (cold_status, cold) = run_weld(repo, &["build", "//:use_a", "//:use_b"]);

    // Assert: use_b cuts off without execution or AC probe, clean no-ops stay zero-write, and cold matches.
    assert!(noop1_status.status.success(), "{noop1}");
    assert_eq!(noop1["stats"]["actions_executed"], 0);
    assert_eq!(noop1["stats"]["action_cache_lookups"], 0);
    assert_eq!(noop1["stats"]["nodes_written"], 0);
    assert_eq!(noop1["stats"]["checkpoint_written"], false);
    assert!(cutoff_status.status.success(), "{cutoff}");
    assert_eq!(cutoff["stats"]["actions_executed"], 1);
    assert_eq!(cutoff["stats"]["action_cache_lookups"], 1);
    assert_eq!(cutoff["stats"]["action_cache_hits"], 0);
    assert_eq!(cutoff["stats"]["targets_analyzed"], 0);
    assert_eq!(cutoff["stats"]["targets_early_cutoff"], 1);
    assert_eq!(cutoff["stats"]["artifacts_materialized"], 0);
    assert!(noop2_status.status.success(), "{noop2}");
    assert_eq!(noop2["stats"]["actions_executed"], 0);
    assert_eq!(noop2["stats"]["action_cache_lookups"], 0);
    assert_eq!(noop2["stats"]["nodes_written"], 0);
    assert_eq!(noop2["stats"]["checkpoint_written"], false);
    assert!(partial_a_status.status.success(), "{partial_a}");
    assert_eq!(partial_a["stats"]["actions_executed"], 1);
    assert_eq!(partial_a["stats"]["action_cache_lookups"], 1);
    assert!(
        partial_a["stats"]["targets_skipped_clean"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(both_status.status.success(), "{both}");
    assert_eq!(both["stats"]["actions_executed"], 2);
    assert_eq!(both["stats"]["action_cache_lookups"], 2);
    assert_eq!(both["stats"]["targets_early_cutoff"], 1);
    assert!(cold_status.status.success(), "{cold}");
    assert_eq!(cold["stats"]["actions_executed"], 3);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&cold)).unwrap(),
        "A:alpha-v3\n"
    );
    assert_eq!(
        fs::read_to_string(cold["materialized"][1]["path"].as_str().unwrap()).unwrap(),
        "B:beta-v1\n"
    );
}

#[test]
fn build_cli_subtarget_selection_materializes_only_requested_preserves_siblings_and_recovers_cas() {
    // Arrange: a multi-output genrule in a clean repository.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("a.in"), "one\n");
    write_file(&repo.join("b.in"), "two\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "multi",
    srcs = ["a.in", "b.in"],
    outs = ["a.txt", "b.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location a.in)", "$(OUT a.txt)", "$(location b.in)", "$(OUT b.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    // Act: build only [a.txt], verify clean no-op, build [b.txt], rebuild both cold in one command, then recover evicted CAS.
    let (only_a_status, only_a) = run_weld(repo, &["build", "//:multi[a.txt]"]);
    let out_a = first_materialized_path(&only_a);
    let out_b = out_a.parent().unwrap().join("b.txt");
    let b_missing_after_a = !out_b.exists();
    let (noop_a_status, noop_a) = run_weld(repo, &["build", "//:multi[a.txt]"]);
    let (only_b_status, only_b) = run_weld(repo, &["build", "//:multi[b.txt]"]);
    let both_exist_after_b = out_a.exists() && out_b.exists();
    write_file(&repo.join("a.in"), "one-updated\n");
    let (update_a_status, update_a) = run_weld(repo, &["build", "//:multi[a.txt]"]);
    let b_preserved_after_a_update = out_b.exists();
    fs::remove_file(&out_a).unwrap();
    fs::remove_dir_all(repo.join("weld-out/cas/sha256")).unwrap();
    let (recover_status, recover) = run_weld(repo, &["build", "//:multi[a.txt]"]);
    fs::remove_dir_all(repo.join("weld-out")).unwrap();
    let (pair_status, pair) = run_weld(repo, &["build", "//:multi[a.txt]", "//:multi[b.txt]"]);

    // Assert: single invocation, selective materialization without pruning valid siblings, clean no-op, and CAS recovery.
    assert!(only_a_status.status.success(), "{only_a}");
    assert_eq!(only_a["targets"], serde_json::json!(["//:multi[a.txt]"]));
    assert_eq!(only_a["materialized"].as_array().unwrap().len(), 1);
    assert_eq!(only_a["stats"]["actions_executed"], 1);
    assert!(b_missing_after_a);
    assert!(noop_a_status.status.success(), "{noop_a}");
    assert_eq!(noop_a["stats"]["actions_executed"], 0);
    assert_eq!(noop_a["stats"]["nodes_written"], 0);
    assert_eq!(noop_a["stats"]["checkpoint_written"], false);
    assert_eq!(noop_a["stats"]["artifacts_materialized"], 0);
    assert!(only_b_status.status.success(), "{only_b}");
    assert_eq!(only_b["stats"]["actions_executed"], 0);
    assert_eq!(only_b["materialized"].as_array().unwrap().len(), 1);
    assert!(both_exist_after_b);
    assert!(update_a_status.status.success(), "{update_a}");
    assert!(b_preserved_after_a_update);
    assert!(recover_status.status.success(), "{recover}");
    assert_eq!(recover["stats"]["cas_evictions_recovered"], 1);
    assert_eq!(fs::read_to_string(&out_a).unwrap(), "one-updated\n");
    assert!(out_b.exists());
    assert!(pair_status.status.success(), "{pair}");
    assert_eq!(pair["stats"]["actions_executed"], 1);
    assert_eq!(pair["materialized"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(&out_a).unwrap(), "one-updated\n");
    assert_eq!(fs::read_to_string(&out_b).unwrap(), "two\n");
}

#[test]
fn build_removed_subtarget_prunes_stale_output_and_errors_for_cli_and_consumers() {
    // Arrange: build a two-output genrule and a consumer of b.txt, then remove b.txt from outs.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("a.in"), "alpha\n");
    write_file(&repo.join("b.in"), "beta\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "multi",
    srcs = ["a.in", "b.in"],
    outs = ["a.txt", "b.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location a.in)", "$(OUT a.txt)", "$(location b.in)", "$(OUT b.txt)"],
)
genrule(
    name = "use_b",
    deps = [":multi[b.txt]"],
    outs = ["out_b.txt"],
    cmd = [{fixture}, "copy", "$(location :multi[b.txt])", "$(OUT out_b.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "initial");
    let (init_ok, init_json) = run_weld(repo, &["build", "//:multi", "//:use_b"]);
    assert!(init_ok.status.success(), "{init_json}");
    let out_a = first_materialized_path(&init_json);
    let out_b = out_a.parent().unwrap().join("b.txt");
    assert!(out_a.exists() && out_b.exists());
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "multi",
    srcs = ["a.in"],
    outs = ["a.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location a.in)", "$(OUT a.txt)"],
)
genrule(
    name = "use_b",
    deps = [":multi[b.txt]"],
    outs = ["out_b.txt"],
    cmd = [{fixture}, "copy", "$(location :multi[b.txt])", "$(OUT out_b.txt)"],
)
"#
        ),
    );

    // Act: request removed subtarget via CLI and consumer on warm cache, build valid [a.txt], then retry cold.
    let (warm_cli_status, warm_cli) = run_weld(repo, &["build", "//:multi[b.txt]"]);
    let (warm_consumer_status, warm_consumer) = run_weld(repo, &["build", "//:use_b"]);
    let (valid_a_status, valid_a) = run_weld(repo, &["build", "//:multi[a.txt]"]);
    let a_present_after_prune = out_a.exists();
    let b_pruned = !out_b.exists();
    fs::remove_dir_all(repo.join("weld-out")).unwrap();
    let (cold_cli_status, cold_cli) = run_weld(repo, &["build", "//:multi[b.txt]"]);
    let (cold_consumer_status, cold_consumer) = run_weld(repo, &["build", "//:use_b"]);

    // Assert: removed subtarget errors in both warm and clean caches while valid subtarget build prunes stale output.
    for (status, json) in [
        (&warm_cli_status, &warm_cli),
        (&warm_consumer_status, &warm_consumer),
        (&cold_cli_status, &cold_cli),
        (&cold_consumer_status, &cold_consumer),
    ] {
        assert!(!status.status.success(), "{json}");
        assert!(
            json["error"]
                .as_str()
                .unwrap_or("")
                .contains("has no subtarget 'b.txt'"),
            "{json}"
        );
    }
    assert!(valid_a_status.status.success(), "{valid_a}");
    assert!(a_present_after_prune);
    assert!(b_pruned);
}

#[test]
fn build_subtarget_edge_replacement_cuts_off_follows_new_producer_and_recovers_cas() {
    // Arrange: two multi-output producers with equal a.txt bytes, aliased through :mid into :top.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("m1_a.in"), "same\n");
    write_file(&repo.join("m1_b.in"), "b1\n");
    write_file(&repo.join("m2_a.in"), "same\n");
    write_file(&repo.join("m2_b.in"), "b2\n");
    let build_for = |actual: &str| {
        format!(
            r#"
genrule(
    name = "m1",
    srcs = ["m1_a.in", "m1_b.in"],
    outs = ["a.txt", "b.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location m1_a.in)", "$(OUT a.txt)", "$(location m1_b.in)", "$(OUT b.txt)"],
)
genrule(
    name = "m2",
    srcs = ["m2_a.in", "m2_b.in"],
    outs = ["a.txt", "b.txt"],
    cmd = [{fixture}, "copy-pairs", "$(location m2_a.in)", "$(OUT a.txt)", "$(location m2_b.in)", "$(OUT b.txt)"],
)
alias(name = "mid", actual = "{actual}")
genrule(
    name = "top",
    deps = [":mid"],
    outs = ["top.txt"],
    cmd = [{fixture}, "copy", "--prefix", "TOP:", "$(location :mid)", "$(OUT top.txt)"],
)
"#
        )
    };
    write_file(&repo.join("BUILD"), &build_for(":m1[a.txt]"));
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:top"]).0.status.success());

    // Act: rewire to :m2[a.txt], edit old m1_a.in, edit sibling m2_b.in, edit new m2_a.in, then evict CAS.
    write_file(&repo.join("BUILD"), &build_for(":m2[a.txt]"));
    let (rewire_status, rewire) = run_weld(repo, &["build", "//:top"]);
    write_file(&repo.join("m1_a.in"), "old-edited\n");
    let (old_edit_status, old_edit) = run_weld(repo, &["build", "//:top"]);
    write_file(&repo.join("m2_b.in"), "b2-changed\n");
    let (sibling_status, sibling) = run_weld(repo, &["build", "//:top"]);
    write_file(&repo.join("m2_a.in"), "new-value\n");
    let (new_edit_status, new_edit) = run_weld(repo, &["build", "//:top"]);
    let top_out = first_materialized_path(&new_edit);
    fs::remove_file(&top_out).unwrap();
    fs::remove_dir_all(repo.join("weld-out/cas/sha256")).unwrap();
    let (recover_status, recover) = run_weld(repo, &["build", "//:top"]);

    // Assert: rewiring follows m2's canonical path, old edge detaches, new sibling cuts off, new output propagates, CAS recovers.
    assert!(rewire_status.status.success(), "{rewire}");
    assert_eq!(rewire["stats"]["actions_executed"], 2);
    assert_eq!(rewire["stats"]["action_cache_lookups"], 2);
    assert!(old_edit_status.status.success(), "{old_edit}");
    assert_eq!(old_edit["stats"]["actions_executed"], 0);
    assert!(old_edit["stats"]["targets_skipped_clean"].as_u64().unwrap() >= 1);
    assert!(sibling_status.status.success(), "{sibling}");
    assert_eq!(sibling["stats"]["actions_executed"], 1);
    assert_eq!(sibling["stats"]["action_cache_lookups"], 1);
    assert!(new_edit_status.status.success(), "{new_edit}");
    assert_eq!(new_edit["stats"]["actions_executed"], 2);
    assert_eq!(fs::read_to_string(&top_out).unwrap(), "TOP:new-value\n");
    assert!(recover_status.status.success(), "{recover}");
    assert!(
        recover["stats"]["cas_evictions_recovered"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert_eq!(fs::read_to_string(&top_out).unwrap(), "TOP:new-value\n");
}

#[test]
fn repo_inspect_json_reports_manifest_deps_and_cache() {
    // Arrange: repository containing WELD with git dep, local dep, toolchains, and cache.
    let dir = tempdir().unwrap();
    write_file(
        &dir.path().join("WELD"),
        r#"
repo(
    name = "demo",
    toolchains = ["//tc:rust"],
    config = {"mode": {"opt": True}},
    remote_cache = cache("127.0.0.1:8980", upload = True, tls = False),
)
git_dep("core", "git@github.com:Org/Core.git", rev = "0123456789abcdef0123456789abcdef01234567")
local_dep("util", "../util", subdir = "pkg")
"#,
    );

    // Act: run `weld repo inspect --dir <DIR> --json`.
    let output = Command::new(weld_bin())
        .args(["repo", "inspect", "--dir"])
        .arg(dir.path())
        .arg("--json")
        .env("WELD_CONFIG", "")
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();

    // Assert: parsed metadata and normalized canonical_origin match WELD.
    assert!(output.status.success(), "{json}");
    assert_eq!(json["name"], "demo");
    assert_eq!(json["toolchains"][0], "//tc:rust");
    assert_eq!(json["config"]["mode"]["opt"], "true");
    assert_eq!(json["remote_cache"]["address"], "127.0.0.1:8980");
    assert_eq!(json["deps"][0]["name"], "core");
    assert_eq!(json["deps"][0]["kind"], "git");
    assert_eq!(json["deps"][0]["canonical_origin"], "github.com/Org/Core");
    assert_eq!(json["deps"][1]["name"], "util");
    assert_eq!(json["deps"][1]["kind"], "path");
    assert_eq!(json["deps"][1]["subdir"], "pkg");
}

#[test]
fn workspace_status_json_detects_missing_repo_and_pin_conflicts() {
    // Arrange: workspace with two members pinning different revisions of the same git origin and one missing repo.
    let ws = tempdir().unwrap();
    let app = ws.path().join("app");
    let lib = ws.path().join("lib");
    write_file(
        &app.join("WELD"),
        r#"
repo(name = "app")
git_dep("shared", "https://github.com/Org/Shared.git", rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
"#,
    );
    write_file(
        &lib.join("WELD"),
        r#"
repo(name = "lib")
git_dep("shared", "git@github.com:Org/Shared.git", rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
"#,
    );
    write_file(
        &ws.path().join("WELD"),
        r#"
workspace(members = ["app", "lib"])
local_repo("app", "app")
local_repo("missing", "does-not-exist")
"#,
    );

    // Act: run `weld workspace status --dir <WS> --json`.
    let output = Command::new(weld_bin())
        .args(["workspace", "status", "--dir"])
        .arg(ws.path())
        .arg("--json")
        .env("WELD_CONFIG", "")
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();

    // Assert: status reports repo existence and deduplicates conflict across members and repos.
    assert!(output.status.success(), "{json}");
    assert_eq!(json["members"], json!(["app", "lib"]));
    let repos = json["repos"].as_array().unwrap();
    assert_eq!(repos[0]["name"], "app");
    assert_eq!(repos[0]["exists"], true);
    assert_eq!(repos[0]["repo_name"], "app");
    assert_eq!(repos[1]["name"], "missing");
    assert_eq!(repos[1]["exists"], false);
    let conflicts = json["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0]["canonical_origin"], "github.com/Org/Shared");
    let pins = conflicts[0]["pins"].as_array().unwrap();
    assert_eq!(pins.len(), 2);
    assert_eq!(pins[0]["owner"], "app");
    assert_eq!(pins[1]["owner"], "lib");
}

#[test]
fn lock_and_locked_build_with_git_subdir_succeed() {
    // Arrange: a git repo hosting a Weld dep under subdir 'sub/' and a root repo pinning it via git_dep.
    let remote = tempdir().unwrap();
    init_git_repo(remote.path());
    write_file(&remote.path().join("sub/WELD"), "repo(name = \"subdep\")\n");
    write_file(&remote.path().join("sub/msg.txt"), "from-subdir");
    write_file(
        &remote.path().join("sub/BUILD"),
        "export_file(name = \"msg\", src = \"msg.txt\", visibility = [\"PUBLIC\"])\n",
    );
    git_commit_all(remote.path(), "init subdir dep");
    let root = create_weld_repo();
    write_file(
        &root.path().join("WELD"),
        &format!(
            "repo(name = \"app\")\ngit_dep(\"subdep\", \"{}\", branch = \"main\", subdir = \"sub\")\n",
            file_url(remote.path())
        ),
    );
    write_file(
        &root.path().join("BUILD"),
        "alias(name = \"msg\", actual = \"@subdep//:msg\")\n",
    );

    // Act: run `weld lock` then `weld build --locked //:msg`.
    let (lock_out, lock_json) = run_weld(root.path(), &["lock"]);
    assert!(lock_out.status.success(), "{lock_json}");
    let lock_text = fs::read_to_string(root.path().join("WELD.lock")).unwrap();
    let lock_val: Value = serde_json::from_str(&lock_text).unwrap();
    let (build_out, build_json) = run_weld(root.path(), &["build", "--locked", "//:msg"]);

    // Assert: WELD.lock splits origin and subdir cleanly and locked build succeeds.
    let entry = &lock_val["repos"][0];
    assert_eq!(entry["subdir"], "sub");
    assert!(!entry["origin"].as_str().unwrap().contains('#'));
    assert!(build_out.status.success(), "{build_json}");
    assert_eq!(
        fs::read_to_string(first_materialized_path(&build_json)).unwrap(),
        "from-subdir"
    );
}

#[test]
fn run_from_subdir_and_external_repo_exec_and_reject_multi_match() {
    // Arrange: root repo with a subdirectory and an external local_dep exporting fixture_tool.
    let ext = create_weld_repo();
    let tool_rel = install_repo_fixture(ext.path());
    write_file(
        &ext.path().join("BUILD"),
        &format!(
            "export_file(name = \"tool\", src = \"{tool_rel}\", executable = True, visibility = [\"PUBLIC\"])\n"
        ),
    );
    let root = create_weld_repo();
    let sub = root.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    write_file(
        &root.path().join("WELD"),
        &format!(
            "repo(name = \"runner\")\nlocal_dep(\"ext\", \"{}\")\n",
            starlark_path(ext.path())
        ),
    );
    write_file(
        &root.path().join("BUILD"),
        "alias(name = \"tool_a\", actual = \"@ext//:tool\")\nalias(name = \"tool_b\", actual = \"@ext//:tool\")\n",
    );

    // Act: run @ext//:tool from sub/ and attempt wildcard `weld run //:all`.
    let run_ok = Command::new(weld_bin())
        .args(["run", "--repo"])
        .arg(root.path())
        .args(["--json", "@ext//:tool", "--", "exit-with", "0"])
        .env("WELD_CONFIG", "")
        .env("WELD_NO_DAEMON", "1")
        .current_dir(&sub)
        .output()
        .unwrap();
    let run_ok_json: Value = serde_json::from_slice(&run_ok.stdout).unwrap();
    let (multi_out, multi_json) = run_weld(root.path(), &["run", "//:all"]);

    // Assert: external tool executes cleanly from sub/ and multi-target run is rejected.
    assert!(run_ok.status.success(), "{run_ok_json}");
    assert_eq!(run_ok_json["run_exit_code"], 0);
    assert!(!multi_out.status.success());
    assert!(
        multi_json["error"]
            .as_str()
            .unwrap()
            .contains("expects exactly 1 target"),
        "{multi_json}"
    );
}

#[cfg(unix)]
struct DaemonGuard(PathBuf);

#[cfg(unix)]
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(weld_bin())
            .args(["daemon", "stop", "--repo"])
            .arg(&self.0)
            .env("WELD_CONFIG", "")
            .env_remove("WELD_NO_DAEMON")
            .output();
    }
}

#[cfg(unix)]
fn run_weld_daemon(repo: &Path, args: &[&str]) -> (Output, Value) {
    let output = Command::new(weld_bin())
        .arg("--repo")
        .arg(repo)
        .arg("--json")
        .args(args)
        .env("WELD_CONFIG", "")
        .env_remove("WELD_NO_DAEMON")
        .env("WELD_DAEMON_IDLE_SECS", "30")
        .output()
        .expect("spawn weld daemon client");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, json)
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_warm_noop_single_edit_and_new_subdir_file_use_watcher() {
    // Arrange: git repo with a globbed filegroup and a DaemonGuard to guarantee teardown.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    write_file(&repo.join("a.txt"), "v1");
    write_file(
        &repo.join("BUILD"),
        "filegroup(name = \"all\", srcs = glob([\"**/*.txt\"]))\n",
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: cold build, warm noop, single edit, new subdir file, edit subdir file, status, stop.
    let (c1, j1) = run_weld_daemon(repo, &["build", "//:all"]);
    let (c2, j2) = run_weld_daemon(repo, &["build", "//:all"]);
    write_file(&repo.join("a.txt"), "v2");
    let (c3, j3) = run_weld_daemon(repo, &["build", "//:all"]);
    write_file(&repo.join("sub/new.txt"), "hello");
    let (c4, j4) = run_weld_daemon(repo, &["build", "//:all"]);
    write_file(&repo.join("sub/new.txt"), "hello-v2");
    let (c5, j5) = run_weld_daemon(repo, &["build", "//:all"]);
    let (_, status_up) = run_weld_daemon(repo, &["daemon", "status"]);
    let (_, stop_res) = run_weld_daemon(repo, &["daemon", "stop"]);
    let (_, status_down) = run_weld_daemon(repo, &["daemon", "status"]);

    // Assert: watcher_clean skips work, watcher_delta rebuilds edits and new subdir files, stop cleans up.
    assert!(c1.status.success(), "{j1}");
    assert!(c2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["baseline_mode"], "watcher_clean");
    assert_eq!(j2["stats"]["actions_executed"], 0);
    assert_eq!(j2["stats"]["starlark_build_evals"], 0);
    assert!(c3.status.success(), "{j3}");
    assert_eq!(j3["stats"]["baseline_mode"], "watcher_delta");
    assert_eq!(
        fs::read_to_string(first_materialized_path(&j3)).unwrap(),
        "v2"
    );
    assert!(c4.status.success(), "{j4}");
    assert_eq!(j4["stats"]["baseline_mode"], "watcher_delta");
    assert_eq!(j4["materialized"].as_array().unwrap().len(), 2);
    assert!(c5.status.success(), "{j5}");
    assert_eq!(j5["stats"]["baseline_mode"], "watcher_delta");
    let new_mat = j5["materialized"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"].as_str().unwrap().ends_with("new.txt"))
        .unwrap()["path"]
        .as_str()
        .unwrap();
    assert_eq!(fs::read_to_string(new_mat).unwrap(), "hello-v2");
    assert_eq!(status_up["running"], true);
    assert_eq!(stop_res["stopped"], true);
    assert_eq!(status_down["running"], false);
}

#[cfg(unix)]
#[test]
fn daemon_clean_stops_running_daemon_and_no_daemon_bypasses_it() {
    // Arrange: two temp repos, one tested with --no-daemon and one cleaned while daemon is running.
    let bypass_dir = create_weld_repo();
    write_file(&bypass_dir.path().join("a.txt"), "ok");
    write_file(
        &bypass_dir.path().join("BUILD"),
        "export_file(name = \"a\", src = \"a.txt\")\n",
    );
    init_git_repo(bypass_dir.path());
    git_commit_all(bypass_dir.path(), "init");
    let clean_dir = create_weld_repo();
    let _guard = DaemonGuard(clean_dir.path().to_path_buf());
    write_file(&clean_dir.path().join("a.txt"), "ok");
    write_file(
        &clean_dir.path().join("BUILD"),
        "export_file(name = \"a\", src = \"a.txt\")\n",
    );
    init_git_repo(clean_dir.path());
    git_commit_all(clean_dir.path(), "init");

    // Act: build with --no-daemon on first repo; build via daemon then clean second repo.
    let (b_out, b_json) = run_weld_daemon(bypass_dir.path(), &["--no-daemon", "build", "//:a"]);
    let (_, bypass_status) = run_weld_daemon(bypass_dir.path(), &["daemon", "status"]);
    let (d_out, d_json) = run_weld_daemon(clean_dir.path(), &["build", "//:a"]);
    let (_, up_status) = run_weld_daemon(clean_dir.path(), &["daemon", "status"]);
    let (c_out, c_json) = run_weld_daemon(clean_dir.path(), &["clean"]);
    let (_, down_status) = run_weld_daemon(clean_dir.path(), &["daemon", "status"]);

    // Assert: --no-daemon never starts a daemon; weld clean stops the daemon and removes weld-out/.
    assert!(b_out.status.success(), "{b_json}");
    assert_eq!(bypass_status["running"], false);
    assert!(d_out.status.success(), "{d_json}");
    assert_eq!(up_status["running"], true);
    assert!(c_out.status.success(), "{c_json}");
    assert_eq!(down_status["running"], false);
    assert!(!clean_dir.path().join("weld-out").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_bzl_edit_invalidates_content_addressed_cache() {
    // Arrange: repo with a custom rule in defs.bzl emitting v1 under a live daemon.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    write_file(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "v1")
    return [DefaultInfo(default_output = out)]

emit = rule(impl = _impl, attrs = {})
"#,
    );
    write_file(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"emit\")\nemit(name = \"app\")\n",
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: build v1, edit defs.bzl to v2, and rebuild via the same daemon process.
    let (o1, j1) = run_weld_daemon(repo, &["build", "//:app"]);
    let c1 = fs::read_to_string(first_materialized_path(&j1)).unwrap();
    write_file(
        &repo.join("defs.bzl"),
        r#"
def _impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "v2")
    return [DefaultInfo(default_output = out)]

emit = rule(impl = _impl, attrs = {})
"#,
    );
    let (o2, j2) = run_weld_daemon(repo, &["build", "//:app"]);
    let c2 = fs::read_to_string(first_materialized_path(&j2)).unwrap();

    // Assert: content-addressed bzl_cache serves v2 cleanly across daemon commands.
    assert!(o1.status.success(), "{j1}");
    assert!(o2.status.success(), "{j2}");
    assert_eq!(c1, "v1");
    assert_eq!(c2, "v2");
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_detects_no_daemon_external_build_and_sees_fresh_state() {
    // Arrange: git repo with a live daemon serving v1.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    write_file(&repo.join("msg.txt"), "v1");
    write_file(
        &repo.join("BUILD"),
        "export_file(name = \"msg\", src = \"msg.txt\")\n",
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: build v1 via daemon, edit and build v2 via --no-daemon, then build via daemon again.
    let (o1, j1) = run_weld_daemon(repo, &["build", "//:msg"]);
    let c1 = fs::read_to_string(first_materialized_path(&j1)).unwrap();
    write_file(&repo.join("msg.txt"), "v2");
    let (o_ext, j_ext) = run_weld_daemon(repo, &["--no-daemon", "build", "//:msg"]);
    let c_ext = fs::read_to_string(first_materialized_path(&j_ext)).unwrap();
    let (o2, j2) = run_weld_daemon(repo, &["build", "//:msg"]);
    let c2 = fs::read_to_string(first_materialized_path(&j2)).unwrap();

    // Assert: daemon detects external graph.db commit and serves v2 without stale overlay state.
    assert!(o1.status.success(), "{j1}");
    assert!(o_ext.status.success(), "{j_ext}");
    assert!(o2.status.success(), "{j2}");
    assert_eq!(c1, "v1");
    assert_eq!(c_ext, "v2");
    assert_eq!(c2, "v2");
}

#[cfg(target_os = "linux")]
#[test]
fn daemon_handles_repo_path_longer_than_sun_len() {
    // Arrange: nested repository whose canonical path exceeds 110 bytes (SUN_LEN).
    let base = create_weld_repo();
    let long_repo = base
        .path()
        .join("segment_one_1234567890")
        .join("segment_two_1234567890")
        .join("segment_three_1234567890")
        .join("segment_four_1234567890")
        .join("segment_five_1234567890");
    fs::create_dir_all(&long_repo).unwrap();
    assert!(long_repo.to_string_lossy().len() > 110);
    let _guard = DaemonGuard(long_repo.clone());
    write_file(&long_repo.join("WELD"), "repo(name = \"longpath\")\n");
    write_file(&long_repo.join("a.txt"), "long-ok");
    write_file(
        &long_repo.join("BUILD"),
        "export_file(name = \"a\", src = \"a.txt\")\n",
    );
    init_git_repo(&long_repo);
    git_commit_all(&long_repo, "init");

    // Act: run cold and warm builds through the daemon.
    let (o1, j1) = run_weld_daemon(&long_repo, &["build", "//:a"]);
    let (o2, j2) = run_weld_daemon(&long_repo, &["build", "//:a"]);
    let (_, status) = run_weld_daemon(&long_repo, &["daemon", "status"]);

    // Assert: daemon binds a short runtime socket and reuses warm state cleanly.
    assert!(o1.status.success(), "{j1}");
    assert!(o2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["baseline_mode"], "watcher_clean");
    assert_eq!(status["running"], true);
}

#[test]
fn build_out_copies_single_executable_file_and_rejects_multi_or_dir_outputs() {
    // Arrange: repo exposing one executable file, one multi-output target, and one directory target.
    let dir = create_weld_repo();
    let tool_rel = install_repo_fixture(dir.path());
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
def _multi_impl(ctx):
    a = ctx.actions.declare_output("a.txt")
    b = ctx.actions.declare_output("b.txt")
    ctx.actions.write(a, "a")
    ctx.actions.write(b, "b")
    return [DefaultInfo(default_outputs = [a, b])]

def _dir_impl(ctx):
    d = ctx.actions.declare_output("bundle", dir = True)
    ctx.actions.copied_dir(d, {})
    return [DefaultInfo(default_output = d)]

multi = rule(impl = _multi_impl, attrs = {})
bundle = rule(impl = _dir_impl, attrs = {})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        &format!(
            "load(\":defs.bzl\", \"multi\", \"bundle\")\n\
export_file(name = \"tool\", src = \"{tool_rel}\", executable = True)\n\
multi(name = \"two\")\n\
bundle(name = \"dir\")\n"
        ),
    );
    let out_file = dir.path().join("copied/tool-bin");

    // Act: build single executable with --out, then try multi-output and directory targets with --out.
    let (ok_cmd, ok_json) = run_weld(
        dir.path(),
        &["build", "//:tool", "--out", out_file.to_str().unwrap()],
    );
    let (multi_cmd, multi_json) = run_weld(
        dir.path(),
        &["build", "//:two", "--out", out_file.to_str().unwrap()],
    );
    let (dir_cmd, dir_json) = run_weld(
        dir.path(),
        &["build", "//:dir", "--out", out_file.to_str().unwrap()],
    );

    // Assert: single file copied preserving executable bit; multi and dir targets rejected clearly.
    assert!(ok_cmd.status.success(), "{ok_json}");
    assert!(out_file.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(fs::metadata(&out_file).unwrap().permissions().mode() & 0o111 != 0);
    }
    assert!(!multi_cmd.status.success());
    assert!(
        multi_json["error"]
            .as_str()
            .unwrap()
            .contains("exactly 1 materialized file output"),
        "{multi_json}"
    );
    assert!(!dir_cmd.status.success());
    assert!(
        dir_json["error"]
            .as_str()
            .unwrap()
            .contains("single file output"),
        "{dir_json}"
    );
}

#[test]
fn cli_ui_agent_and_cquery_aquery_follow_stream_discipline() {
    // Arrange: repo with a simple target and a failing action target.
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("WELD"), "repo(name = \"ux\")\n");
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
def _ok_impl(ctx):
    out = ctx.actions.declare_output("ok.txt")
    ctx.actions.write(out, "ok\n")
    return [DefaultInfo(default_output = out)]

ok_rule = rule(impl = _ok_impl, attrs = {})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        "load(\":defs.bzl\", \"ok_rule\")\nok_rule(name = \"hello\")\n",
    );

    // Act: build in --ui=agent mode, then run cquery and aquery --json.
    let build_cmd = Command::new(weld_bin())
        .current_dir(dir.path())
        .env("WELD_CONFIG", "")
        .args(["--no-daemon", "--ui", "agent", "build", "//:hello"])
        .output()
        .unwrap();
    let cquery_cmd = Command::new(weld_bin())
        .current_dir(dir.path())
        .env("WELD_CONFIG", "")
        .args(["--no-daemon", "cquery", "deps(//:hello)"])
        .output()
        .unwrap();
    let (aquery_cmd, aquery_json) = run_weld(dir.path(), &["aquery", "//:hello"]);

    // Assert: agent build writes terse summary only to stderr; cquery/aquery write data to stdout.
    assert!(build_cmd.status.success());
    assert!(build_cmd.stdout.is_empty());
    let build_err = String::from_utf8_lossy(&build_cmd.stderr);
    assert!(
        build_err.starts_with("ok: build 1 target in "),
        "{build_err}"
    );
    assert!(cquery_cmd.status.success());
    assert_eq!(
        String::from_utf8_lossy(&cquery_cmd.stdout).trim(),
        "//:hello"
    );
    assert!(aquery_cmd.status.success(), "{aquery_json}");
    assert_eq!(aquery_json["aquery_actions"][0]["owner"], "//:hello");
    assert_eq!(aquery_json["aquery_actions"][0]["category"], "write");
}

#[test]
fn build_no_materialize_runs_actions_and_validations_without_writing_gen() {
    // Arrange: repo with a passing and failing validated target backed by fixture actions.
    let dir = create_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "hello");
    write_file(&repo.join("broken.txt"), "BROKEN");
    write_file(
        &repo.join("defs.bzl"),
        &format!(
            r#"
def _validated_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.run([{fixture}, "copy", "--prefix", "OK:", ctx.attrs.src, out.as_output()], category = "gen")
    val = ctx.actions.declare_output("val.txt")
    if ctx.attrs.fail_validation:
        ctx.actions.run([{fixture}, "make-runner", ctx.attrs.src, val.as_output()], category = "val")
    else:
        ctx.actions.run([{fixture}, "copy", "--prefix", "V:", ctx.attrs.src, val.as_output()], category = "val")
    return [
        DefaultInfo(default_output = out),
        ValidationInfo(validations = [ValidationSpec(name = "lint", validation_result = val)]),
    ]

validated = rule(
    impl = _validated_impl,
    attrs = {{
        "src": attrs.source(),
        "fail_validation": attrs.bool(default = False),
    }},
)
"#
        ),
    );
    write_file(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "validated")
validated(name = "good", src = "in.txt")
validated(name = "bad_val", src = "broken.txt", fail_validation = True)
"#,
    );

    // Act: build both targets with --no-materialize, then materialize //:good normally.
    let (good_no_mat_out, good_no_mat_json) =
        run_weld(repo, &["build", "--no-materialize", "//:good"]);
    let gen_exists_after_no_mat = repo.join("weld-out").join("gen").exists();
    let (bad_val_out, bad_val_json) = run_weld(repo, &["build", "--no-materialize", "//:bad_val"]);
    let (good_mat_out, good_mat_json) = run_weld(repo, &["build", "//:good"]);

    // Assert: actions and validations executed without writing gen/; subsequent materialize reuses cache.
    assert!(good_no_mat_out.status.success(), "{good_no_mat_json}");
    assert!(
        good_no_mat_json.get("materialized").is_none(),
        "{good_no_mat_json}"
    );
    assert_eq!(good_no_mat_json["stats"]["actions_executed"], 2);
    assert!(!gen_exists_after_no_mat);
    assert!(!bad_val_out.status.success(), "{bad_val_json}");
    assert!(good_mat_out.status.success(), "{good_mat_json}");
    assert_eq!(good_mat_json["stats"]["actions_executed"], 0);
    assert_eq!(
        fs::read_to_string(first_materialized_path(&good_mat_json)).unwrap(),
        "OK:hello"
    );
}

#[cfg(unix)]
#[test]
fn daemon_on_demand_persistence_keeps_ram_overlay_until_state_flush() {
    // Arrange: repo configured with persistence(mode = "on_demand").
    let dir = tempdir().unwrap();
    let _guard = DaemonGuard(dir.path().to_path_buf());
    write_file(
        &dir.path().join("WELD"),
        "repo(name = \"ondemand\")\npersistence(mode = \"on_demand\")\n",
    );
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "ok\n")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        "load(\":defs.bzl\", \"gen\")\ngen(name = \"a\")\n",
    );

    // Act: build via daemon (kept in RAM), verify SQLite not yet checkpointed, then flush and check fresh --no-daemon build.
    let (first, first_json) = run_weld_daemon(dir.path(), &["build", "//:a"]);
    let (flush, flush_json) = run_weld_daemon(dir.path(), &["state", "flush"]);
    let (stop, _) = run_weld_daemon(dir.path(), &["daemon", "stop"]);
    let (_, after_flush_json) = run_weld(dir.path(), &["build", "//:a"]);

    // Assert: daemon build deferred SQLite commit; state flush persisted it so --no-daemon hits cleanly.
    assert!(first.status.success(), "{first_json}");
    assert_eq!(first_json["stats"]["checkpoint_written"], false);
    assert!(flush.status.success(), "{flush_json}");
    assert_eq!(flush_json["flushed"], true);
    assert!(stop.status.success());
    assert_eq!(after_flush_json["stats"]["cold_start"], false);
    assert_eq!(after_flush_json["stats"]["starlark_build_evals"], 0);
    assert_eq!(after_flush_json["stats"]["actions_executed"], 0);
}

#[cfg(unix)]
#[test]
fn daemon_on_demand_persistence_flushes_on_graceful_stop() {
    // Arrange: repo configured with persistence(mode = "on_demand").
    let dir = tempdir().unwrap();
    let _guard = DaemonGuard(dir.path().to_path_buf());
    write_file(
        &dir.path().join("WELD"),
        "repo(name = \"stopflush\")\npersistence(mode = \"on_demand\")\n",
    );
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "ok\n")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        "load(\":defs.bzl\", \"gen\")\ngen(name = \"b\")\n",
    );

    // Act: build via daemon without explicit flush, stop daemon cleanly, then run --no-daemon build.
    let (first, first_json) = run_weld_daemon(dir.path(), &["build", "//:b"]);
    let (stop, _) = run_weld_daemon(dir.path(), &["daemon", "stop"]);
    let (_, after_stop_json) = run_weld(dir.path(), &["build", "//:b"]);

    // Assert: graceful stop flushed the RAM overlay so fresh process skips Starlark and actions.
    assert!(first.status.success(), "{first_json}");
    assert_eq!(first_json["stats"]["checkpoint_written"], false);
    assert!(stop.status.success());
    assert_eq!(after_stop_json["stats"]["cold_start"], false);
    assert_eq!(after_stop_json["stats"]["starlark_build_evals"], 0);
    assert_eq!(after_stop_json["stats"]["actions_executed"], 0);
}

#[cfg(unix)]
#[test]
fn daemon_comment_edit_cquery_promote_then_real_edit_rebuilds_target() {
    // Arrange: two targets sharing defs.bzl in a warm daemon.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    write_file(
        &repo.join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "v1")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"
load(":defs.bzl", "gen")
gen(name = "t1")
gen(name = "t2")
"#,
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: build t1+t2, comment edit + build t1 (persisting t2 Suspect), cquery t2 (promoting in RAM), real edit + build t2.
    let (b1, j1) = run_weld_daemon(repo, &["build", "//:t1", "//:t2"]);
    write_file(
        &repo.join("defs.bzl"),
        r#"
# comment-only edit
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "v1")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    let (b2, j2) = run_weld_daemon(repo, &["build", "//:t1"]);
    let (cq, jq) = run_weld_daemon(repo, &["cquery", "//:t2"]);
    write_file(
        &repo.join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "v2")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    let (b3, j3) = run_weld_daemon(repo, &["build", "//:t2"]);
    let out_content = fs::read_to_string(first_materialized_path(&j3)).unwrap();

    // Assert: build t2 traversed through persisted-Suspect nodes, re-executed, and materialized v2.
    assert!(b1.status.success(), "{j1}");
    assert!(b2.status.success(), "{j2}");
    assert!(cq.status.success(), "{jq}");
    assert!(b3.status.success(), "{j3}");
    assert_eq!(out_content, "v2");
}

#[test]
fn build_out_existing_directory_fails_without_removing_contents() {
    // Arrange: a built single-file target and an existing destination directory containing a sentinel file.
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("WELD"), "repo(name = \"outdir\")\n");
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
def _gen_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    ctx.actions.write(out, "hello\n")
    return [DefaultInfo(default_output = out)]

gen = rule(impl = _gen_impl, attrs = {})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        "load(\":defs.bzl\", \"gen\")\ngen(name = \"b\")\n",
    );
    let dest_dir = dir.path().join("existing");
    fs::create_dir_all(&dest_dir).unwrap();
    let keep_file = dest_dir.join("keep.txt");
    write_file(&keep_file, "do-not-delete");

    // Act: invoke weld build --out pointing at the existing directory.
    let (res, json) = run_weld(
        dir.path(),
        &["build", "//:b", "--out", dest_dir.to_str().unwrap()],
    );

    // Assert: command fails explicitly and leaves the directory and its contents intact.
    assert!(!res.status.success(), "{json}");
    assert_eq!(fs::read_to_string(&keep_file).unwrap(), "do-not-delete");
}

#[cfg(unix)]
#[test]
fn build_hidden_tset_projection_stages_transitive_artifacts() {
    // Arrange: a rule attaching a transitive set projection exclusively via cmd_args.hidden().
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("WELD"), "repo(name = \"hiddentset\")\n");
    write_file(&dir.path().join("a.txt"), "alpha");
    write_file(&dir.path().join("b.txt"), "beta");
    write_file(
        &dir.path().join("defs.bzl"),
        r#"
DataSet = transitive_set(args_projections = {"files": lambda v: cmd_args(v)})

def _wrap_impl(ctx):
    out = ctx.actions.declare_output("out.txt")
    t_leaf = ctx.actions.tset(DataSet, value = ctx.attrs.leaf)
    t_root = ctx.actions.tset(DataSet, value = ctx.attrs.extra, children = [t_leaf])
    hidden_args = cmd_args().hidden(t_root.project_as_args("files"))
    cmd = cmd_args(["/bin/sh", "-c", "cat a.txt b.txt > \"$1\"", "--", out.as_output()])
    cmd.add(hidden_args)
    ctx.actions.run(cmd, category = "ConcatHidden")
    return [DefaultInfo(default_output = out)]

wrap = rule(impl = _wrap_impl, attrs = {"leaf": attrs.source(), "extra": attrs.source()})
"#,
    );
    write_file(
        &dir.path().join("BUILD"),
        "load(\":defs.bzl\", \"wrap\")\nwrap(name = \"cat\", leaf = \"a.txt\", extra = \"b.txt\")\n",
    );

    // Act: build the target whose action only receives a.txt and b.txt via hidden TSetProjection.
    let (res, json) = run_weld(dir.path(), &["build", "//:cat"]);

    // Assert: both transitive artifacts were staged into the sandbox and concatenated.
    assert!(res.status.success(), "{json}");
    let out_path = json["materialized"][0]["path"].as_str().unwrap();
    assert_eq!(fs::read_to_string(out_path).unwrap(), "alphabeta");
}

fn backdate_file_days(path: &Path, days: u64) {
    let target_time = SystemTime::now() - Duration::from_secs(days * 86_400);
    let orig_perms = fs::symlink_metadata(path).unwrap().permissions();
    if orig_perms.readonly() {
        let mut writable = orig_perms.clone();
        writable.set_readonly(false);
        fs::set_permissions(path, writable).unwrap();
    }
    #[cfg(unix)]
    {
        let mut mode = fs::symlink_metadata(path).unwrap().permissions();
        mode.set_mode(mode.mode() | 0o200);
        fs::set_permissions(path, mode).unwrap();
    }
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(target_time)
        .unwrap();
    fs::set_permissions(path, orig_perms).unwrap();
}

#[test]
fn clean_stale_days_reclaims_old_blobs_and_recovers_on_next_build() {
    // Arrange: build a target to populate CAS, then backdate its CAS blob by 20 days.
    let dir = create_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "hello\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "gen",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = [{fixture}, "copy", "--prefix", "OUT:", "$(location in.txt)", "$(OUT out.txt)"],
)
"#
        ),
    );
    let (build1, json1) = run_weld(repo, &["build", "//:gen"]);
    assert!(build1.status.success(), "{json1}");
    let blob_sha = json1["materialized"][0]["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    let blob_path = repo
        .join("weld-out/cas/sha256")
        .join(&blob_sha[..2])
        .join(&blob_sha);
    assert!(blob_path.is_file());
    backdate_file_days(&blob_path, 20);
    let gen_out = PathBuf::from(first_materialized_path(&json1));
    fs::remove_file(&gen_out).unwrap();

    // Act: run `weld clean --stale 14`, check blob removal, then rebuild the target.
    let (clean_res, clean_json) = run_weld(repo, &["clean", "--stale", "14"]);
    let existed_after_clean = blob_path.exists();
    let (build2, json2) = run_weld(repo, &["build", "//:gen"]);

    // Assert: old blob was reclaimed by clean --stale 14 and rebuilt cleanly on next build.
    assert!(clean_res.status.success(), "{clean_json}");
    assert!(
        clean_json["clean_report"]["entries_removed"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(!existed_after_clean);
    assert!(build2.status.success(), "{json2}");
    assert!(blob_path.is_file());
    assert!(gen_out.is_file());
    assert_eq!(fs::read_to_string(&gen_out).unwrap(), "OUT:hello\n");
}

#[test]
fn clean_stale_zero_reclaims_unreferenced_only_keeping_live_graph_blobs() {
    // Arrange: build a target to record a live blob, plus inject an unreferenced CAS blob and old tmp file.
    let dir = create_weld_repo();
    let repo = dir.path();
    let fixture = fixture_arg();
    write_file(&repo.join("in.txt"), "live\n");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "gen",
    srcs = ["in.txt"],
    outs = ["out.txt"],
    cmd = [{fixture}, "copy", "--prefix", "OUT:", "$(location in.txt)", "$(OUT out.txt)"],
)
"#
        ),
    );
    let (build_res, build_json) = run_weld(repo, &["build", "//:gen"]);
    assert!(build_res.status.success(), "{build_json}");
    let live_sha = build_json["materialized"][0]["sha256"].as_str().unwrap();
    let live_blob = repo
        .join("weld-out/cas/sha256")
        .join(&live_sha[..2])
        .join(live_sha);
    let orphan_sha = "f".repeat(64);
    let orphan_dir = repo.join("weld-out/cas/sha256/ff");
    fs::create_dir_all(&orphan_dir).unwrap();
    let orphan_blob = orphan_dir.join(&orphan_sha);
    fs::write(&orphan_blob, b"orphan").unwrap();
    let old_tmp = repo.join("weld-out/cas/tmp/stale-tmp");
    fs::write(&old_tmp, b"stale").unwrap();
    backdate_file_days(&old_tmp, 1);

    // Act: run `weld clean --stale 0`.
    let (clean_res, clean_json) = run_weld(repo, &["clean", "--stale", "0"]);

    // Assert: unreferenced blob and old tmp file are removed while live graph blob survives.
    assert!(clean_res.status.success(), "{clean_json}");
    assert!(
        clean_json["clean_report"]["entries_removed"]
            .as_u64()
            .unwrap()
            >= 2
    );
    assert!(live_blob.is_file());
    assert!(!orphan_blob.exists());
    assert!(!old_tmp.exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spawn_watch_weld(repo: &Path, args: &[&str]) -> Child {
    Command::new(weld_bin())
        .arg("--repo")
        .arg(repo)
        .args(args)
        .env("WELD_CONFIG", "")
        .env_remove("WELD_NO_DAEMON")
        .env("WELD_DAEMON_IDLE_SECS", "30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn weld --watch")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn send_sigint(pid: u32) {
    let status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .expect("send SIGINT");
    assert!(status.success(), "kill -INT {pid} failed");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spawn_line_reader<R: io::Read + Send + 'static>(reader: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_file_pred(
    path: &Path,
    timeout: Duration,
    mut pred: impl FnMut(&str) -> bool,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let content = fs::read_to_string(path).unwrap_or_default();
        if pred(&content) {
            return content;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for predicate on {} (content: {content:?})",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn daemon_build_watch_rebuilds_on_source_edit_skips_unrelated_and_exits_on_sigint() {
    // Arrange: git repo with a genrule depending on a.txt and an unrelated file.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    let fixture = fixture_arg();
    write_file(&repo.join("a.txt"), "v1");
    write_file(&repo.join("unrelated.md"), "u1");
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"genrule(
    name = "out",
    srcs = ["a.txt"],
    outs = ["out.txt"],
    cmd = [{fixture}, "copy", "$(location a.txt)", "$(OUT out.txt)"],
)
"#
        ),
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: start build --watch --show-outputs, edit unrelated file, edit a.txt, then send SIGINT.
    let mut child = spawn_watch_weld(repo, &["build", "--watch", "--show-outputs", "//:out"]);
    let stdout_rx = spawn_line_reader(child.stdout.take().unwrap());
    let stderr_rx = spawn_line_reader(child.stderr.take().unwrap());
    let out_line = stdout_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("initial output path");
    let out_path = PathBuf::from(out_line.split_whitespace().nth(1).unwrap());
    let first_line = stderr_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("initial build summary");
    write_file(&repo.join("unrelated.md"), "u2");
    let unexpected = stderr_rx.recv_timeout(Duration::from_millis(500));
    write_file(&repo.join("a.txt"), "v2");
    let second_line = stderr_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("rebuilt summary");
    let out_content = wait_for_file_pred(&out_path, Duration::from_secs(5), |text| {
        text.trim() == "v2"
    });
    send_sigint(child.id());
    let exit_status = child.wait().expect("wait watch exit");

    // Assert: unrelated edit prints nothing, source edit rebuilds out.txt, SIGINT exits 130.
    assert!(first_line.contains("ok: build 1 target"), "{first_line}");
    assert!(
        unexpected.is_err(),
        "unexpected noop output: {unexpected:?}"
    );
    assert!(second_line.contains("ok: build 1 target"), "{second_line}");
    assert_eq!(out_content.trim(), "v2");
    assert_eq!(exit_status.code(), Some(130));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn daemon_run_watch_restarts_process_on_change_and_keeps_running_on_unrelated_edit() {
    // Arrange: git repo with a runnable target built from tag.txt plus an unrelated file.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    let log_path = repo.join("events.log");
    write_file(&repo.join("tag.txt"), "v1");
    write_file(&repo.join("unrelated.md"), "u1");
    write_file(
        &repo.join("server_tmpl"),
        r#"#!/bin/sh
LOG="$1"
TAG="__TAG__"
printf 'start:%s:%s\n' "$TAG" "$$" >> "$LOG"
trap 'printf "stop:%s:%s\n" "$TAG" "$$" >> "$LOG"; exit 0' TERM INT
while :; do
    sleep 0.05
done
"#,
    );
    write_file(
        &repo.join("defs.bzl"),
        r#"def _server_impl(ctx):
    out = ctx.actions.declare_output("server_bin")
    cmd = cmd_args([
        "/bin/sh",
        "-c",
        "TAG=$(cat \"$1\"); sed \"s/__TAG__/$TAG/g\" \"$2\" > \"$3\" && chmod +x \"$3\"",
        "--",
        ctx.attrs.tag,
        ctx.attrs.tmpl,
        out.as_output(),
    ])
    ctx.actions.run(cmd, category = "GenServer")
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

server = rule(impl = _server_impl, attrs = {"tag": attrs.source(), "tmpl": attrs.source()})
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"load(":defs.bzl", "server")
server(name = "server", tag = "tag.txt", tmpl = "server_tmpl")
"#,
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: launch run --watch, edit unrelated file, edit tag.txt, then interrupt.
    let log_arg = log_path.to_string_lossy().to_string();
    let mut child = spawn_watch_weld(repo, &["run", "--watch", "//:server", "--", &log_arg]);
    let after_start = wait_for_file_pred(&log_path, Duration::from_secs(10), |text| {
        text.lines().any(|line| line.starts_with("start:v1:"))
    });
    let pid1 = after_start
        .lines()
        .find_map(|line| line.strip_prefix("start:v1:"))
        .unwrap()
        .to_string();
    write_file(&repo.join("unrelated.md"), "u2");
    thread::sleep(Duration::from_millis(500));
    let after_unrelated = fs::read_to_string(&log_path).unwrap();
    write_file(&repo.join("tag.txt"), "v2");
    let after_rebuild = wait_for_file_pred(&log_path, Duration::from_secs(10), |text| {
        text.contains(&format!("stop:v1:{pid1}"))
            && text.lines().any(|line| line.starts_with("start:v2:"))
    });
    let pid2 = after_rebuild
        .lines()
        .find_map(|line| line.strip_prefix("start:v2:"))
        .unwrap()
        .to_string();
    send_sigint(child.id());
    let exit_status = child.wait().expect("wait watch exit");
    let final_log = wait_for_file_pred(&log_path, Duration::from_secs(5), |text| {
        text.contains(&format!("stop:v2:{pid2}"))
    });

    // Assert: unrelated edit keeps v1 running, tag edit stops v1 and starts v2, SIGINT stops v2.
    assert_eq!(after_unrelated.lines().count(), 1, "{after_unrelated}");
    assert_ne!(pid1, pid2);
    assert!(
        final_log.contains(&format!("stop:v1:{pid1}")),
        "{final_log}"
    );
    assert!(
        final_log.contains(&format!("stop:v2:{pid2}")),
        "{final_log}"
    );
    assert_eq!(exit_status.code(), Some(130));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn daemon_run_watch_notify_streams_json_lines_to_persistent_worker_stdin() {
    // Arrange: git repo with a RunInfo(watch_notify = True) worker depending on data.txt.
    let dir = create_weld_repo();
    let repo = dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    let log_path = repo.join("worker.log");
    write_file(&repo.join("data.txt"), "v1");
    write_file(&repo.join("unrelated.md"), "u1");
    write_exec_script(
        &repo.join("worker_bin"),
        r#"#!/bin/sh
OUT="$1"
LOG="$2"
printf 'pid=%s watch=%s out=%s\n' "$$" "$WELD_WATCH" "$OUT" >> "$LOG"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$LOG"
done
printf 'eof\n' >> "$LOG"
"#,
    );
    write_file(
        &repo.join("defs.bzl"),
        r#"def _worker_impl(ctx):
    out = ctx.actions.declare_output("data.out")
    cmd = cmd_args([
        "/bin/sh",
        "-c",
        "grep -q FAIL \"$1\" && exit 1; cat \"$1\" > \"$2\"",
        "--",
        ctx.attrs.data,
        out.as_output(),
    ])
    ctx.actions.run(cmd, category = "BuildData")
    return [
        DefaultInfo(default_output = out),
        RunInfo(args = cmd_args([ctx.attrs.worker, out]), watch_notify = True),
    ]

worker = rule(impl = _worker_impl, attrs = {"worker": attrs.source(), "data": attrs.source()})
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"load(":defs.bzl", "worker")
worker(name = "worker", worker = "worker_bin", data = "data.txt")
"#,
    );
    init_git_repo(repo);
    git_commit_all(repo, "init");

    // Act: launch persistent worker, edit unrelated file, trigger rebuild, trigger build failure, then SIGINT.
    let log_arg = log_path.to_string_lossy().to_string();
    let mut child = spawn_watch_weld(repo, &["run", "--watch", "//:worker", "--", &log_arg]);
    let after_start = wait_for_file_pred(&log_path, Duration::from_secs(10), |text| {
        text.lines().any(|line| line.starts_with("pid="))
    });
    write_file(&repo.join("unrelated.md"), "u2");
    thread::sleep(Duration::from_millis(500));
    let after_unrelated = fs::read_to_string(&log_path).unwrap();
    write_file(&repo.join("data.txt"), "v2");
    let after_rebuild = wait_for_file_pred(&log_path, Duration::from_secs(10), |text| {
        text.contains("\"event\":\"rebuilt\"")
    });
    write_file(&repo.join("data.txt"), "FAIL");
    let after_fail = wait_for_file_pred(&log_path, Duration::from_secs(10), |text| {
        text.contains("\"event\":\"build_failed\"")
    });
    send_sigint(child.id());
    let exit_status = child.wait().expect("wait watch exit");
    let final_log = wait_for_file_pred(&log_path, Duration::from_secs(5), |text| {
        text.lines().any(|line| line == "eof")
    });

    // Assert: single worker stays alive with WELD_WATCH=1, receives rebuilt and build_failed JSON lines, then EOF.
    assert!(after_start.contains("watch=1"), "{after_start}");
    assert_eq!(after_unrelated.lines().count(), 1, "{after_unrelated}");
    let rebuilt_line = after_rebuild
        .lines()
        .find(|line| line.contains("\"event\":\"rebuilt\""))
        .unwrap();
    let rebuilt_json: Value = serde_json::from_str(rebuilt_line).unwrap();
    assert_eq!(rebuilt_json["ok"], true);
    assert_eq!(rebuilt_json["target"], "//:worker");
    assert!(!rebuilt_json["outputs"].as_array().unwrap().is_empty());
    let failed_line = after_fail
        .lines()
        .find(|line| line.contains("\"event\":\"build_failed\""))
        .unwrap();
    let failed_json: Value = serde_json::from_str(failed_line).unwrap();
    assert_eq!(failed_json["ok"], false);
    assert!(!failed_json["error"].as_str().unwrap().is_empty());
    assert_eq!(
        final_log
            .lines()
            .filter(|line| line.starts_with("pid="))
            .count(),
        1,
        "{final_log}"
    );
    assert_eq!(exit_status.code(), Some(130));
}

#[cfg(target_os = "linux")]
fn kernel_has_landlock() -> bool {
    fs::read_to_string("/sys/kernel/security/lsm")
        .is_ok_and(|lsm| lsm.split(',').any(|entry| entry.trim() == "landlock"))
}

#[cfg(target_os = "linux")]
fn run_weld_with_home(repo: &Path, home: &Path, args: &[&str]) -> (Output, Value) {
    let (subcommand, rest) = args.split_first().expect("non-empty weld args");
    let output = Command::new(weld_bin())
        .arg(subcommand)
        .arg("--repo")
        .arg(repo)
        .arg("--json")
        .env("HOME", home)
        .env("WELD_CONFIG", "")
        .env("WELD_NO_DAEMON", "1")
        .args(rest)
        .output()
        .expect("spawn weld");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, json)
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_action_blocks_repo_root_and_home_reads_on_linux() {
    // Arrange: create undeclared files in the repo root and an isolated fake HOME directory.
    if !kernel_has_landlock() {
        return;
    }
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let fake_home = tempdir().unwrap();
    let repo_secret = repo.join("secret.txt");
    let home_secret = fake_home.path().join("secret.txt");
    write_file(&repo_secret, "repo-secret");
    write_file(&home_secret, "home-secret");
    let repo_cmd =
        serde_json::to_string(&format!("cat '{}' > \"$1\"", repo_secret.display())).unwrap();
    let home_cmd =
        serde_json::to_string(&format!("cat '{}' > \"$1\"", home_secret.display())).unwrap();
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
genrule(
    name = "read_repo",
    outs = ["repo.out"],
    cmd = ["/bin/sh", "-c", {repo_cmd}, "--", "$(OUT repo.out)"],
)
genrule(
    name = "read_home",
    outs = ["home.out"],
    cmd = ["/bin/sh", "-c", {home_cmd}, "--", "$(OUT home.out)"],
)
"#
        ),
    );
    git_commit_all(repo, "landlock-blocks");

    // Act: build both targets under default --sandbox=auto with HOME pointed at fake_home.
    let (repo_res, repo_json) =
        run_weld_with_home(repo, fake_home.path(), &["build", "//:read_repo"]);
    let (home_res, home_json) =
        run_weld_with_home(repo, fake_home.path(), &["build", "//:read_home"]);

    // Assert: Landlock rejects both undeclared reads with Permission denied.
    assert!(!repo_res.status.success(), "{repo_json}");
    assert!(
        repo_json.to_string().contains("Permission denied"),
        "{repo_json}"
    );
    assert!(!home_res.status.success(), "{home_json}");
    assert!(
        home_json.to_string().contains("Permission denied"),
        "{home_json}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_action_allows_staged_trees_exec_root_tmp_and_declared_host_tools() {
    // Arrange: build a directory output consumed via tree symlink alongside an external bin/lib tool.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let host_dir = tempdir().unwrap();
    let tool_bin = host_dir.path().join("bin/helper");
    let tool_lib = host_dir.path().join("lib/msg.txt");
    write_file(&tool_lib, "from-lib");
    write_exec_script(
        &tool_bin,
        r#"#!/bin/sh
set -eu
script_dir=$(dirname "$0")
echo tmp-ok > "$TMPDIR/scratch"
mkdir -p stage_a stage_b
echo mv-ok > stage_a/item
mv stage_a/item stage_b/item
echo ignored > /dev/null
printf '%s|%s|%s|%s' "$(cat "$1/entry.txt")" "$(cat "$script_dir/../lib/msg.txt")" "$(cat "$TMPDIR/scratch")" "$(cat stage_b/item)" > "$2"
"#,
    );
    let tool_str = serde_json::to_string(tool_bin.to_str().unwrap()).unwrap();
    write_file(
        &repo.join("defs.bzl"),
        r#"
def _make_dir_impl(ctx):
    out = ctx.actions.declare_output("bundle", dir = True)
    ctx.actions.run(
        ["/bin/sh", "-c", "mkdir -p \"$1\" && printf from-tree > \"$1/entry.txt\"", "--", out.as_output()],
        category = "MakeDir",
    )
    return [DefaultInfo(default_output = out)]

make_dir = rule(impl = _make_dir_impl, attrs = {})
"#,
    );
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"
load(":defs.bzl", "make_dir")
make_dir(name = "bundle")
genrule(
    name = "consume",
    deps = [":bundle"],
    outs = ["out.txt"],
    cmd = [{tool_str}, "$(location :bundle)", "$(OUT out.txt)"],
)
"#
        ),
    );
    git_commit_all(repo, "landlock-allows");

    // Act: build the downstream consumer under default --sandbox=auto.
    let (res, json) = run_weld(repo, &["build", "//:consume"]);

    // Assert: staged tree symlink, host tool sibling lib, TMPDIR, /dev/null, and rename all work.
    assert!(res.status.success(), "{json}");
    let out_path = json["materialized"][0]["path"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(out_path).unwrap(),
        "from-tree|from-lib|tmp-ok|mv-ok"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_off_allows_unsandboxed_action_execution() {
    // Arrange: create an undeclared file in the repo root and separate genrules so action cache never masks sandbox mode.
    if !kernel_has_landlock() {
        return;
    }
    let dir = create_git_weld_repo();
    let repo = dir.path();
    let repo_secret = repo.join("secret.txt");
    write_file(&repo_secret, "repo-secret");
    let make_rule = |name: &str, out: &str| {
        let cmd =
            serde_json::to_string(&format!("cat '{}' > \"$1\"", repo_secret.display())).unwrap();
        format!(
            r#"
genrule(
    name = "{name}",
    outs = ["{out}"],
    cmd = ["/bin/sh", "-c", {cmd}, "--", "$(OUT {out})"],
)
"#
        )
    };
    write_file(
        &repo.join("BUILD"),
        &format!(
            "{}{}{}{}",
            make_rule("cli_off", "cli_off.out"),
            make_rule("manifest_off", "manifest_off.out"),
            make_rule("local_off", "local_off.out"),
            make_rule("cli_auto_override", "cli_auto.out"),
        ),
    );
    git_commit_all(repo, "sandbox-off");

    // Act: exercise --sandbox=off, WELD sandbox(mode = "off"), .weld.local override, and --sandbox=auto override.
    let (cli_off_res, cli_off_json) = run_weld(repo, &["build", "--sandbox=off", "//:cli_off"]);
    write_file(
        &repo.join("WELD"),
        "repo(name = \"sboff\")\nsandbox(mode = \"off\")\n",
    );
    let (cfg_off_res, cfg_off_json) = run_weld(repo, &["build", "//:manifest_off"]);
    let (cli_auto_res, cli_auto_json) =
        run_weld(repo, &["build", "--sandbox=auto", "//:cli_auto_override"]);
    write_file(
        &repo.join("WELD"),
        "repo(name = \"sboff\")\nsandbox(mode = \"auto\")\n",
    );
    write_file(&repo.join(".weld.local"), "sandbox(mode = \"off\")\n");
    let (local_off_res, local_off_json) = run_weld(repo, &["build", "//:local_off"]);

    // Assert: CLI/WELD/.weld.local off modes allow the read while --sandbox=auto overrides manifest off.
    assert!(cli_off_res.status.success(), "{cli_off_json}");
    let out_path = cli_off_json["materialized"][0]["path"].as_str().unwrap();
    assert_eq!(fs::read_to_string(out_path).unwrap(), "repo-secret");
    assert!(cfg_off_res.status.success(), "{cfg_off_json}");
    assert!(local_off_res.status.success(), "{local_off_json}");
    assert!(!cli_auto_res.status.success(), "{cli_auto_json}");
    assert!(
        cli_auto_json.to_string().contains("Permission denied"),
        "{cli_auto_json}"
    );
}

fn run_weld_install(
    repo: Option<&Path>,
    install_dir: &Path,
    cache_dir: &Path,
    args: &[&str],
) -> (Output, Value) {
    let (subcommand, rest) = args.split_first().expect("non-empty weld args");
    let mut cmd = Command::new(weld_bin());
    cmd.arg(subcommand).arg("--json");
    if let Some(root) = repo {
        cmd.arg("--repo").arg(root);
    }
    let output = cmd
        .env("WELD_CONFIG", "")
        .env("WELD_NO_DAEMON", "1")
        .env("WELD_INSTALL_DIR", install_dir)
        .env("WELD_CACHE_DIR", cache_dir)
        .args(rest)
        .output()
        .expect("spawn weld");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, json)
}

fn write_sh_tool_rule(repo: &Path) {
    write_file(
        &repo.join("defs.bzl"),
        r#"def _sh_tool_impl(ctx):
    out = ctx.actions.declare_output(ctx.attrs.name)
    ctx.actions.run(
        ["/bin/sh", "-c", "printf '#!/bin/sh\necho %s \"$@\"\n' \"$(cat \"$1\")\" > \"$2\" && chmod +x \"$2\"", "--", ctx.attrs.ver, out.as_output()],
        category = "GenTool",
    )
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

sh_tool = rule(impl = _sh_tool_impl, attrs = {"ver": attrs.source()})
"#,
    );
}

#[cfg(unix)]
#[test]
fn install_single_file_binary_survives_weld_clean_and_repo_deletion() {
    // Arrange: build a repo containing a single-file executable rule.
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(&repo.join("ver.txt"), "solo-v1");
    write_sh_tool_rule(repo);
    write_file(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"sh_tool\")\nsh_tool(name = \"solo\", ver = \"ver.txt\")\n",
    );

    // Act: install //:solo, run weld clean, delete the repo, and execute the installed binary.
    let (res, json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &["install", "//:solo", "--bin-dir", bin_dir.to_str().unwrap()],
    );
    let (clean_res, clean_json) =
        run_weld_install(Some(repo), &install_dir, &cache_dir, &["clean"]);
    drop(repo_dir);
    let installed_bin = bin_dir.join("solo");
    let run_out = Command::new(&installed_bin)
        .arg("hello")
        .current_dir(env_dir.path())
        .output()
        .expect("run installed solo");

    // Assert: Mode A copy works independently of weld-out and the source repository.
    assert!(res.status.success(), "{json}");
    assert!(clean_res.status.success(), "{clean_json}");
    assert_eq!(json["install_report"]["installs"][0]["kind"], "file");
    assert!(run_out.status.success(), "{run_out:?}");
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout).trim(),
        "solo-v1 hello"
    );
}

#[cfg(unix)]
#[test]
fn install_multi_file_bundle_with_fixed_args_hidden_data_and_ext_repo_survives_repo_deletion() {
    // Arrange: root repo and external repo with a tool using fixed args, root data, hidden data, and @ext source.
    let ext_dir = create_weld_repo();
    write_file(&ext_dir.path().join("ext.txt"), "from-ext");
    write_file(
        &ext_dir.path().join("BUILD"),
        "export_file(name = \"ext_data\", src = \"ext.txt\", visibility = [\"PUBLIC\"])\n",
    );
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(
        &repo.join("WELD"),
        &format!(
            "repo(name = \"app\")\nlocal_dep(\"ext\", \"{}\")\n",
            ext_dir.path().to_string_lossy().replace('\\', "\\\\")
        ),
    );
    write_file(&repo.join("data.txt"), "from-root");
    write_file(&repo.join("hidden.txt"), "from-hidden");
    write_file(
        &repo.join("tool.sh"),
        "#!/bin/sh\nFLAG=\"$1\"\nDATA=\"$2\"\nEXT=\"$3\"\nshift 3\nHIDDEN=\"$(dirname \"$DATA\")/hidden.txt\"\nprintf '%s|%s|%s|%s|%s\\n' \"$FLAG\" \"$(cat \"$DATA\")\" \"$(cat \"$EXT\")\" \"$(cat \"$HIDDEN\")\" \"$*\"\n",
    );
    let mut perms = fs::metadata(repo.join("tool.sh")).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(repo.join("tool.sh"), perms).unwrap();
    write_file(
        &repo.join("defs.bzl"),
        r#"def _bundle_impl(ctx):
    args = cmd_args(
        ctx.attrs.script,
        "--mode=bundle",
        ctx.attrs.data,
        ctx.attrs.ext_data,
        hidden = [ctx.attrs.hidden_file],
    )
    return [DefaultInfo(default_output = ctx.attrs.script), RunInfo(args = args)]

bundle_tool = rule(
    impl = _bundle_impl,
    attrs = {
        "script": attrs.source(),
        "data": attrs.source(),
        "ext_data": attrs.source(),
        "hidden_file": attrs.source(),
    },
)
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"load(":defs.bzl", "bundle_tool")
bundle_tool(
    name = "bundler",
    script = "tool.sh",
    data = "data.txt",
    ext_data = "@ext//:ext_data",
    hidden_file = "hidden.txt",
)
"#,
    );

    // Act: install the bundle, delete both repos, and execute the launcher from a clean cwd.
    let (res, json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &[
            "install",
            "//:bundler",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ],
    );
    assert!(res.status.success(), "{json}");
    drop(repo_dir);
    drop(ext_dir);
    let run_out = Command::new(bin_dir.join("bundler"))
        .arg("extra-arg")
        .current_dir(env_dir.path())
        .output()
        .expect("run installed bundler");

    // Assert: launcher runs self-contained with fixed args, hidden data, external source, and forwarded args.
    assert_eq!(json["install_report"]["installs"][0]["kind"], "bundle");
    assert!(run_out.status.success(), "{run_out:?}");
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout).trim(),
        "--mode=bundle|from-root|from-ext|from-hidden|extra-arg"
    );
}

#[cfg(unix)]
#[test]
fn install_target_without_run_info_or_failing_validation_preserves_previous_install() {
    // Arrange: repo with a valid runnable tool, a non-runnable file target, and a failing-validation tool.
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(&repo.join("ver.txt"), "good-v1");
    write_file(&repo.join("plain.txt"), "not runnable");
    write_file(
        &repo.join("defs.bzl"),
        r#"def _tool_impl(ctx):
    out = ctx.actions.declare_output(ctx.attrs.name)
    ctx.actions.run(
        ["/bin/sh", "-c", "printf '#!/bin/sh\necho %s\n' \"$(cat \"$1\")\" > \"$2\" && chmod +x \"$2\"", "--", ctx.attrs.ver, out.as_output()],
        category = "GenTool",
    )
    providers = [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]
    if ctx.attrs.fail_val:
        val = ctx.actions.declare_output("val.txt")
        ctx.actions.run(["/bin/sh", "-c", "echo bad >&2; exit 1", "--", val.as_output()], category = "Val")
        providers.append(ValidationInfo(validations = [ValidationSpec(name = "check", validation_result = val)]))
    return providers

tool = rule(
    impl = _tool_impl,
    attrs = {"ver": attrs.source(), "fail_val": attrs.bool(default = False)},
)
"#,
    );
    write_file(
        &repo.join("BUILD"),
        r#"load(":defs.bzl", "tool")
tool(name = "app", ver = "ver.txt")
tool(name = "bad_val", ver = "ver.txt", fail_val = True)
export_file(name = "plain", src = "plain.txt")
"#,
    );

    // Act: install //:app, then attempt to overwrite with non-runnable and failing-validation targets.
    let (ok_res, ok_json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &["install", "//:app", "--bin-dir", bin_dir.to_str().unwrap()],
    );
    let (no_run_res, no_run_json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &[
            "install",
            "//:plain",
            "--name",
            "app",
            "--force",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ],
    );
    let (bad_val_res, bad_val_json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &[
            "install",
            "//:bad_val",
            "--name",
            "app",
            "--force",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ],
    );
    let run_out = Command::new(bin_dir.join("app")).output().unwrap();

    // Assert: both invalid installs fail and leave the previous good installation intact.
    assert!(ok_res.status.success(), "{ok_json}");
    assert!(!no_run_res.status.success(), "{no_run_json}");
    assert!(!bad_val_res.status.success(), "{bad_val_json}");
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "good-v1");
}

#[cfg(unix)]
#[test]
fn install_name_override_list_json_and_uninstall_roundtrip() {
    // Arrange: repo with a runnable tool target.
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(&repo.join("ver.txt"), "named-v1");
    write_sh_tool_rule(repo);
    write_file(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"sh_tool\")\nsh_tool(name = \"orig\", ver = \"ver.txt\")\n",
    );

    // Act: install with --name, list in --json mode, uninstall, and list again.
    let (inst_res, inst_json) = run_weld_install(
        Some(repo),
        &install_dir,
        &cache_dir,
        &[
            "install",
            "//:orig",
            "--name",
            "custom-cli",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ],
    );
    let exists_after_install = bin_dir.join("custom-cli").exists();
    let (list_res, list_json) =
        run_weld_install(None, &install_dir, &cache_dir, &["install", "--list"]);
    let (uninst_res, uninst_json) =
        run_weld_install(None, &install_dir, &cache_dir, &["uninstall", "custom-cli"]);
    let (list_after_res, list_after_json) =
        run_weld_install(None, &install_dir, &cache_dir, &["install", "--list"]);

    // Assert: list reflects install and uninstall removes the binary and manifest entry.
    assert!(inst_res.status.success(), "{inst_json}");
    assert!(exists_after_install);
    assert!(list_res.status.success(), "{list_json}");
    assert_eq!(
        list_json["install_report"]["installs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        list_json["install_report"]["installs"][0]["name"],
        "custom-cli"
    );
    assert!(uninst_res.status.success(), "{uninst_json}");
    assert_eq!(uninst_json["install_report"]["removed"], "custom-cli");
    assert!(!bin_dir.join("custom-cli").exists());
    assert!(list_after_res.status.success(), "{list_after_json}");
    assert_eq!(
        list_after_json["install_report"]["installs"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[cfg(unix)]
#[test]
fn install_from_git_url_rev_and_subdir_leaves_checkout_clean() {
    // Arrange: git repo containing a weld repo under tools/ tagged v1.0, followed by a v2 commit on main.
    let remote_dir = tempdir().unwrap();
    let remote = remote_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    init_git_repo(remote);
    write_file(&remote.join("tools/WELD"), "repo(name = \"tools\")\n");
    write_file(&remote.join("tools/ver.txt"), "git-v1");
    write_sh_tool_rule(&remote.join("tools"));
    write_file(
        &remote.join("tools/BUILD"),
        "load(\":defs.bzl\", \"sh_tool\")\nsh_tool(name = \"greeter\", ver = \"ver.txt\")\n",
    );
    git_commit_all(remote, "v1");
    let v1_sha = String::from_utf8(
        Command::new("git")
            .args(["-C", remote.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git_cmd(remote, &["tag", "-a", "v1.0", "-m", "release v1.0"]);
    write_file(&remote.join("tools/ver.txt"), "git-v2");
    git_commit_all(remote, "v2");

    // Act: install v1.0 from the tools subdir without any local repo context.
    let (res, json) = run_weld_install(
        None,
        &install_dir,
        &cache_dir,
        &[
            "install",
            "--git",
            remote.to_str().unwrap(),
            "--rev",
            "v1.0",
            "--subdir",
            "tools",
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "//:greeter",
        ],
    );
    let run_out = Command::new(bin_dir.join("greeter")).output().unwrap();
    let checkout_out_dir = cache_dir
        .join("checkouts")
        .join(&v1_sha)
        .join("tools")
        .join("weld-out");

    // Assert: v1.0 was installed cleanly and the immutable checkout has no weld-out directory.
    assert!(res.status.success(), "{json}");
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "git-v1");
    assert_eq!(
        json["install_report"]["installs"][0]["source"]["kind"],
        "git"
    );
    assert_eq!(
        json["install_report"]["installs"][0]["source"]["rev"],
        v1_sha
    );
    assert_eq!(
        json["install_report"]["installs"][0]["source"]["subdir"],
        "tools"
    );
    assert!(!checkout_out_dir.exists());
}

#[cfg(unix)]
#[test]
fn install_path_hint_emitted_only_when_bin_dir_missing_from_path() {
    // Arrange: repo with a simple runnable tool.
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let env_dir = tempdir().unwrap();
    let install_dir = env_dir.path().join("installs");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(&repo.join("ver.txt"), "hint-v1");
    write_sh_tool_rule(repo);
    write_file(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"sh_tool\")\nsh_tool(name = \"hinter\", ver = \"ver.txt\")\n",
    );
    let run_with_path = |path_env: &str, extra: &[&str]| {
        Command::new(weld_bin())
            .args(["install", "--repo"])
            .arg(repo)
            .args(["//:hinter", "--bin-dir"])
            .arg(&bin_dir)
            .args(extra)
            .env("WELD_CONFIG", "")
            .env("WELD_NO_DAEMON", "1")
            .env("WELD_INSTALL_DIR", &install_dir)
            .env("WELD_CACHE_DIR", &cache_dir)
            .env("PATH", path_env)
            .output()
            .expect("spawn weld install")
    };
    let with_bin = format!("{}:/usr/bin:/bin", bin_dir.display());

    // Act: run with PATH missing bin_dir, PATH including bin_dir, --json, and --ui quiet.
    let missing = run_with_path("/usr/bin:/bin", &["--ui", "agent"]);
    let present = run_with_path(&with_bin, &["--ui", "agent"]);
    let json_mode = run_with_path("/usr/bin:/bin", &["--json"]);
    let quiet_mode = run_with_path("/usr/bin:/bin", &["--ui", "quiet"]);

    // Assert: PATH hint appears only when bin_dir is absent and output mode is neither json nor quiet.
    assert!(missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("is not on PATH"));
    assert!(present.status.success());
    assert!(!String::from_utf8_lossy(&present.stderr).contains("is not on PATH"));
    assert!(json_mode.status.success());
    assert!(!String::from_utf8_lossy(&json_mode.stderr).contains("is not on PATH"));
    assert!(quiet_mode.status.success());
    assert!(!String::from_utf8_lossy(&quiet_mode.stderr).contains("is not on PATH"));
}

#[cfg(unix)]
#[test]
fn install_local_via_daemon_respects_xdg_data_home_and_rebuilds_incrementally() {
    // Arrange: git repo run via daemon with isolated XDG_DATA_HOME and no WELD_INSTALL_DIR.
    let repo_dir = create_git_weld_repo();
    let repo = repo_dir.path();
    let _guard = DaemonGuard(repo.to_path_buf());
    let env_dir = tempdir().unwrap();
    let xdg_data = env_dir.path().join("xdg-data");
    let cache_dir = env_dir.path().join("cache");
    let bin_dir = env_dir.path().join("bin");
    write_file(&repo.join("ver.txt"), "daemon-v1");
    write_sh_tool_rule(repo);
    write_file(
        &repo.join("BUILD"),
        "load(\":defs.bzl\", \"sh_tool\")\nsh_tool(name = \"dtool\", ver = \"ver.txt\")\n",
    );
    git_commit_all(repo, "init");
    let run_daemon_install = || {
        let output = Command::new(weld_bin())
            .args(["install", "--repo"])
            .arg(repo)
            .args(["--json", "//:dtool", "--bin-dir"])
            .arg(&bin_dir)
            .env_remove("WELD_INSTALL_DIR")
            .env_remove("WELD_NO_DAEMON")
            .env("WELD_CONFIG", "")
            .env("XDG_DATA_HOME", &xdg_data)
            .env("WELD_CACHE_DIR", &cache_dir)
            .output()
            .expect("spawn weld install via daemon");
        let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, json)
    };

    // Act: install twice unchanged, then edit ver.txt and reinstall via daemon.
    let (r1, j1) = run_daemon_install();
    let (r2, j2) = run_daemon_install();
    write_file(&repo.join("ver.txt"), "daemon-v2");
    let (r3, j3) = run_daemon_install();
    let out_v2 = Command::new(bin_dir.join("dtool")).output().unwrap();
    let manifest_path = xdg_data.join("weld").join("installs").join("manifest.json");

    // Assert: manifest lands under XDG_DATA_HOME, second install skips actions, and edit triggers incremental rebuild.
    assert!(r1.status.success(), "{j1}");
    assert_eq!(j1["install_report"]["upgraded"], false);
    assert!(manifest_path.is_file());
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["install_report"]["upgraded"], true);
    assert_eq!(j2["stats"]["actions_executed"], 0);
    assert!(r3.status.success(), "{j3}");
    assert_eq!(j3["stats"]["actions_executed"], 1);
    assert_eq!(String::from_utf8_lossy(&out_v2.stdout).trim(), "daemon-v2");
}

#[test]
fn lock_pins_branch_dep_and_update_refreshes_lockfile_reproducibly() {
    // Arrange: a branch-tracked remote git dependency locked at v1, then advanced to v2.
    let remote_dir = tempdir().unwrap();
    let remote = remote_dir.path();
    init_git_repo(remote);
    write_file(&remote.join("WELD"), "repo(name = \"lib\")\n");
    write_file(&remote.join("msg.txt"), "v1");
    write_file(
        &remote.join("BUILD"),
        "export_file(name = \"msg\", src = \"msg.txt\", visibility = [\"PUBLIC\"])\n",
    );
    git_commit_all(remote, "v1");
    let v1_sha = String::from_utf8(
        Command::new("git")
            .args(["-C", remote.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let repo_dir = create_weld_repo();
    let repo = repo_dir.path();
    let cache_dir = tempdir().unwrap();
    let fixture = fixture_arg();
    write_file(
        &repo.join("WELD"),
        &format!(
            "repo(name = \"app\")\ngit_dep(\"lib\", \"{}\", branch = \"main\")\n",
            remote.to_string_lossy().replace('\\', "/")
        ),
    );
    write_file(
        &repo.join("BUILD"),
        &format!(
            r#"genrule(name = "app", srcs = ["@lib//:msg"], outs = ["out.txt"], cmd = [{fixture}, "copy", "$(location @lib//:msg)", "$(OUT out.txt)"])"#
        ),
    );
    let run_with_cache = |args: &[&str]| {
        let output = Command::new(weld_bin())
            .args(args)
            .arg("--json")
            .arg("--repo")
            .arg(repo)
            .env("WELD_NO_DAEMON", "1")
            .env("WELD_CONFIG", "")
            .env("WELD_CACHE_DIR", cache_dir.path())
            .output()
            .expect("spawn weld");
        let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, json)
    };

    // Act: lock at v1, advance remote to v2, verify build stays pinned to v1, then run `weld update`.
    let (lock_res, lock_json) = run_with_cache(&["lock"]);
    write_file(&remote.join("msg.txt"), "v2");
    git_commit_all(remote, "v2");
    let v2_sha = String::from_utf8(
        Command::new("git")
            .args(["-C", remote.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let (build_v1_res, build_v1_json) = run_with_cache(&["build", "//:app"]);
    let content_v1 = fs::read_to_string(first_materialized_path(&build_v1_json)).unwrap();
    let (bad_res, bad_json) = run_with_cache(&["update", "no_such_dep"]);
    let (upd_res, upd_json) = run_with_cache(&["update", "lib"]);
    let (noop_res, noop_json) = run_with_cache(&["update"]);
    let (build_v2_res, build_v2_json) = run_with_cache(&["build", "//:app"]);
    let content_v2 = fs::read_to_string(first_materialized_path(&build_v2_json)).unwrap();

    // Assert: build stays reproducible at v1 until `weld update`, unknown dep fails fast, and v2 builds cleanly.
    assert!(lock_res.status.success(), "{lock_json}");
    assert!(build_v1_res.status.success(), "{build_v1_json}");
    assert_eq!(content_v1, "v1");
    assert!(!bad_res.status.success(), "{bad_json}");
    assert!(upd_res.status.success(), "{upd_json}");
    assert_eq!(upd_json["lock_report"]["total"], 1);
    assert_eq!(upd_json["lock_report"]["updated"][0]["name"], "lib");
    assert_eq!(
        upd_json["lock_report"]["updated"][0]["previous_rev"],
        v1_sha
    );
    assert_eq!(upd_json["lock_report"]["updated"][0]["new_rev"], v2_sha);
    assert!(noop_res.status.success(), "{noop_json}");
    assert!(noop_json["lock_report"]["updated"].is_null());
    assert!(build_v2_res.status.success(), "{build_v2_json}");
    assert_eq!(content_v2, "v2");
}
