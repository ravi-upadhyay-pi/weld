use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use clap::Parser;
use tempfile::tempdir;

use super::*;
use crate::cli::CliArgs;
use crate::engine::scheduler::CallStack;
use crate::engine::scheduler::ComputedNode;
use crate::engine::scheduler::Scheduler;
use crate::model::CanonicalLabel;
use crate::model::Key;
use crate::model::RepoId;
use crate::model::Value;
use crate::store::GraphSession;

fn write_text(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

#[test]
fn scheduler_concurrent_demand_deduplicates_single_flight() {
    // Arrange: a shared scheduler and graph store with an atomic execution counter.
    let dir = tempdir().unwrap();
    let store = Arc::new(GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap());
    let scheduler = Arc::new(Scheduler::new(4).unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let key = Key::ConfigValue {
        section: "s".to_string(),
        key: "k".to_string(),
    };
    let inputs: Vec<usize> = (0..8).collect();

    // Act: request the exact same key from 8 concurrent tasks.
    let results = scheduler.map_parallel(inputs, |_| {
        let store_ref = store.as_ref();
        let runs_ref = Arc::clone(&runs);
        scheduler.demand(store_ref, &key, &CallStack::default(), false, |_| {
            std::thread::sleep(std::time::Duration::from_millis(25));
            runs_ref.fetch_add(1, Ordering::SeqCst);
            Ok(ComputedNode {
                value: Value::ConfigValue {
                    value: Some("once".to_string()),
                },
                edges: Vec::new(),
            })
        })
    });

    // Assert: every caller succeeded and the computation ran exactly once.
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    for res in results {
        let rec = res.unwrap();
        assert_eq!(
            rec.value,
            Some(Value::ConfigValue {
                value: Some("once".to_string())
            })
        );
    }
}

#[test]
fn scheduler_cycle_detection_reports_cycle_path() {
    // Arrange: an active call stack already visiting the requested key.
    let dir = tempdir().unwrap();
    let store = GraphSession::open(&dir.path().join("graph.db"), "repo").unwrap();
    let scheduler = Scheduler::new(2).unwrap();
    let key = Key::ConfigValue {
        section: "a".to_string(),
        key: "b".to_string(),
    };
    let encoded = key.encode();
    let stack = CallStack::default().push(&encoded);

    // Act: demand the key already on the active stack.
    let err = scheduler
        .demand(&store, &key, &stack, false, |_| {
            panic!("cycle must short-circuit before compute")
        })
        .unwrap_err();

    // Assert: error clearly names the cycle.
    let msg = err.to_string();
    assert!(msg.contains("cycle"), "{msg}");
    assert!(msg.contains("->"), "{msg}");
}

#[test]
fn build_deep_chain_512_targets_completes_without_stack_overflow() {
    // Arrange: a repository with a 512-deep chain of alias targets.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"deep\"\n");
    write_text(&repo.join("in.txt"), "root-value\n");
    let mut build = String::from("export_file(name = \"n0\", src = \"in.txt\")\n");
    for idx in 1..=512 {
        build.push_str(&format!(
            "alias(name = \"n{idx}\", actual = \":n{}\")\n",
            idx - 1
        ));
    }
    write_text(&repo.join("BUILD"), &build);
    let args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//:n512"])
            .unwrap();

    // Act: build the tip of the 512-target chain.
    let out = execute(&args, repo).unwrap();

    // Assert: completes cleanly and materializes the original source file.
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(out.targets, vec!["//:n512"]);
}

#[test]
fn uquery_deps_rdeps_kind_and_set_ops_work_across_select_branches() {
    // Arrange: a small graph with a select() branch edge and multiple rule kinds.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"qry\"\n");
    write_text(&repo.join("a.txt"), "hello\n");
    write_text(
        &repo.join("BUILD"),
        r#"
export_file(name = "src", src = "a.txt")
filegroup(name = "alt", srcs = ["a.txt"])
genrule(
    name = "mid",
    srcs = ["a.txt"],
    deps = select({
        "@weld//platforms:linux_x86_64": [":src"],
        "DEFAULT": [":alt"],
    }),
    outs = ["mid.txt"],
    cmd = ["/bin/cp", "$(location a.txt)", "$(OUT mid.txt)"],
)
alias(name = "top", actual = ":mid")
"#,
    );
    let deps_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "deps(//:top)",
    ])
    .unwrap();
    let rdeps_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "rdeps(//..., //:alt)",
    ])
    .unwrap();
    let kind_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "uquery",
        "kind(genrule, //...) + set(//:top) - set(//:top)",
    ])
    .unwrap();

    // Act: evaluate all three uquery expressions.
    let deps = execute(&deps_args, repo).unwrap();
    let rdeps = execute(&rdeps_args, repo).unwrap();
    let kind = execute(&kind_args, repo).unwrap();

    // Assert: uquery traverses every select branch and applies set operators.
    assert!(deps.ok, "{:?}", deps.error);
    assert!(
        deps.targets.contains(&"//:src".to_string()),
        "{:?}",
        deps.targets
    );
    assert!(
        deps.targets.contains(&"//:alt".to_string()),
        "{:?}",
        deps.targets
    );
    assert!(rdeps.ok, "{:?}", rdeps.error);
    assert_eq!(rdeps.targets, vec!["//:alt", "//:mid", "//:top"]);
    assert!(kind.ok, "{:?}", kind.error);
    assert_eq!(kind.targets, vec!["//:mid"]);
}

