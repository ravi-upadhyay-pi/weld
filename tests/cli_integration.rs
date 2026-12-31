#![allow(non_snake_case)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::process::Output;

use serde_json::Value;
use tempfile::tempdir;

fn weld_bin() -> String {
    std::env::var("WELD_BIN")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_weld"))
        .expect("set WELD_BIN or run via cargo test")
}

fn run_weld(repo: &Path, args: &[&str]) -> (Output, Value) {
    let mut cmd = Command::new(weld_bin());
    let (sub, rest) = args.split_first().expect("non-empty weld args");
    cmd.arg(sub).arg("--repo").arg(repo).arg("--json").args(rest);
    let output = cmd.output().expect("spawn weld");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid json stdout ({err}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, json)
}

fn init_git_repo(repo: &Path) {
    assert!(Command::new("git").arg("-C").arg(repo).args(["init", "-q"]).status().unwrap().success());
    assert!(Command::new("git").arg("-C").arg(repo).args(["config", "user.email", "test@example.com"]).status().unwrap().success());
    assert!(Command::new("git").arg("-C").arg(repo).args(["config", "user.name", "Test User"]).status().unwrap().success());
}

fn git_commit_all(repo: &Path, msg: &str) {
    assert!(Command::new("git").arg("-C").arg(repo).args(["add", "-A"]).status().unwrap().success());
    assert!(Command::new("git").arg("-C").arg(repo).args(["commit", "-q", "-m", msg]).status().unwrap().success());
}

