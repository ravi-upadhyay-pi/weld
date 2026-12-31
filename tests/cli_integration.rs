use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

use serde_json::Value;
use tempfile::TempDir;
use tempfile::tempdir;

fn abs_env_bin(var_name: &str) -> PathBuf {
    let raw = env::var(var_name).unwrap_or_else(|_| panic!("{var_name} must be set"));
    fs::canonicalize(&raw).unwrap_or_else(|err| panic!("canonicalize {var_name}={raw}: {err}"))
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
    git_cmd(repo, &["init", "-q"]);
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

fn create_weld_repo() -> TempDir {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("REPO.toml"), "");
    dir
}

fn create_git_weld_repo() -> TempDir {
    let dir = create_weld_repo();
    init_git_repo(dir.path());
    write_file(&dir.path().join(".gitignore"), "weld-out/\n");
    dir
}

fn install_repo_fixture(repo: &Path) -> &'static str {
    let rel = "tools/fixture_tool";
    let dest = repo.join(rel);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::copy(fixture_bin(), &dest).unwrap();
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
        fs::read_to_string(repo.join("weld-out/out/root/app/app.txt")).unwrap(),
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
            r#"export_file(name = "data", src = "data.txt")"#,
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

    // Assert: rewiring cuts off `:top`, and later editing `pkg_b/data.txt` propagates through the new edge.
    assert!(out2.status.success(), "{json2}");
    assert_eq!(json2["stats"]["actions_executed"], 0);
    assert!(out3.status.success(), "{json3}");
    assert_eq!(json3["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(repo.join("weld-out/out/root/top/top.txt")).unwrap(),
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
        fs::read_to_string(repo.join("weld-out/out/root/right/right.txt")).unwrap(),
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
        fs::read_to_string(repo.join("weld-out/out/root/left/left.txt")).unwrap(),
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
    assert!(run_weld(repo, &["build", "//:app"]).0.status.success());
    let out_file = repo.join("weld-out/out/root/app/app.txt");

    // Act: delete only materialized output, then delete both output and CAS directory.
    fs::remove_file(&out_file).unwrap();
    let (out_remat, json_remat) = run_weld(repo, &["build", "//:app"]);
    fs::remove_file(&out_file).unwrap();
    fs::remove_dir_all(repo.join("weld-out/state/cas/sha256")).unwrap();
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
    env = {{"SRC": "in/cases.json"}},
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
    // Arrange: a directory with REPO.toml and no .git folder.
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
        fs::read_to_string(repo.join("weld-out/out/root/app/out.txt")).unwrap(),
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
        &format!(r#"export_file(name = "ok", src = "{fixture_rel}", executable = True)"#),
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
    assert!(
        Command::new("cp")
            .args(["-a"])
            .arg(repo_a.join("."))
            .arg(repo_b)
            .status()
            .unwrap()
            .success()
    );

    // Act: build in repo B without editing files.
    let (res, json) = run_weld(repo_b, &["build", "//:app"]);

    // Assert: snapshot is reused via revalidation with zero cold start and zero actions executed.
    assert!(res.status.success(), "{json}");
    assert_eq!(json["stats"]["cold_start"], false);
    assert_eq!(json["stats"]["baseline_mode"], "rehash_fallback");
    assert_eq!(json["stats"]["actions_executed"], 0);
    assert_eq!(
        fs::read_to_string(repo_b.join("weld-out/out/root/app/out.txt")).unwrap(),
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
        fs::read_to_string(repo.join("weld-out/out/root/app/out.txt")).unwrap(),
        "base-v1:payload"
    );

    // Act: update only base.bzl and rebuild.
    write_file(&repo.join("base.bzl"), r#"BASE_TAG = "base-v2:""#);
    let (r2, j2) = run_weld(repo, &["build", "//:app"]);

    // Assert: transitive .bzl change propagates through mid and top to rebuild app.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["stats"]["actions_executed"], 1);
    assert_eq!(
        fs::read_to_string(repo.join("weld-out/out/root/app/out.txt")).unwrap(),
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
    install_repo_fixture(repo);
    write_file(
        &repo.join("tools/BUILD"),
        r#"export_file(name = "formatter", src = "fixture_tool", executable = True)"#,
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
        fs::read_to_string(repo.join("weld-out/out/root/app/out.txt")).unwrap(),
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
    let db = repo.join("weld-out/state/graph.db");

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

#[test]
fn test_single_test_rule_tool_change_invalidates_stale_pass() {
    // Arrange: test_rule passes using /bin/true.
    let dir = create_git_weld_repo();
    let repo = dir.path();
    write_file(
        &repo.join("BUILD"),
        r#"test_rule(name = "t", tool = "/bin/true")"#,
    );
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//:t"]);
    assert!(r1.status.success(), "{j1}");

    // Act: switch tool to /bin/false and rerun without --rerun.
    write_file(
        &repo.join("BUILD"),
        r#"test_rule(name = "t", tool = "/bin/false")"#,
    );
    let (r2, j2) = run_weld(repo, &["test", "//:t"]);

    // Assert: TargetDecl edge invalidates the cached pass and /bin/false fails.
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
    env = {{"SRC": "in/cases.json"}},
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
    assert!(run_weld(repo, &["build", "//:app"]).0.status.success());
    let old_out = repo.join("weld-out/out/root/app/out1.txt");
    let new_out = repo.join("weld-out/out/root/app/out2.txt");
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
    assert_eq!(fs::read_to_string(&new_out).unwrap(), "hello");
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
    env = {{"SRC": "in/cases.json"}},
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

#[test]
fn build_and_test_host_tool_update_invalidates_clean_noop() {
    // Arrange: copy real host binaries outside the repo and use them as absolute tool paths.
    let dir = create_git_weld_repo();
    let host_dir = tempdir().unwrap();
    let repo = dir.path();
    let host_test_tool = host_dir.path().join("host_check");
    fs::copy("/bin/true", &host_test_tool).unwrap();
    fs::set_permissions(&host_test_tool, fs::Permissions::from_mode(0o755)).unwrap();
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

    // Act: replace both absolute host tools in place and rerun build + test with no repo edits.
    fs::copy("/bin/false", &host_test_tool).unwrap();
    fs::set_permissions(&host_test_tool, fs::Permissions::from_mode(0o755)).unwrap();
    let (test_res, test_json) = run_weld(repo, &["test", "//:check"]);
    fs::copy("/bin/false", &host_build_tool).unwrap();
    fs::set_permissions(&host_build_tool, fs::Permissions::from_mode(0o755)).unwrap();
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
    let path = output["materialized"][0].as_str().unwrap();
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
        let output = report["materialized"][0].as_str().unwrap();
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
        fs::read_to_string(report["materialized"][0].as_str().unwrap()).unwrap(),
        "ONE"
    );
    assert_eq!(repeat["stats"]["action_cache_lookups"], 0);
}

#[test]
fn build_redirected_output_directory_preserves_unrelated_files() {
    // Arrange: a local link points outside the target's owned output tree.
    let repo = create_git_weld_repo();
    let other = tempdir().unwrap();
    let marker = other.path().join("keep");
    write_file(&marker, "unrelated");
    write_file(&repo.path().join("input"), "data");
    write_file(
        &repo.path().join("BUILD"),
        r#"export_file(name = "data", src = "input")"#,
    );
    let out = repo.path().join("weld-out/out/root");
    fs::create_dir_all(&out).unwrap();
    std::os::unix::fs::symlink(other.path(), out.join("data")).unwrap();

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
        fs::read_to_string(report["materialized"][0].as_str().unwrap()).unwrap(),
        "SECOND"
    );
}