#[test]
fn build_recursive_skips_incompatible_target_and_explicit_errors() {
    // Arrange: one compatible target and one incompatible target gated by an opposite OS constraint.
    let dir = tempdir().unwrap();
    let repo = dir.path();
    write_text(&repo.join("REPO.toml"), "[repo]\nname = \"compat\"\n");
    write_text(&repo.join("ok.txt"), "ok\n");
    let incompatible_os = if cfg!(target_os = "windows") {
        "@weld//os:linux"
    } else {
        "@weld//os:windows"
    };
    write_text(
        &repo.join("BUILD"),
        &format!(
            r#"
export_file(name = "good", src = "ok.txt")
export_file(name = "other_os", src = "ok.txt", target_compatible_with = ["{incompatible_os}"])
"#
        ),
    );
    let all_args =
        CliArgs::try_parse_from(["weld", "--repo", repo.to_str().unwrap(), "build", "//..."])
            .unwrap();
    let single_args = CliArgs::try_parse_from([
        "weld",
        "--repo",
        repo.to_str().unwrap(),
        "build",
        "//:other_os",
    ])
    .unwrap();

    // Act: build //... and explicitly request the incompatible target.
    let all_out = execute(&all_args, repo).unwrap();
    let single_out = execute(&single_args, repo).unwrap();

    // Assert: //... skips the incompatible target while explicit request reports failure.
    assert!(all_out.ok, "{:?}", all_out.error);
    assert_eq!(all_out.targets, vec!["//:good"]);
    assert!(!single_out.ok);
    assert!(
        single_out
            .error
            .unwrap_or_default()
            .contains("incompatible")
    );
}

#[test]
fn build_multi_repo_override_resolves_external_target_and_scopes_recursive() {
    // Arrange: root repo depending on @dep via local path override.
    let dir = tempdir().unwrap();
    let root_repo = dir.path().join("root");
    let dep_repo = dir.path().join("dep");
    write_text(&dep_repo.join("REPO.toml"), "[repo]\nname = \"dep\"\n");
    write_text(&dep_repo.join("msg.txt"), "from-dep\n");
    write_text(
        &dep_repo.join("BUILD"),
        "export_file(name = \"msg\", src = \"msg.txt\", visibility = [\"PUBLIC\"])\n",
    );
    write_text(
        &root_repo.join("REPO.toml"),
        "[repo]\nname = \"root\"\n[deps]\ndep = { path = \"../dep\" }\n",
    );
    write_text(
        &root_repo.join("BUILD"),
        "alias(name = \"use_dep\", actual = \"@dep//:msg\")\n",
    );
    let root_all = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "build",
        "//...",
    ])
    .unwrap();
    let dep_target = CliArgs::try_parse_from([
        "weld",
        "--repo",
        root_repo.to_str().unwrap(),
        "--override",
        &format!("dep={}", dep_repo.display()),
        "build",
        "@dep//:msg",
    ])
    .unwrap();

    // Act: build //... in root and explicitly build @dep//:msg.
    let root_out = execute(&root_all, &root_repo).unwrap();
    let dep_out = execute(&dep_target, &root_repo).unwrap();

    // Assert: //... stays strictly scoped to root while @dep//:msg resolves across repos.
    assert!(root_out.ok, "{:?}", root_out.error);
    assert_eq!(root_out.targets, vec!["//:use_dep"]);
    assert!(dep_out.ok, "{:?}", dep_out.error);
    assert_eq!(dep_out.targets, vec!["@dep//:msg"]);
    let expected = CanonicalLabel::new(RepoId::parse("dep").unwrap(), "", "msg").unwrap();
    assert_eq!(dep_out.materialized[0].label, expected.canonical());
}