fn write_exec(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn build_freshSecondProcessNoop_skipsStarlarkAndActions() {
    // Arrange: a committed git repo with a .bzl macro and genrule action.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    fs::write(repo.join("in.txt"), "hello\n").unwrap();
    write_exec(
        &repo.join("tools/transform.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
data = pathlib.Path(sys.argv[1]).read_text().upper()
pathlib.Path(sys.argv[2]).write_text(data)
"#,
    );
    fs::write(
        repo.join("defs.bzl"),
        r#"
def upper(name, src, out):
    genrule(
        name = name,
        srcs = [src, "tools/transform.py"],
        outs = [out],
        cmd = ["tools/transform.py", "$(location " + src + ")", "$(OUT " + out + ")"],
    )
"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
load(":defs.bzl", "upper")
upper(name = "app", src = "in.txt", out = "app.txt")
"#,
    )
    .unwrap();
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
fn build_changedEdgeWithEqualValue_cutsOffDownstreamThenFollowsNewEdge() {
    // Arrange: `:mid` aliases `//pkg_a:data`; both packages export `data.txt` with identical bytes.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    fs::create_dir_all(repo.join("pkg_a")).unwrap();
    fs::create_dir_all(repo.join("pkg_b")).unwrap();
    fs::write(repo.join("pkg_a/data.txt"), "same\n").unwrap();
    fs::write(repo.join("pkg_b/data.txt"), "same\n").unwrap();
    fs::write(repo.join("pkg_a/BUILD"), r#"export_file(name = "data", src = "data.txt")"#).unwrap();
    fs::write(repo.join("pkg_b/BUILD"), r#"export_file(name = "data", src = "data.txt")"#).unwrap();
    write_exec(
        &repo.join("tools/copy.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text("TOP:" + pathlib.Path(sys.argv[1]).read_text())
"#,
    );
    let build_template = |actual: &str| {
        format!(
            r#"
alias(name = "mid", actual = "{actual}")
genrule(
    name = "top",
    srcs = ["tools/copy.py"],
    deps = [":mid"],
    outs = ["top.txt"],
    cmd = ["tools/copy.py", "$(location :mid)", "$(OUT top.txt)"],
)
"#
        )
    };
    fs::write(repo.join("BUILD"), build_template("//pkg_a:data")).unwrap();
    git_commit_all(repo, "initial");
    let (out1, _) = run_weld(repo, &["build", "//:top"]);
    assert!(out1.status.success());

    // Act: rewire `:mid` from `//pkg_a:data` to `//pkg_b:data` (equal value), then edit `pkg_b/data.txt`.
    fs::write(repo.join("BUILD"), build_template("//pkg_b:data")).unwrap();
    let (out2, json2) = run_weld(repo, &["build", "//:top"]);
    fs::write(repo.join("pkg_b/data.txt"), "changed\n").unwrap();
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
fn build_partialBuildAndDirtyRevert_persistsSuspectMarksAndRechecks() {
    // Arrange: shared source feeding `:left` and `:right`.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    fs::write(repo.join("shared.txt"), "v1\n").unwrap();
    write_exec(
        &repo.join("tools/tag.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[3]).write_text(sys.argv[1] + ":" + pathlib.Path(sys.argv[2]).read_text())
"#,
    );
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(
    name = "left",
    srcs = ["shared.txt", "tools/tag.py"],
    outs = ["left.txt"],
    cmd = ["tools/tag.py", "L", "$(location shared.txt)", "$(OUT left.txt)"],
)
genrule(
    name = "right",
    srcs = ["shared.txt", "tools/tag.py"],
    outs = ["right.txt"],
    cmd = ["tools/tag.py", "R", "$(location shared.txt)", "$(OUT right.txt)"],
)
"#,
    )
    .unwrap();
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:left", "//:right"]).0.status.success());

    // Act: edit shared.txt, build only `:left`, then build `:right`, then revert shared.txt and rebuild `:left`.
    fs::write(repo.join("shared.txt"), "v2\n").unwrap();
    let (out_left, json_left) = run_weld(repo, &["build", "//:left"]);
    let (out_right, json_right) = run_weld(repo, &["build", "//:right"]);
    fs::write(repo.join("shared.txt"), "v1\n").unwrap();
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
    assert!(json_revert["stats"]["dirty_rechecked_paths"].as_u64().unwrap() >= 1);
    assert_eq!(
        fs::read_to_string(repo.join("weld-out/out/root/left/left.txt")).unwrap(),
        "L:v1\n"
    );
}

#[test]
fn build_deletedOutputAndEvictedCasBlob_rematerializesAndRecovers() {
    // Arrange: build a target once so output and CAS blob exist.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    fs::write(repo.join("in.txt"), "payload\n").unwrap();
    write_exec(
        &repo.join("tools/cp.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text("OUT:" + pathlib.Path(sys.argv[1]).read_text())
"#,
    );
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(
    name = "app",
    srcs = ["in.txt", "tools/cp.py"],
    outs = ["app.txt"],
    cmd = ["tools/cp.py", "$(location in.txt)", "$(OUT app.txt)"],
)
"#,
    )
    .unwrap();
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
fn test_mappedBatchRule_reusesUnaffectedRetainsMixedPassesAndHandlesRemoval() {
    // Arrange: a mapped_test_rule with discovery and batched runner reading a source JSON file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    write_exec(
        &repo.join("tools/discover.py"),
        r#"#!/usr/bin/env python3
import json, os, pathlib
data = json.loads(pathlib.Path(os.environ["SRC"]).read_text())
cases = [{"id": k, "fingerprint": v["fp"], "inputs": []} for k, v in sorted(data.items())]
pathlib.Path(os.environ["WELD_MANIFEST"]).write_text(json.dumps({"cases": cases}))
"#,
    );
    write_exec(
        &repo.join("tools/runner.py"),
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys
req = json.loads(pathlib.Path(os.environ["WELD_REQUEST"]).read_text())
data = json.loads(pathlib.Path(os.environ["SRC"]).read_text())
results = []
any_fail = False
for item in req["cases"]:
    ok = data[item["id"]]["pass"]
    if not ok:
        any_fail = True
    results.append({
        "id": item["id"],
        "outcome": "pass" if ok else "fail",
        "diagnostics": "" if ok else f"failed {item['id']}",
        "stdout": "",
        "stderr": "",
        "duration_ms": 1,
    })
pathlib.Path(os.environ["WELD_REPORT"]).write_text(json.dumps({"results": results}))
sys.exit(1 if any_fail else 0)
"#,
    );
    fs::write(
        repo.join("cases.json"),
        r#"{"tst1": {"fp": "A", "pass": true}, "tst2": {"fp": "B", "pass": true}}"#,
    )
    .unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
mapped_test_rule(
    name = "suite",
    discover_tool = "tools/discover.py",
    run_tool = "tools/runner.py",
    srcs = ["cases.json", "tools/discover.py", "tools/runner.py"],
    env = {"SRC": "in/cases.json"},
    batch = True,
)
"#,
    )
    .unwrap();
    git_commit_all(repo, "initial");

    // Act 1: initial run executes both cases in one batch.
    let (r1, j1) = run_weld(repo, &["test", "//:suite"]);
    // Act 2: change only tst1 to fail with new fingerprint.
    fs::write(
        repo.join("cases.json"),
        r#"{"tst1": {"fp": "A2", "pass": false}, "tst2": {"fp": "B", "pass": true}}"#,
    )
    .unwrap();
    let (r2, j2) = run_weld(repo, &["test", "//:suite"]);
    // Act 3: retry without editing — only tst1 retries, tst2 stays cached.
    let (r3, j3) = run_weld(repo, &["test", "//:suite"]);
    // Act 4: forced rerun of single case tst2.
    let (r4, j4) = run_weld(repo, &["test", "//:suite", "--case", "tst2", "--rerun"]);
    // Act 5: remove tst1 and make tst2 pass.
    fs::write(repo.join("cases.json"), r#"{"tst2": {"fp": "B", "pass": true}}"#).unwrap();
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
fn build_nonGitRepo_fallsBackToRehashAndDetectsEdits() {
    // Arrange: a directory with REPO.toml and no .git folder.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join("in.txt"), "one").unwrap();
    write_exec(
        &repo.join("tools/cp.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text(pathlib.Path(sys.argv[1]).read_text())
"#,
    );
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(
    name = "app",
    srcs = ["in.txt", "tools/cp.py"],
    outs = ["out.txt"],
    cmd = ["tools/cp.py", "$(location in.txt)", "$(OUT out.txt)"],
)
"#,
    )
    .unwrap();

    // Act: build cold, edit input, rebuild.
    let (r1, _) = run_weld(repo, &["build", "//:app"]);
    fs::write(repo.join("in.txt"), "two").unwrap();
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
fn build_neighborTargetEdit_cutsOffUnchangedTarget() {
    // Arrange: two independent targets in one BUILD file.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    fs::write(repo.join("a.txt"), "alpha").unwrap();
    fs::write(repo.join("b.txt"), "beta").unwrap();
    write_exec(
        &repo.join("tools/cp.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text(pathlib.Path(sys.argv[1]).read_text())
"#,
    );
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(name = "first", srcs = ["a.txt", "tools/cp.py"], outs = ["a.out"], cmd = ["tools/cp.py", "$(location a.txt)", "$(OUT a.out)"])
genrule(name = "second", srcs = ["b.txt", "tools/cp.py"], outs = ["b.out"], cmd = ["tools/cp.py", "$(location b.txt)", "$(OUT b.out)"])
"#,
    )
    .unwrap();
    git_commit_all(repo, "initial");
    assert!(run_weld(repo, &["build", "//:first"]).0.status.success());

    // Act: modify only `:second` in BUILD and rebuild `:first`.
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(name = "first", srcs = ["a.txt", "tools/cp.py"], outs = ["a.out"], cmd = ["tools/cp.py", "$(location a.txt)", "$(OUT a.out)"])
genrule(name = "second", srcs = ["b.txt", "tools/cp.py"], outs = ["b2.out"], cmd = ["tools/cp.py", "$(location b.txt)", "$(OUT b2.out)"])
"#,
    )
    .unwrap();
    let (res, json) = run_weld(repo, &["build", "//:first"]);

    // Assert: `:first` hits early cutoff without re-running its action.
    assert!(res.status.success(), "{json}");
    assert_eq!(json["stats"]["actions_executed"], 0);
    assert!(json["stats"]["targets_early_cutoff"].as_u64().unwrap() >= 1);
}

#[test]
fn build_dependencyCycle_reportsCyclePath() {
    // Arrange: two aliases referencing each other in a cycle.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join("BUILD"), "alias(name = \"a\", actual = \":b\")\nalias(name = \"b\", actual = \":a\")\n").unwrap();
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
fn build_brokenBzlModule_failsWithoutPartialExports() {
    // Arrange: a BUILD file loading a `.bzl` module that fails validation.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join("broken.bzl"), "def good():\n    return 1\nFAIL = 1 / 0\n").unwrap();
    fs::write(repo.join("BUILD"), "load(\":broken.bzl\", \"good\")\nfilegroup(name = \"ok\", srcs = [])\n").unwrap();
    git_commit_all(repo, "initial");

    // Act: build a target in the package.
    let (res, json) = run_weld(repo, &["build", "//:ok"]);

    // Assert: broken module fails evaluation cleanly.
    assert!(!res.status.success());
    assert_eq!(json["ok"], false);
}

#[test]
fn test_mappedBatchRuleMalformedReport_commitsZeroPartialPasses() {
    // Arrange: runner reports only `tst1` pass and omits `tst2`.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    write_exec(
        &repo.join("tools/discover.py"),
        r#"#!/usr/bin/env python3
import json, os, pathlib
cases = [{"id": "tst1", "fingerprint": "A", "inputs": []}, {"id": "tst2", "fingerprint": "B", "inputs": []}]
pathlib.Path(os.environ["WELD_MANIFEST"]).write_text(json.dumps({"cases": cases}))
"#,
    );
    write_exec(
        &repo.join("tools/runner.py"),
        r#"#!/usr/bin/env python3
import json, os, pathlib
marker = pathlib.Path(os.environ["WELD_REPORT"])
marker.write_text(json.dumps({"results": [{"id": "tst1", "outcome": "pass"}]}))
"#,
    );
    fs::write(
        repo.join("BUILD"),
        r#"
mapped_test_rule(
    name = "suite",
    discover_tool = "tools/discover.py",
    run_tool = "tools/runner.py",
    srcs = ["tools/discover.py", "tools/runner.py"],
    batch = True,
)
"#,
    )
    .unwrap();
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
fn run_builtExecutable_forwardsArgsAndExitStatus() {
    // Arrange: an executable rule that exits with the integer passed in argv[1].
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    write_exec(
        &repo.join("tools/exit_with.py"),
        r#"#!/usr/bin/env python3
import sys
sys.exit(int(sys.argv[1]))
"#,
    );
    fs::write(repo.join("BUILD"), r#"export_file(name = "app", src = "tools/exit_with.py", executable = True)"#).unwrap();
    git_commit_all(repo, "initial");

    // Act: run with exit code 0 then exit code 7.
    let (r_ok, j_ok) = run_weld(repo, &["run", "//:app", "--", "0"]);
    let (r_fail, j_fail) = run_weld(repo, &["run", "//:app", "--", "7"]);

    // Assert: exit statuses are forwarded faithfully.
    assert!(r_ok.status.success(), "{j_ok}");
    assert_eq!(j_ok["run_exit_code"], 0);
    assert_eq!(r_fail.status.code(), Some(7));
    assert_eq!(j_fail["run_exit_code"], 7);
}

#[test]
fn test_recursivePattern_discoversAddedPackage() {
    // Arrange: repo with one test package initially.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    write_exec(&repo.join("tools/ok.py"), "#!/usr/bin/env python3\n");
    fs::create_dir_all(repo.join("pkg1")).unwrap();
    fs::write(repo.join("pkg1/BUILD"), r#"test_rule(name = "t1", tool = "//:ok")"#).unwrap();
    fs::write(repo.join("BUILD"), r#"export_file(name = "ok", src = "tools/ok.py", executable = True)"#).unwrap();
    git_commit_all(repo, "initial");
    let (r1, j1) = run_weld(repo, &["test", "//..."]);
    assert!(r1.status.success(), "{j1}");
    assert_eq!(j1["targets"].as_array().unwrap().len(), 1);

    // Act: add a second package with a test target and run `weld test //...`.
    fs::create_dir_all(repo.join("pkg2")).unwrap();
    fs::write(repo.join("pkg2/BUILD"), r#"test_rule(name = "t2", tool = "//:ok")"#).unwrap();
    let (r2, j2) = run_weld(repo, &["test", "//..."]);

    // Assert: newly added package is discovered and both test targets run.
    assert!(r2.status.success(), "{j2}");
    assert_eq!(j2["targets"].as_array().unwrap().len(), 2);
}

#[test]
fn test_brokenSharedBinary_blocksCachedPassVerdicts() {
    // Arrange: mapped test depending on a generated tool target that initially builds and passes.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_git_repo(repo);
    fs::write(repo.join("REPO.toml"), "").unwrap();
    fs::write(repo.join(".gitignore"), "weld-out/\n").unwrap();
    write_exec(
        &repo.join("tools/make_tool.py"),
        r##"#!/usr/bin/env python3
import pathlib, sys
src = pathlib.Path(sys.argv[1]).read_text()
if "BROKEN" in src:
    sys.exit(1)
pathlib.Path(sys.argv[2]).write_text("#!/usr/bin/env python3\nimport json, os, pathlib\nreq = json.loads(pathlib.Path(os.environ['WELD_REQUEST']).read_text())\npathlib.Path(os.environ['WELD_REPORT']).write_text(json.dumps({'results': [{'id': c['id'], 'outcome': 'pass'} for c in req['cases']]}))\n")
"##,
    );
    write_exec(
        &repo.join("tools/discover.py"),
        r#"#!/usr/bin/env python3
import json, os, pathlib
pathlib.Path(os.environ["WELD_MANIFEST"]).write_text(json.dumps({"cases": [{"id": "tst1", "fingerprint": "A"}]}))
"#,
    );
    fs::write(repo.join("flag.txt"), "OK").unwrap();
    fs::write(
        repo.join("BUILD"),
        r#"
genrule(
    name = "shared_runner",
    srcs = ["flag.txt", "tools/make_tool.py"],
    outs = ["runner.py"],
    cmd = ["tools/make_tool.py", "$(location flag.txt)", "$(OUT runner.py)"],
    executable = True,
)
mapped_test_rule(
    name = "suite",
    discover_tool = "tools/discover.py",
    run_tool = ":shared_runner",
    srcs = ["tools/discover.py"],
    batch = True,
)
"#,
    )
    .unwrap();
    git_commit_all(repo, "initial");
    let (init_res, init_json) = run_weld(repo, &["test", "//:suite"]);
    assert!(init_res.status.success(), "{init_json}");

    // Act: break the shared runner build while keeping discovery fingerprint identical.
    fs::write(repo.join("flag.txt"), "BROKEN").unwrap();
    let (res, json) = run_weld(repo, &["test", "//:suite"]);

    // Assert: test fails instead of serving the cached pass verdict.
    assert!(!res.status.success(), "{json}");
    assert_eq!(json["stats"]["map_items_reused"], 0);
}

#[test]
fn build_copiedSnapshotAtNewPath_revalidatesAndReusesUnchangedOutputs() {
    // Arrange: build repo A, then copy repo A (including weld-out/state) to repo B.
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    let repo_a = dir_a.path();
    let repo_b = dir_b.path();
    init_git_repo(repo_a);
    fs::write(repo_a.join("REPO.toml"), "").unwrap();
    fs::write(repo_a.join(".gitignore"), "weld-out/\n").unwrap();
    fs::write(repo_a.join("in.txt"), "hello").unwrap();
    write_exec(
        &repo_a.join("tools/cp.py"),
        r#"#!/usr/bin/env python3
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text("C:" + pathlib.Path(sys.argv[1]).read_text())
"#,
    );
    fs::write(
        repo_a.join("BUILD"),
        r#"genrule(name = "app", srcs = ["in.txt", "tools/cp.py"], outs = ["out.txt"], cmd = ["tools/cp.py", "$(location in.txt)", "$(OUT out.txt)"])"#,
    )
    .unwrap();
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
